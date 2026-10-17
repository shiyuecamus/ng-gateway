use std::{
    collections::{hash_map::Entry, HashMap},
    num::NonZeroU32,
    sync::Arc,
    time::Instant,
};

use futures::future::Either;
use opcua_core::{
    comms::sequence_number::SequenceNumberHandle, trace_read_lock, RequestMessage, ResponseMessage,
};
use tracing::{debug, error, trace, warn};

use opcua_core::comms::{
    chunker::Chunker,
    message_chunk::{MessageChunk, MessageIsFinalType},
    tcp_codec::Message,
};
use opcua_types::{Error, StatusCode};

use crate::transport::{
    admission::{AdmittedRequest, ReplySender, RequestAdmission},
    state::SecureChannelState,
    tcp::TransportConfiguration,
    RequestRecv,
};

#[cfg(test)]
#[path = "core_response_tests.rs"]
mod response_tests;

/// In-flight response ownership and the exact request that may consume it.
pub(crate) struct MessageState {
    /// The one waiting service owner; closure does not cancel channel-key maintenance.
    callback: Option<ReplySender>,
    /// Verified chunks in arrival order, including legitimate sequence wrap.
    chunks: Vec<MessageChunk>,
    /// Complete unencrypted Message body bytes accumulated before decoding.
    body_bytes: usize,
    /// Exact original common-header correlation, independent of transport RequestId.
    request_handle: u32,
    /// Only an original OpenSecureChannel request may update native keys.
    security_token_request: bool,
    /// The caller's original absolute deadline.
    deadline: Instant,
    /// Count charge shared with any native send buffer still carrying this request.
    admission: Arc<RequestAdmission>,
}

impl MessageState {
    /// Discard partial bytes before the reply becomes observable or credit is released.
    fn finish(self, result: Result<ResponseMessage, StatusCode>) {
        let Self {
            callback,
            chunks,
            admission,
            ..
        } = self;
        drop(chunks);
        if let Some(callback) = callback {
            drop(admission);
            callback.complete(result);
        } else {
            drop(result);
            drop(admission);
        }
    }
}

/// Internal state of a transport implementation.
pub struct TransportState {
    /// Requests awaiting sequence assignment by the transport owner.
    outgoing_recv: tokio::sync::mpsc::Receiver<OutgoingMessage>,
    /// State of pending requests
    message_states: HashMap<u32, MessageState>,
    /// Next identifier for this association; exhaustion requires retirement.
    next_request_id: Option<NonZeroU32>,
    /// Secure channel
    pub channel_state: Arc<SecureChannelState>,
    /// Maximum chunks in one response, including its final chunk.
    max_chunk_count: usize,
    /// Maximum complete unencrypted response body, rather than a per-chunk bound.
    max_message_size: usize,
    /// Last decoded sequence number
    sequence_numbers: SequenceNumberHandle,
}

#[derive(Debug, Clone, Copy)]
pub(super) enum TransportCloseState {
    Open,
    Closing(StatusCode),
    Closed(StatusCode),
}

#[derive(Debug)]
/// Result of polling a transport implementation.
/// This represents a single iteration of the transport event loop.
pub enum TransportPollResult {
    /// An outgoing message was received and enqueued.
    OutgoingMessage,
    /// An outgoing message was sent to the server.
    OutgoingMessageSent,
    /// An incoming message was received from the server.
    IncomingMessage,
    /// An error occured that is recoverable, so the transport can continue and
    /// simply fail the request.
    RecoverableError(StatusCode),
    /// The transport was closed with the given status code.
    Closed(StatusCode),
}

/// An outgoing message to be sent by the transport.
pub struct OutgoingMessage {
    /// The actual request message to send.
    pub request: RequestMessage,
    /// A callback that should be called when a response is received.
    pub callback: Option<ReplySender>,
    /// Deadline for the request.
    pub deadline: Instant,
    /// Admission follows the native owner even when its caller has been cancelled.
    pub(crate) admission: Arc<RequestAdmission>,
}

