use opcua_core::messages::OutboundMessage;
use std::{num::NonZeroU32, sync::Arc, time::Instant};

use futures::future::Either;
use opcua_core::{
    comms::sequence_number::SequenceNumberHandle, trace_read_lock, trace_write_lock,
    ResponseMessage,
};
use opcua_types::admission::Decoded;
use tracing::trace;

use opcua_core::comms::{
    chunker::Chunker, message_chunk::MessageIsFinalType, received_chunk::ReceivedChunk,
    received_chunks::ReceivedChunks, tcp_codec::Message,
};
use opcua_types::{Error, StatusCode};

use crate::transport::{
    admission::RequestRecv,
    admission::{reply::ReplySender, AdmittedRequest, RequestAdmission},
    pending::PendingRequests,
    state::SecureChannelState,
    tcp::TransportConfiguration,
};

#[cfg(test)]
#[path = "core_response_tests.rs"]
mod response_tests;

/// In-flight response ownership and the exact request that may consume it.
pub(crate) struct MessageState {
    /// The one waiting service owner; closure does not cancel channel-key maintenance.
    pub(super) callback: Option<ReplySender>,
    /// Verified chunks in arrival order, including legitimate sequence wrap.
    chunks: ReceivedChunks,
    /// Complete unencrypted Message body bytes accumulated before decoding.
    body_bytes: usize,
    /// Exact original common-header correlation, independent of transport RequestId.
    request_handle: u32,
    /// Exact native transport identifier assigned once by this association.
    request_id: u32,
    /// Only an original OpenSecureChannel request may update native keys.
    security_token_request: bool,
    /// The caller's original absolute deadline.
    pub(super) deadline: Instant,
    /// Count charge shared with any native send buffer still carrying this request.
    admission: RequestAdmission,
}

impl MessageState {
    /// Discard partial bytes before the reply becomes observable or credit is released.
    pub(super) fn finish(self, result: Result<Decoded<ResponseMessage>, Error>) {
        let Self {
            callback,
            chunks,
            admission,
            request_id,
            request_handle,
            ..
        } = self;
        let result =
            result.map_err(|error| error.with_context(Some(request_id), Some(request_handle)));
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
    outgoing_recv: RequestRecv,
    /// State of pending requests
    message_states: PendingRequests,
    /// Next identifier for this association; exhaustion requires retirement.
    next_request_id: Option<NonZeroU32>,
    /// Secure channel
    pub channel_state: Arc<SecureChannelState>,
    /// Maximum chunks in one response, including its final chunk.
    max_chunk_count: usize,
    /// Maximum complete unencrypted response body, rather than a per-chunk bound.
    max_message_size: usize,
    /// Last decoded sequence number
    sequence_numbers: Option<SequenceNumberHandle>,
    /// The original pending OPN blocks further sequence assignment until its response.
    security_token_request: Option<u32>,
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
    pub request: opcua_core::messages::body::MessageBody,
    /// A callback that should be called when a response is received.
    pub callback: Option<ReplySender>,
    /// Deadline for the request.
    pub deadline: Instant,
    /// Admission follows the native owner even when its caller has been cancelled.
    pub(crate) admission: RequestAdmission,
}

impl TransportState {
    /// Create a new transport state.
    pub fn new(
        channel_state: Arc<SecureChannelState>,
        mut outgoing_recv: RequestRecv,
        config: &TransportConfiguration,
    ) -> Result<Self, StatusCode> {
        let message_states = outgoing_recv
            .pending
            .take()
            .ok_or(StatusCode::BadInvalidState)?;
        if !message_states.is_admitted_by(
            channel_state
                .secure_channel()
                .read()
                .context()
                .allocation_budget(),
        ) {
            return Err(StatusCode::BadInvalidArgument);
        }
        let legacy_sequence_numbers = channel_state
            .secure_channel()
            .read()
            .security_policy()
            .legacy_sequence_numbers();
        Ok(Self {
            channel_state,
            outgoing_recv,
            message_states,
            next_request_id: Some(NonZeroU32::MIN),
            sequence_numbers: Some(SequenceNumberHandle::new(legacy_sequence_numbers)),
            security_token_request: None,
            max_chunk_count: config.max_chunk_count,
            max_message_size: config.max_message_size,
        })
    }

