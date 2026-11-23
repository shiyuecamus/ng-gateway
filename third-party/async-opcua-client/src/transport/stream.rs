use ng_gateway_runtime::admission::ByteBudget;
use opcua_core::comms::frame_buffer::FrameBuffer;
use opcua_core::comms::url::EndpointUrl;
use opcua_core::messages::OutboundMessage;
use opcua_types::admission::{DecodeScope, Decoded};
use std::{future::Future, sync::Arc, time::Instant};

use futures::StreamExt;
use opcua_core::comms::frame_reader::FrameReader;
use opcua_core::{
    comms::{
        buffer::SendBuffer,
        secure_channel::SecureChannel,
        tcp_codec::{FrameSizeLimit, Message},
        tcp_types::{AcknowledgeMessage, HelloMessage, ReverseHelloMessage, MIN_CHUNK_SIZE},
    },
    sync::RwLock,
    trace_read_lock,
};
use opcua_crypto::SecurityPolicy;
use opcua_types::{DecodingOptions, Error, StatusCode};
use tokio::io::{AsyncRead, AsyncWrite, AsyncWriteExt};
use tracing::error;

use crate::transport::{
    admission::{AdmittedRequest, RequestAdmission},
    core::{TransportCloseState, TransportState},
    state::SecureChannelState,
    tcp::TransportConfiguration,
    Connector, Transport, TransportPollResult,
};

/// Result of a stream connection attempt, containing the read and write streams, and the
/// actual endpoint URL used.
pub struct StreamConnection<R, W> {
    reader: FrameReader<R>,
    writer: W,
    endpoint_url: EndpointUrl,
}

impl<R, W> StreamConnection<R, W> {
    /// Create a new `StreamConnection`.
    pub fn new(reader: FrameReader<R>, writer: W, endpoint_url: EndpointUrl) -> Self {
        Self {
            reader,
            writer,
            endpoint_url,
        }
    }
}

/// Generic stream connector implementation.
/// This is the core of any TCP-based connector, and can be used to implement
/// custom connectors by providing a custom connection function.
///
/// The connector function receives the endpoint URL, decoding options and the validated receive-frame ceiling,
/// and return a future that resolves to a read stream, a write stream, and
/// the actual endpoint URL used. The endpoint URL may differ from the requested
/// one in some cases, like for reverse connections, or if the connection layer
/// does some manner of translation. It is used in the `Hello` message
/// produced by the connector.
///
/// To use, simply create a new `StreamConnector` with the desired
/// connection function and default endpoint URL, and use it directly as
/// a `Connector`. `C` does _not_ need to be cancellation safe.
///
/// For instance, the built-in TCP connector parses the endpoint URL,
/// creates a TCP stream, then splits it into read and write halves.
///
/// # Cancellation Safety
///
/// We rely on the cancellation safety of `StreamExt::next` on `AsyncRead`,
/// and `AsyncWriteExt::write` on `AsyncWrite`. Any custom implementation
/// must preserve this property, or risk weird behavior as incoming or outgoing
/// data is lost.
pub struct StreamConnector<R, W, C, F> {
    connector: C,
    default_endpoint_url: EndpointUrl,
    // fn() -> T is covariant in T, so this makes the struct
    // covariant in R, W, F.
    _f: std::marker::PhantomData<fn() -> F>,
    _r: std::marker::PhantomData<fn() -> R>,
    _w: std::marker::PhantomData<fn() -> W>,
}