impl TransportState {
    /// Create a new transport state.
    pub fn new(
        channel_state: Arc<SecureChannelState>,
        outgoing_recv: RequestRecv,
        config: &TransportConfiguration,
    ) -> Self {
        let legacy_sequence_numbers = channel_state
            .secure_channel()
            .read()
            .security_policy()
            .legacy_sequence_numbers();
        Self {
            channel_state,
            outgoing_recv,
            message_states: HashMap::new(),
            next_request_id: Some(NonZeroU32::MIN),
            sequence_numbers: SequenceNumberHandle::new(legacy_sequence_numbers),
            max_chunk_count: config.max_chunk_count,
            max_message_size: config.max_message_size,
        }
    }

    /// Wait for an outgoing message and retire timed-out response owners.
    /// An error requires immediate association retirement; identifiers are never reused.
    pub async fn wait_for_outgoing_message(
        &mut self,
    ) -> Result<Option<AdmittedRequest>, StatusCode> {
        loop {
            let timeout = match self.next_timeout() {
                Some(deadline) => Either::Left(tokio::time::sleep_until(deadline.into())),
                None => Either::Right(futures::future::pending::<()>()),
            };
            tokio::select! {
                _ = timeout => continue,
                outgoing = self.outgoing_recv.recv() => {
                    let Some(OutgoingMessage { request, callback, deadline, admission }) = outgoing else {
                        return Ok(None);
                    };
                    if Instant::now() >= deadline {
                        drop(request);
                        drop(admission);
                        if let Some(callback) = callback { callback.complete(Err(StatusCode::BadTimeout)); }
                        continue;
                    }
                    if callback.as_ref().is_some_and(ReplySender::is_closed) {
                        drop(request);
                        drop(callback);
                        drop(admission);
                        continue;
                    }
                    let Some(identifier) = self.next_request_id else {
                        drop(request);
                        drop(admission);
                        if let Some(callback) = callback { callback.complete(Err(StatusCode::BadTcpNotEnoughResources)); }
                        // Late replies cannot alias a new operation after UInt32 exhaustion.
                        return Err(StatusCode::BadTcpNotEnoughResources);
                    };
                    let request_id = identifier.get();
                    self.next_request_id = identifier.checked_add(1);
                    match self.message_states.entry(request_id) {
                        Entry::Vacant(entry) => {
                            entry.insert(MessageState {
                                callback, chunks: Vec::new(), body_bytes: 0,
                                request_handle: request.request_header().request_handle,
                                security_token_request: matches!(&request, RequestMessage::OpenSecureChannel(_)),
                                deadline, admission: Arc::clone(&admission),
                            });
                            return Ok(Some(AdmittedRequest { request, request_id, deadline, admission }));
                        },
                        Entry::Occupied(_) => {
                            drop(request);
                            drop(admission);
                            if let Some(callback) = callback { callback.complete(Err(StatusCode::BadInvalidState)); }
                            return Err(StatusCode::BadInvalidState);
                        },
                    }
                }
            }
        }
    }

    /// A no-response command releases its state only after the native writer drains.
    pub(super) fn message_sent(&mut self, request_id: u32) {
        if self
            .message_states
            .get(&request_id)
            .is_some_and(|state| state.callback.is_none())
        {
            self.message_states.remove(&request_id);
        }
    }

    /// Recheck before encoding another chunk or polling the real writer.
    pub(super) fn send_abandoned(&self, request_id: u32, deadline: Instant) -> Option<StatusCode> {
        if Instant::now() >= deadline {
            Some(StatusCode::BadTimeout)
        } else if self
            .message_states
            .get(&request_id)
            .is_some_and(|state| state.callback.as_ref().is_some_and(ReplySender::is_closed))
        {
            Some(StatusCode::BadRequestCancelledByClient)
        } else {
            None
        }
    }