    /// Wait for an outgoing message and retire timed-out response owners.
    /// An error requires immediate association retirement; identifiers are never reused.
    pub async fn wait_for_outgoing_message(
        &mut self,
    ) -> Result<Option<AdmittedRequest>, StatusCode> {
        loop {
            if let Some(id) = self.security_token_request {
                let deadline = self
                    .message_states
                    .get(&id)
                    .ok_or(StatusCode::BadInvalidState)?
                    .deadline;
                let now = Instant::now();
                if now >= deadline {
                    return Err(StatusCode::BadTimeout);
                }
                // Keep other original response deadlines progressing while OPN gates new encoding.
                let wake_at = self
                    .message_states
                    .retire_expired(now)
                    .map_or(deadline, |next| next.min(deadline));
                // The incoming branch keeps progressing; cancellation of this wait loses no state.
                tokio::time::sleep_until(wake_at.into()).await;
                continue;
            }
            let timeout = match self.message_states.retire_expired(Instant::now()) {
                Some(deadline) => Either::Left(tokio::time::sleep_until(deadline.into())),
                None => Either::Right(futures::future::pending::<()>()),
            };
            tokio::select! {
                _ = timeout => continue,
                outgoing = self.outgoing_recv.recv() => {
                    let Some(OutgoingMessage { request, mut callback, deadline, admission }) = outgoing else {
                        return Ok(None);
                    };
                    if Instant::now() >= deadline {
                        drop(request);
                        drop(admission);
                        if let Some(callback) = callback { callback.complete(Err(StatusCode::BadTimeout.into())); }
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
                        if let Some(callback) = callback { callback.complete(Err(StatusCode::BadTcpNotEnoughResources.into())); }
                        // Late replies cannot alias a new operation after UInt32 exhaustion.
                        return Err(StatusCode::BadTcpNotEnoughResources);
                    };
                    let request_id = identifier.get();
                    self.next_request_id = identifier.checked_add(1);
                    let allocation_budget = self.channel_state.secure_channel().read().context().allocation_budget().clone();
                    let result = self.message_states.insert_with(request_id, || MessageState {
                        callback: callback.take(), chunks: ReceivedChunks::new(&allocation_budget), body_bytes: 0,
                        request_handle: request.request_handle(), request_id,
                        security_token_request: request.message_type() == opcua_core::comms::message_chunk::MessageChunkType::OpenSecureChannel,
                        deadline, admission: admission.clone(),
                    });
                    if let Err(status) = result {
                        drop(request);
                        drop(admission);
                        if let Some(callback) = callback { callback.complete(Err(status.into())); }
                        return Err(status);
                    }
                    if request.message_type() == opcua_core::comms::message_chunk::MessageChunkType::OpenSecureChannel {
                        self.security_token_request = Some(request_id);
                    }
                    return Ok(Some(AdmittedRequest { request, request_id, deadline, admission }));
                }
            }
        }
    }