impl<R, W, C, F> StreamConnector<R, W, C, F>
where
    R: AsyncRead + Unpin + Send + Sync + 'static,
    W: AsyncWrite + Unpin + Send + Sync + 'static,
    C: Fn(EndpointUrl, DecodingOptions<'static>, FrameSizeLimit, ByteBudget) -> F + Send + Sync,
    F: Future<Output = Result<StreamConnection<R, W>, Error>> + Send + Sync,
{
    /// Create a new `StreamConnector` with the given connector function and default endpoint URL.
    pub fn new(connector: C, default_endpoint_url: EndpointUrl) -> Self {
        Self {
            connector,
            default_endpoint_url,
            _f: std::marker::PhantomData,
            _r: std::marker::PhantomData,
            _w: std::marker::PhantomData,
        }
    }

    async fn hello_exchange(
        reader: &mut FrameReader<R>,
        writer: &mut W,
        endpoint_url: &str,
        config: &TransportConfiguration,
    ) -> Result<AcknowledgeMessage, Error> {
        let hello = HelloMessage::new(
            endpoint_url,
            config.send_buffer_size,
            config.recv_buffer_size,
            config.max_message_size,
            config.max_chunk_count,
        );
        tracing::trace!("Send hello message: {hello:?}");

        let encoded = FrameBuffer::encode(&hello, reader.allocation_budget())?;
        writer.write_all(encoded.as_ref()).await.map_err(|err| {
            error!("Cannot send hello to server, err = {}", err);
            Error::new(
                StatusCode::BadCommunicationError,
                format!("Cannot send hello to server, err = {}", err),
            )
        })?;
        writer.flush().await.map_err(|err| {
            Error::new(
                StatusCode::BadCommunicationError,
                format!("Cannot send hello to server, err = {}", err),
            )
        })?;
        match reader.next().await {
            Some(Ok(Message::Acknowledge(ack))) => {
                validate_acknowledge(&hello, &ack)?;
                tracing::trace!("Received acknowledgement: {:?}", ack);
                Ok(ack)
            }
            other => {
                error!(
                    "Unexpected error while waiting for server ACK. Expected ACK, got {:?}",
                    other
                );
                Err(Error::new(
                    StatusCode::BadConnectionClosed,
                    format!(
                        "Unexpected error while waiting for server ACK. Expected ACK, got {:?}",
                        other
                    ),
                ))
            }
        }
    }

    async fn connect_inner(
        &self,
        secure_channel: &RwLock<SecureChannel>,
        config: &TransportConfiguration,
    ) -> Result<(StreamConnection<R, W>, AcknowledgeMessage, SecurityPolicy), Error> {
        let (decoding_options, policy, budget) = {
            let secure_channel = trace_read_lock!(secure_channel);
            let budget = secure_channel.context().allocation_budget().clone();
            (
                secure_channel.decoding_options(),
                secure_channel.security_policy(),
                budget,
            )
        };
        if !self.default_endpoint_url.is_admitted_by(&budget) {
            return Err(StatusCode::BadInvalidArgument.into());
        }
        let mut connection = (self.connector)(
            self.default_endpoint_url.clone(),
            decoding_options,
            FrameSizeLimit::try_from(config.recv_buffer_size)
                .map_err(|status| Error::new(status, "Invalid local receive-frame size"))?,
            budget.clone(),
        )
        .await?;

        if !connection.endpoint_url.is_admitted_by(&budget) {
            return Err(StatusCode::BadInvalidArgument.into());
        }
        let ack = Self::hello_exchange(
            &mut connection.reader,
            &mut connection.writer,
            connection.endpoint_url.as_ref(),
            config,
        )
        .await?;
        connection.reader.codec_mut().restrict_frame_size(
            FrameSizeLimit::try_from(ack.send_buffer_size)
                .map_err(|status| Error::new(status, "Invalid negotiated receive-frame size"))?,
        );

        Ok((connection, ack, policy))
    }
}

impl<R, W, C, F> Connector for StreamConnector<R, W, C, F>
where
    R: AsyncRead + Unpin + Send + Sync + 'static,
    W: AsyncWrite + Unpin + Send + Sync + 'static,
    C: Fn(EndpointUrl, DecodingOptions<'static>, FrameSizeLimit, ByteBudget) -> F + Send + Sync,
    F: Future<Output = Result<StreamConnection<R, W>, Error>> + Send + Sync,
{
    type Transport = StreamTransport<R, W>;

    async fn connect(
        &self,
        channel: Arc<SecureChannelState>,
        outgoing_recv: crate::transport::admission::RequestRecv,
        config: TransportConfiguration,
    ) -> Result<StreamTransport<R, W>, Error> {
        let (connection, ack, policy) = self
            .connect_inner(channel.secure_channel(), &config)
            .await?;
        let mut buffer = SendBuffer::new(
            config.send_buffer_size,
            config.max_message_size,
            config.max_chunk_count,
            policy.legacy_sequence_numbers(),
        );
        buffer.revise(
            ack.receive_buffer_size as usize,
            ack.max_message_size as usize,
            ack.max_chunk_count as usize,
        );

        Ok(StreamTransport {
            state: TransportState::new(channel, outgoing_recv, &config)?,
            read: Some(connection.reader),
            write: Some(connection.writer),
            active_send: None,
            retired_send: None,
            send_buffer: buffer,
            should_close: false,
            closed: TransportCloseState::Open,
            connected_url: connection.endpoint_url,
        })
    }

    fn default_endpoint(
        &self,
        budget: &ByteBudget,
    ) -> Result<Decoded<opcua_types::EndpointDescription>, Error> {
        if !self.default_endpoint_url.is_admitted_by(budget) {
            return Err(StatusCode::BadInvalidArgument.into());
        }
        opcua_types::EndpointDescription::unsecured(
            self.default_endpoint_url.as_ref(),
            DecodeScope::new(budget),
        )
    }
}

/// The encoded request keeps its native admission until transmission or owner drop.
struct ActiveSend {
    request_id: u32,
    deadline: Instant,
    _admission: RequestAdmission,
}

/// Stream-based transport implementation.
/// This serves as the transport layer for OPC-UA over TCP, relying on
/// sending and receiving framed messages over a raw binary stream.
pub struct StreamTransport<R, W> {
    state: TransportState,
    read: Option<FrameReader<R>>,
    write: Option<W>,
    send_buffer: SendBuffer,
    // Declare send guards after the buffer: field drop order releases payloads first.
    active_send: Option<ActiveSend>,
    retired_send: Option<ActiveSend>,
    should_close: bool,
    closed: TransportCloseState,
    connected_url: EndpointUrl,
}

impl<R: AsyncRead + Unpin, W: AsyncWrite + Unpin> StreamTransport<R, W> {
    /// Select can finish the writer future while choosing a ready read branch.
    /// Actual buffer progress owns finalization independently of that selection.
    fn retire_completed_send(&mut self) {
        if !self.send_buffer.can_read() && !self.send_buffer.should_encode_chunks() {
            if let Some(active) = self.active_send.take() {
                self.state.message_sent(active.request_id);
            }
        }
    }

    fn handle_incoming_message(
        &mut self,
        incoming: Option<Result<Message, Error>>,
    ) -> TransportPollResult {
        let Some(incoming) = incoming else {
            return TransportPollResult::Closed(StatusCode::BadCommunicationError);
        };
        match incoming {
            Ok(message) => {
                if let Err(e) = self.state.handle_incoming_message(message) {
                    TransportPollResult::Closed(e.status())
                } else {
                    TransportPollResult::IncomingMessage
                }
            }
            Err(err) => {
                error!("Error reading from stream {}", err);
                TransportPollResult::Closed(err.status())
            }
        }
    }

    async fn poll_inner(&mut self) -> TransportPollResult {
        if let Some(active) = &self.active_send {
            let (request_id, deadline) = (active.request_id, active.deadline);
            if let Some(status) = self.state.send_abandoned(request_id, deadline) {
                self.state.message_send_failed(request_id, status.into());
                // Chunk sequence numbers may already be assigned. Never resume
                // this association or attempt to flush its remaining bytes.
                return TransportPollResult::Closed(StatusCode::BadConnectionClosed);
            }
        }
        if self.send_buffer.should_encode_chunks() {
            let secure_channel = trace_read_lock!(self.state.channel_state.secure_channel());
            if let Err(error) = self.send_buffer.encode_next_chunk(&secure_channel) {
                return TransportPollResult::Closed(error);
            }
        }
        let Some(read) = self.read.as_mut() else {
            return TransportPollResult::Closed(StatusCode::BadConnectionClosed);
        };
        let Some(write) = self.write.as_mut() else {
            return TransportPollResult::Closed(StatusCode::BadConnectionClosed);
        };
        if self.send_buffer.can_read() {
            let Some(active) = self.active_send.as_ref() else {
                return TransportPollResult::Closed(StatusCode::BadInvalidState);
            };
            let (request_id, deadline) = (active.request_id, active.deadline);
            let write_channel = Arc::clone(&self.state.channel_state);
            tokio::select! {
                biased;
                status = self.state.wait_for_send_abandonment(request_id, deadline) => {
                    self.state.message_send_failed(request_id, status.into());
                    TransportPollResult::Closed(StatusCode::BadConnectionClosed)
                }
                result = self.send_buffer.read_into_async(write, write_channel.secure_channel()) => {
                    if let Err(error) = result {
                        error!("write bytes task failed: {}", error);
                        return TransportPollResult::Closed(error.status());
                    }
                    TransportPollResult::OutgoingMessageSent
                }
                incoming = read.next() => self.handle_incoming_message(incoming),
            }
        } else {
            if self.should_close {
                return TransportPollResult::Closed(StatusCode::Good);
            }
            tokio::select! {
                outgoing = self.state.wait_for_outgoing_message() => {
                    let AdmittedRequest { request: outgoing, request_id, deadline, admission } = match outgoing {
                        Ok(Some(outgoing)) => outgoing,
                        Ok(None) => return TransportPollResult::Closed(StatusCode::Good),
                        Err(status) => return TransportPollResult::Closed(status),
                    };
                    let close_connection = outgoing.message_type() == opcua_core::comms::message_chunk::MessageChunkType::CloseSecureChannel;
                    self.active_send = Some(ActiveSend { request_id, deadline, _admission: admission });
                    let secure_channel = trace_read_lock!(self.state.channel_state.secure_channel());
                    if let Err(error) = self.send_buffer.write(request_id, outgoing, &secure_channel) {
                        drop(secure_channel);
                        let status=error.status();
                        self.state.message_send_failed(request_id, error);
                        // The association cannot retain a partly encoded command
                        // after releasing its native request admission.
                        TransportPollResult::Closed(status)
                    } else {
                        self.should_close = close_connection;
                        TransportPollResult::OutgoingMessage
                    }
                }
                incoming = read.next() => self.handle_incoming_message(incoming),
            }
        }
    }
}

impl<R, W> Transport for StreamTransport<R, W>
where
    R: AsyncRead + Unpin + Send + Sync + 'static,
    W: AsyncWrite + Unpin + Send + Sync + 'static,
{
    async fn poll(&mut self) -> TransportPollResult {
        // We want poll to be cancel safe, this means that if we stop polling
        // a future returned from poll, we do not lose data or get in an
        // inconsistent state.
        // `poll_inner` is cancel safe, because all the async methods it
        // calls are cancel safe, and it only ever finishes one future.
        // The only thing that isn't cancel safe is when we close the channel.
        // `close` can be called multiple times, and will continue where it left off,
        // so all we have to do is keep calling close until we manage to complete it,
        // and _then_ we can set the state to `closed`.
        match self.closed {
            TransportCloseState::Open => {}
            TransportCloseState::Closing(c) => {
                // Close is kind-of cancel safe, in that
                // calling it multiple times is safe.
                drop(self.read.take());
                drop(self.write.take());
                if let Some(active) = self.active_send.take() {
                    self.retired_send = Some(active);
                }
                let r = self.state.close(c).await;
                self.closed = TransportCloseState::Closed(c);
                return TransportPollResult::Closed(r);
            }
            TransportCloseState::Closed(c) => {
                return TransportPollResult::Closed(c);
            }
        }

        let r = self.poll_inner().await;
        self.retire_completed_send();
        if let TransportPollResult::Closed(status) = &r {
            self.closed = TransportCloseState::Closing(*status);
            // Drop both halves before any await. shutdown/close could flush a
            // buffered partial command; preserving the transport is unsafe.
            drop(self.read.take());
            drop(self.write.take());
            if let Some(active) = self.active_send.take() {
                self.retired_send = Some(active);
            }
            let r = self.state.close(*status).await;
            self.closed = TransportCloseState::Closed(r);
        }
        r
    }

    fn connected_url(&self) -> &str {
        self.connected_url.as_ref()
    }
}

/// Wait for a ReverseHello message from the given stream.
pub async fn wait_for_reverse_hello<R: AsyncRead + Unpin>(
    framed_read: &mut FrameReader<R>,
) -> Result<Decoded<ReverseHelloMessage>, Error> {
    match framed_read.next().await {
        Some(Ok(Message::ReverseHello(rev_hello))) => {
            tracing::trace!("Received ReverseHello message: {:?}", rev_hello);
            Ok(rev_hello)
        }
        Some(Ok(_)) => Err(Error::new(
            StatusCode::BadConnectionClosed,
            "Unexpected message while waiting for ReverseHello",
        )),
        Some(Err(err)) => Err(Error::new(
            StatusCode::BadConnectionClosed,
            format!("Error while waiting for ReverseHello: {}", err),
        )),
        None => Err(Error::new(
            StatusCode::BadConnectionClosed,
            "Connection closed while waiting for ReverseHello",
        )),
    }
}

#[cfg(test)]
mod deadline_tests {
    use super::*;
    use crate::transport::admission::{
        reply::{ReplyReceiver, ReplySender},
        RequestSend,
    };
    use crate::transport::OutgoingMessage;
    use opcua_core::comms::secure_channel::Role;
    use opcua_core::comms::tcp_codec::TcpCodec;
    use opcua_core::RequestMessage;
    use opcua_crypto::CertificateStore;
    use opcua_types::{
        DataValue, DateTime, NodeId, RequestHeader, Variant, WriteRequest, WriteValue,
    };
    use std::{path::Path, time::Duration};
    use tokio::io::{split, AsyncReadExt, DuplexStream, ReadHalf, WriteHalf};

    fn request(size: usize) -> RequestMessage {
        WriteRequest {
            request_header: RequestHeader::new(Default::default(), &DateTime::null(), 1),
            nodes_to_write: Some(vec![WriteValue {
                node_id: NodeId::new(1, "deadline-test"),
                attribute_id: 13,
                value: DataValue::value_only(Variant::String("x".repeat(size).into())),
                ..Default::default()
            }]),
        }
        .into()
    }

    fn fixture(
        capacity: usize,
    ) -> (
        StreamTransport<ReadHalf<DuplexStream>, WriteHalf<DuplexStream>>,
        DuplexStream,
        RequestSend,
    ) {
        let secure = Arc::new(RwLock::new(SecureChannel::new(
            Arc::new(RwLock::new(CertificateStore::new(
                Path::new("unused-test-pki"),
                {
                    let root = ng_gateway_runtime::admission::ByteBudget::control_bytes()
                        .expect("test root layout");
                    ng_gateway_runtime::admission::ByteBudget::try_new(
                        root.checked_add(opcua_types::ContextOwned::DEFAULT_ALLOCATION_BYTES)
                            .expect("test quota total"),
                    )
                    .expect("test budget admission")
                },
            ))),
            Role::Client,
            Arc::new(RwLock::new(opcua_types::ContextOwned::new_default(
                opcua_types::namespaces::NamespaceMap::try_default()
                    .expect("test namespace root admission"),
                Default::default(),
            ))),
        )));
        secure
            .write()
            .install_security_token(
                opcua_types::ChannelSecurityToken {
                    channel_id: 1,
                    token_id: 1,
                    created_at: DateTime::now(),
                    revised_lifetime: 600_000,
                },
                &opcua_types::ByteString::null(),
            )
            .expect("Admitted None token for stream deadline fixture");
        let channel = Arc::new(SecureChannelState::new(false, secure));
        let (sender, receiver) = RequestSend::new(
            RequestSend::DEFAULT_SERVICE_LIMIT,
            crate::services::subscriptions::PublishLimits::DEFAULT_MAX_PENDING_REQUESTS,
            channel.secure_channel().read().context_arc(),
        )
        .expect("valid native stream admission fixture");
        let frame_budget = channel
            .secure_channel()
            .read()
            .context()
            .allocation_budget()
            .clone();
        let (socket, peer) = tokio::io::duplex(capacity);
        let (read, write) = split(socket);
        (
            StreamTransport {
                state: TransportState::new(
                    channel,
                    receiver,
                    &TransportConfiguration {
                        send_buffer_size: 8192,
                        recv_buffer_size: 8192,
                        max_chunk_count: 64,
                        max_message_size: 65536,
                        max_pending_service_requests: RequestSend::DEFAULT_SERVICE_LIMIT,
                        max_pending_publish_requests: crate::services::subscriptions::PublishLimits::DEFAULT_MAX_PENDING_REQUESTS,
                    },
                ).expect("admitted native stream metadata"),
                read: Some(FrameReader::new(
                    read,
                    TcpCodec::new(
                        DecodingOptions::default(),
                        FrameSizeLimit::try_from(8192_usize)
                            .expect("valid native test receive buffer"), frame_budget.clone()),
                )),
                write: Some(write),
                active_send: None,
                retired_send: None,
                send_buffer: SendBuffer::new(8192, 65536, 64, true),
                should_close: false,
                closed: TransportCloseState::Open,
                connected_url: "opc.tcp://deadline-test".into(),
            },
            peer,
            sender,
        )
    }

    /// The real framed reader must reject the fixed header while the peer stays open.
    /// Use the production sender's admission while keeping deterministic callback ownership.
    fn enqueue(
        sender: &RequestSend,
        request: RequestMessage,
        with_reply: bool,
        deadline: Instant,
    ) -> Result<Option<ReplyReceiver>, StatusCode> {
        let admission = sender.admit(&request)?;
        let request =
            opcua_core::messages::body::MessageBody::new(&request, &sender.encoding_context.read())
                .map_err(|e| e.status())?;
        let (callback, response) = if with_reply {
            let (callback, response) = ReplySender::new(admission.clone())?;
            (Some(callback), Some(response))
        } else {
            (None, None)
        };
        sender.enqueue(OutgoingMessage {
            request,
            callback,
            deadline,
            admission,
        })?;
        Ok(response)
    }

    #[tokio::test]
    async fn frame_admission_rejects_oversized_header_without_peer_eof(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let (reader, mut peer) = tokio::io::duplex(16);
        let mut stream = FrameReader::new(
            reader,
            TcpCodec::new(
                DecodingOptions::default(),
                FrameSizeLimit::try_from(8192_usize).expect("valid native test receive buffer"),
                {
                    let root = ByteBudget::control_bytes().expect("test root layout");
                    ByteBudget::try_new(
                        root.checked_add(opcua_types::ContextOwned::DEFAULT_ALLOCATION_BYTES)
                            .expect("test quota total"),
                    )
                    .expect("test budget admission")
                },
            ),
        );
        let header = [b'M', b'S', b'G', b'F', 255, 255, 255, 255];
        peer.write_all(&header).await?;
        let result = tokio::time::timeout(Duration::from_millis(100), stream.next()).await?;
        assert!(
            matches!(result, Some(Err(ref error)) if error.status() == StatusCode::BadTcpMessageTooLarge)
        );
        drop(peer);
        Ok(())
    }

    #[tokio::test]
    async fn expired_alive_callback_and_closed_callback_are_skipped_before_sequence_assignment(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let (mut transport, _peer, sender) = fixture(8);
        let expired_rx = enqueue(
            &sender,
            request(1),
            true,
            Instant::now() - Duration::from_secs(1),
        )
        .map_err(|_| "queue closed")?
        .ok_or("missing native callback")?;
        let cancelled_rx = enqueue(
            &sender,
            request(2),
            true,
            Instant::now() + Duration::from_secs(1),
        )
        .map_err(|_| "queue closed")?
        .ok_or("missing native callback")?;
        drop(cancelled_rx);
        let _valid_rx = enqueue(
            &sender,
            request(3),
            true,
            Instant::now() + Duration::from_secs(1),
        )
        .map_err(|_| "queue closed")?
        .ok_or("missing native callback")?;
        let admitted = transport
            .state
            .wait_for_outgoing_message()
            .await?
            .ok_or("no surviving message")?;
        assert_eq!(
            admitted.request_id, 1,
            "abandoned requests consumed sequence/request ids"
        );
        assert!(matches!(
            expired_rx.await?.result,
            Err(ref error) if error.status() == StatusCode::BadTimeout
        ));
        Ok(())
    }

    #[tokio::test]
    async fn partial_write_expiry_and_receiver_cancellation_drop_both_io_halves(
    ) -> Result<(), Box<dyn std::error::Error>> {
        for cancel_receiver in [false, true] {
            let (mut transport, mut peer, sender) = fixture(8);
            let response = enqueue(
                &sender,
                request(32768),
                true,
                Instant::now() + Duration::from_millis(50),
            )
            .map_err(|_| "queue closed")?
            .ok_or("missing native callback")?;
            assert!(matches!(
                transport.poll().await,
                TransportPollResult::OutgoingMessage
            ));
            assert!(matches!(
                transport.poll().await,
                TransportPollResult::OutgoingMessageSent
            ));
            assert!(
                transport.send_buffer.can_read(),
                "fixture did not partially write a chunk"
            );
            let mut response = Some(response);
            if cancel_receiver {
                drop(response.take());
            }
            assert!(matches!(
                tokio::time::timeout(Duration::from_secs(1), transport.poll()).await?,
                TransportPollResult::Closed(StatusCode::BadConnectionClosed)
            ));
            assert!(transport.read.is_none() && transport.write.is_none());
            let mut bytes = Vec::new();
            tokio::time::timeout(Duration::from_secs(1), peer.read_to_end(&mut bytes)).await??;
            assert_eq!(bytes.len(), 8);
            assert_eq!(
                &bytes[..4],
                b"MSGC",
                "fixture was not a multi-chunk request"
            );
            assert!(matches!(
                transport.poll().await,
                TransportPollResult::Closed(StatusCode::BadConnectionClosed)
            ));
            if let Some(response) = response {
                assert!(matches!(
                    response.await?.result,
                    Err(ref error) if error.status() == StatusCode::BadTimeout
                ));
            }
        }
        Ok(())
    }

    #[tokio::test]
    async fn deadline_is_rechecked_between_chunks_without_caller_cancellation(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let (mut transport, mut peer, sender) = fixture(8192);
        let response = enqueue(
            &sender,
            request(32768),
            true,
            Instant::now() + Duration::from_millis(30),
        )
        .map_err(|_| "queue closed")?
        .ok_or("missing native callback")?;
        assert!(matches!(
            transport.poll().await,
            TransportPollResult::OutgoingMessage
        ));
        assert!(matches!(
            transport.poll().await,
            TransportPollResult::OutgoingMessageSent
        ));
        assert!(
            transport.send_buffer.should_encode_chunks(),
            "fixture did not leave subsequent chunks pending"
        );
        tokio::time::sleep(Duration::from_millis(40)).await;
        assert!(matches!(
            transport.poll().await,
            TransportPollResult::Closed(StatusCode::BadConnectionClosed)
        ));
        let mut bytes = Vec::new();
        tokio::time::timeout(Duration::from_secs(1), peer.read_to_end(&mut bytes)).await??;
        assert_eq!(bytes.len(), 8192);
        assert_eq!(&bytes[..4], b"MSGC");
        assert!(matches!(
            response.await?.result,
            Err(ref error) if error.status() == StatusCode::BadTimeout
        ));
        Ok(())
    }
    #[tokio::test]
    async fn request_uses_the_absolute_deadline_while_transport_is_not_polled(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let (sender, mut receiver) = RequestSend::new(
            std::num::NonZeroUsize::MIN,
            std::num::NonZeroUsize::MIN,
            Arc::new(RwLock::new(opcua_types::ContextOwned::new_default(
                opcua_types::namespaces::NamespaceMap::try_default()?,
                Default::default(),
            ))),
        )?;
        let deadline = Instant::now() + Duration::from_millis(40);
        let request =
            crate::transport::state::Request::new(request(1), sender, Duration::from_secs(30))?
                .with_deadline(deadline);
        let pending = tokio::spawn(request.send());
        let queued = receiver.recv().await.ok_or("request did not enter queue")?;
        assert_eq!(queued.deadline, deadline);
        let callback = queued.callback.ok_or("missing callback")?;
        assert!(!callback.is_closed());
        assert!(matches!(
            tokio::time::timeout(Duration::from_secs(1), pending).await??,
            Err(ref error) if error.status() == StatusCode::BadTimeout
        ));
        assert!(
            callback.is_closed(),
            "timed-out request retained its response receiver"
        );
        Ok(())
    }
}

fn validate_acknowledge(hello: &HelloMessage, ack: &AcknowledgeMessage) -> Result<(), Error> {
    if ack.protocol_version > hello.protocol_version {
        return Err(Error::new(
            StatusCode::BadProtocolVersionUnsupported,
            format!(
                "Server returned protocol_version {}, higher than client's {}",
                ack.protocol_version, hello.protocol_version
            ),
        ));
    }
    let min = MIN_CHUNK_SIZE as u32;
    if ack.send_buffer_size < min || ack.receive_buffer_size < min {
        return Err(Error::new(
            StatusCode::BadTcpInternalError,
            format!(
                "ACK buffer sizes (send={}, recv={}) below minimum chunk size {}",
                ack.send_buffer_size, ack.receive_buffer_size, MIN_CHUNK_SIZE
            ),
        ));
    }
    if ack.send_buffer_size > hello.receive_buffer_size {
        tracing::warn!(
            "ACK send_buffer_size {} exceeds client receive_buffer_size {}; will use client value",
            ack.send_buffer_size,
            hello.receive_buffer_size
        );
    }
    if ack.receive_buffer_size > hello.send_buffer_size {
        tracing::warn!(
            "ACK receive_buffer_size {} exceeds client send_buffer_size {}; will use client value",
            ack.receive_buffer_size,
            hello.send_buffer_size
        );
    }
    if hello.max_chunk_count != 0
        && ack.max_chunk_count != 0
        && ack.max_chunk_count > hello.max_chunk_count
    {
        tracing::warn!(
            "ACK max_chunk_count {} exceeds client value {}; will use client value",
            ack.max_chunk_count,
            hello.max_chunk_count
        );
    }
    if hello.max_message_size != 0
        && ack.max_message_size != 0
        && ack.max_message_size > hello.max_message_size
    {
        tracing::warn!(
            "ACK max_message_size {} exceeds client value {}; will use client value",
            ack.max_message_size,
            hello.max_message_size
        );
    }
    Ok(())
}

#[cfg(test)]
mod ack_contracts {
    use super::{validate_acknowledge, AcknowledgeMessage, HelloMessage};
    use opcua_types::StatusCode;

    #[test]
    fn native_ack_projection_rejects_version_and_buffer_limits_in_original_order() {
        let hello = HelloMessage::new("opc.tcp://localhost:4840/", 16384, 16384, 65536, 8);
        for (version, receive, send, expected) in [
            (1, 8192, 8192, StatusCode::BadProtocolVersionUnsupported),
            (1, 0, 0, StatusCode::BadProtocolVersionUnsupported),
            (0, 8191, 8192, StatusCode::BadTcpInternalError),
            (0, 8192, 8191, StatusCode::BadTcpInternalError),
            (0, 0, 0, StatusCode::BadTcpInternalError),
        ] {
            let ack = AcknowledgeMessage::new(version, receive, send, 0, 0);
            assert!(
                matches!(validate_acknowledge(&hello, &ack),
                Err(error) if error.status() == expected),
                "version={version} receive={receive} send={send}"
            );
        }
    }

    #[test]
    fn native_ack_projection_accepts_minimum_and_advisory_larger_peer_limits(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let hello = HelloMessage::new("opc.tcp://localhost:4840/", 16384, 16384, 65536, 8);
        for ack in [
            AcknowledgeMessage::new(0, 8192, 8192, 0, 0),
            AcknowledgeMessage::new(0, 32768, 32768, 131072, 16),
        ] {
            validate_acknowledge(&hello, &ack)?;
        }
        Ok(())
    }
}