    /// Also observe abandonment while the native writer is blocked. Requests
    /// without callbacks still obey their deadline (e.g. CloseSecureChannel).
    pub(super) async fn wait_for_send_abandonment(
        &mut self,
        request_id: u32,
        deadline: Instant,
    ) -> StatusCode {
        if let Some(callback) = self
            .message_states
            .get_mut(&request_id)
            .and_then(|state| state.callback.as_mut())
        {
            tokio::select! {
                biased;
                _ = tokio::time::sleep_until(deadline.into()) => StatusCode::BadTimeout,
                _ = callback.closed() => StatusCode::BadRequestCancelledByClient,
            }
        } else {
            tokio::time::sleep_until(deadline.into()).await;
            StatusCode::BadTimeout
        }
    }

    /// Store incoming messages in the message state.
    pub fn handle_incoming_message(&mut self, message: Message) -> Result<(), StatusCode> {
        let status = match message {
            Message::Acknowledge(ack) => {
                debug!("Reader got an unexpected ack {:?}", ack);
                StatusCode::BadUnexpectedError
            }
            Message::Chunk(chunk) => self.process_chunk(chunk).err().unwrap_or(StatusCode::Good),
            Message::Error(error) => {
                error!(
                    "Received error {} from server. Reason: {}",
                    error.error, error.reason
                );
                error.error
            }
            m => {
                error!("Expected a recognized message, got {:?}", m);
                StatusCode::BadUnexpectedError
            }
        };

        if status.is_good() {
            Ok(())
        } else {
            Err(status)
        }
    }

    /// Call this if sending a message fails. This will notify the waiting request
    /// that the message could not be sent.
    pub fn message_send_failed(&mut self, request_id: u32, err: StatusCode) {
        if let Some(message_state) = self.message_states.remove(&request_id) {
            message_state.finish(Err(err));
        }
    }

    fn next_timeout(&mut self) -> Option<Instant> {
        let now = Instant::now();
        let mut next_timeout = None;
        let mut timed_out = Vec::new();
        for (id, state) in &self.message_states {
            if state.deadline <= now {
                timed_out.push(*id);
            } else {
                match &next_timeout {
                    Some(t) if *t > state.deadline => next_timeout = Some(state.deadline),
                    None => next_timeout = Some(state.deadline),
                    _ => {}
                }
            }
        }
        for id in timed_out {
            if let Some(state) = self.message_states.remove(&id) {
                debug!("Message {} timed out", id);
                state.finish(Err(StatusCode::BadTimeout));
            }
        }
        next_timeout
    }