    /// A no-response command releases its state only after the native writer drains.
    pub(super) fn message_sent(&mut self, request_id: u32) {
        if self
            .message_states
            .get(&request_id)
            .is_some_and(|state| state.callback.is_none() && !state.security_token_request)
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
    pub fn handle_incoming_message(&mut self, message: Message) -> Result<(), Error> {
        match message {
            Message::Acknowledge(_) => Err(Error::new(
                StatusCode::BadUnexpectedError,
                "Unexpected UA TCP ACK after connection establishment",
            )),
            Message::Chunk(chunk) => self
                .process_chunk(chunk)
                .map_err(|status| Error::new(status, "Authenticated reply chunk rejected")),
            Message::Error(error) => Err(Error::new(error.error, "Peer sent a UA TCP Error")),
            _ => Err(Error::new(
                StatusCode::BadUnexpectedError,
                "Unexpected UA TCP message during service exchange",
            )),
        }
    }

    /// Complete the exact original request with the native failure and its correlation.
    pub fn message_send_failed(&mut self, request_id: u32, error: Error) {
        if self.security_token_request == Some(request_id) {
            self.security_token_request = None;
        }
        if let Some(message_state) = self.message_states.remove(&request_id) {
            message_state.finish(Err(error));
        }
    }

    fn process_chunk(&mut self, chunk: ReceivedChunk) -> Result<(), StatusCode> {
        let mut secure_channel = trace_write_lock!(self.channel_state.secure_channel());
        let (chunk, chunk_info) =
            secure_channel.receive_chunk(chunk, &mut self.sequence_numbers)?;
        drop(secure_channel);
        let req_id = chunk_info.sequence_header.request_id;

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
                Error::from(if expired {
                    StatusCode::BadTimeout
                } else {
                    StatusCode::BadRequestCancelledByClient
                }),
            );
            return Ok(());
        }

        match chunk_info.message_header.is_final {
            MessageIsFinalType::FinalError => {
                let error = {
                    let channel = self.channel_state.secure_channel().read();
                    chunk.abort_error(&chunk_info, &channel.decoding_options())
                };
                self.message_send_failed(req_id, error.unwrap_or_else(std::convert::identity));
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
                    self.message_send_failed(req_id, StatusCode::BadEncodingLimitsExceeded.into());
                    return Ok(());
                };
                // Part 6 limits include the final chunk. Check before retaining
                // this chunk or allocating any decoded response objects.
                if (self.max_chunk_count > 0 && message_state.chunks.len() >= self.max_chunk_count)
                    || (self.max_message_size > 0 && body_bytes > self.max_message_size)
                {
                    self.message_send_failed(req_id, StatusCode::BadEncodingLimitsExceeded.into());
                    return Ok(());
                }
                message_state.body_bytes = body_bytes;
                if let Err(error) = message_state.chunks.push(chunk) {
                    self.message_send_failed(req_id, error.status().into());
                    return Err(error.status());
                }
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
                        message_state.finish(Err(error));
                        return Err(status);
                    }
                };

                if message.as_ref().response_header().request_handle != message_state.request_handle
                    || (matches!(message.as_ref(), ResponseMessage::OpenSecureChannel(_))
                        && !message_state.security_token_request)
                {
                    message_state.finish(Err(StatusCode::BadUnknownResponse.into()));
                    return Err(StatusCode::BadUnknownResponse);
                }

                // If the message is a response to opening a secure channel, we need to update encryption keys
                // right now. If we wait, we risk new messages using the new encryption keys arriving before
                // we've updated the secure channel.
                if let ResponseMessage::OpenSecureChannel(msg) = message.as_ref() {
                    self.channel_state.end_issue_or_renew_secure_channel(msg)?;
                    self.security_token_request = None;
                } else if message_state.security_token_request {
                    let status = message.response_header().service_result;
                    message_state.finish(Err(status.into()));
                    return Err(if status.is_bad() {
                        status
                    } else {
                        StatusCode::BadUnknownResponse
                    });
                }

                message_state.finish(Ok(message));
            }
        }
        Ok(())
    }

    fn turn_received_chunks_into_message(
        &mut self,
        chunks: &ReceivedChunks,
    ) -> Result<Decoded<ResponseMessage>, Error> {
        // Validate that all chunks have incrementing sequence numbers and valid chunk types
        let secure_channel = trace_read_lock!(self.channel_state.secure_channel());
        Chunker::validate_chunks(&secure_channel, chunks.iter())?;
        // Now decode
        Chunker::decode(chunks.iter(), &secure_channel, None)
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

        self.security_token_request = None;
        for (_, pending) in self.message_states.drain() {
            pending.finish(Err(request_status.into()));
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
                callback.complete(Err(request_status.into()));
            }
        }

        status
    }
}