    fn process_chunk(&mut self, chunk: MessageChunk) -> Result<(), StatusCode> {
        let secure_channel = trace_read_lock!(self.channel_state.secure_channel());
        let chunk = secure_channel.verify_and_remove_security(chunk.data)?;

        let chunk_info = chunk.chunk_info(&secure_channel)?;
        drop(secure_channel);
        let req_id = chunk_info.sequence_header.request_id;

        self.sequence_numbers
            .validate_and_increment(chunk_info.sequence_header.sequence_number)?;

        // We do not care at all about incoming messages without a
        // corresponding request.
        let Some(message_state) = self.message_states.get_mut(&req_id) else {
            trace!(
                "Received chunk for unknown request id {}:{}. Ignoring.",
                req_id,
                chunk_info.sequence_header.sequence_number
            );

            return Ok(());
        };

        // Always authenticate and advance the channel sequence first. A late
        // service body has no remaining consumer, so release its partial owner
        // before allocating or decoding more payload. Key updates are channel
        // maintenance and must survive a cancelled observer.
        let expired = Instant::now() >= message_state.deadline;
        if !message_state.security_token_request
            && (expired
                || message_state
                    .callback
                    .as_ref()
                    .is_some_and(ReplySender::is_closed))
        {
            self.message_send_failed(
                req_id,
                if expired {
                    StatusCode::BadTimeout
                } else {
                    StatusCode::BadRequestCancelledByClient
                },
            );
            return Ok(());
        }

        match chunk_info.message_header.is_final {
            MessageIsFinalType::FinalError => {
                warn!("Discarding chunk marked in as final error");
                self.message_send_failed(req_id, StatusCode::BadCommunicationError);
            }
            MessageIsFinalType::Intermediate | MessageIsFinalType::Final => {
                trace!(
                    "receive chunk {}:{}. Length {}",
                    chunk_info.sequence_header.request_id,
                    chunk_info.sequence_header.sequence_number,
                    chunk_info.body_length
                );

                let Some(body_bytes) = message_state.body_bytes.checked_add(chunk_info.body_length)
                else {
                    self.message_send_failed(req_id, StatusCode::BadEncodingLimitsExceeded);
                    return Ok(());
                };
                // Part 6 limits include the final chunk. Check before retaining
                // this chunk or allocating any decoded response objects.
                if (self.max_chunk_count > 0 && message_state.chunks.len() >= self.max_chunk_count)
                    || (self.max_message_size > 0 && body_bytes > self.max_message_size)
                {
                    self.message_send_failed(req_id, StatusCode::BadEncodingLimitsExceeded);
                    return Ok(());
                }
                message_state.body_bytes = body_bytes;
                message_state.chunks.push(chunk);
                if matches!(
                    chunk_info.message_header.is_final,
                    MessageIsFinalType::Intermediate
                ) {
                    return Ok(());
                }
                let message_state = self
                    .message_states
                    .remove(&req_id)
                    .ok_or(StatusCode::BadInvalidState)?;
                let message = match self.turn_received_chunks_into_message(&message_state.chunks) {
                    Ok(message) => message,
                    Err(error) => {
                        let status = error.status();
                        message_state.finish(Err(status));
                        return Err(status);
                    }
                };

                if message.response_header().request_handle != message_state.request_handle
                    || (matches!(&message, ResponseMessage::OpenSecureChannel(_))
                        && !message_state.security_token_request)
                {
                    message_state.finish(Err(StatusCode::BadUnknownResponse));
                    return Err(StatusCode::BadUnknownResponse);
                }

                // If the message is a response to opening a secure channel, we need to update encryption keys
                // right now. If we wait, we risk new messages using the new encryption keys arriving before
                // we've updated the secure channel.
                if let ResponseMessage::OpenSecureChannel(msg) = &message {
                    self.channel_state.end_issue_or_renew_secure_channel(msg)?;
                }

                message_state.finish(Ok(message));
            }
        }
        Ok(())
    }

    fn turn_received_chunks_into_message(
        &mut self,
        chunks: &[MessageChunk],
    ) -> Result<ResponseMessage, Error> {
        // Validate that all chunks have incrementing sequence numbers and valid chunk types
        let secure_channel = trace_read_lock!(self.channel_state.secure_channel());
        Chunker::validate_chunks(&secure_channel, chunks)?;
        // Now decode
        Chunker::decode(chunks, &secure_channel, None)
    }

    /// Close the transport, aborting any pending requests.
    /// If `status` is good, the pending requests will be terminated with
    /// `BadConnectionClosed`.
    pub async fn close(&mut self, status: StatusCode) -> StatusCode {
        // If the status is good, we still want to send a bad status code
        // to the pending requests. They didn't succeed, after all.
        let request_status = if status.is_good() {
            StatusCode::BadConnectionClosed
        } else {
            status
        };

        for (_, pending) in self.message_states.drain() {
            pending.finish(Err(request_status));
        }

        // Make sure we also send a bad status for any remaining messages in the queue
        // Close the channel first.
        self.outgoing_recv.close();

        // recv is no longer blocking.
        while let Some(msg) = self.outgoing_recv.recv().await {
            let OutgoingMessage {
                request,
                callback,
                admission,
                ..
            } = msg;
            drop(request);
            drop(admission);
            if let Some(callback) = callback {
                callback.complete(Err(request_status));
            }
        }

        status
    }
}
