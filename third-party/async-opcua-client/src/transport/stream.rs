use std::{future::Future, sync::Arc, time::Instant};

use futures::StreamExt;
use opcua_core::{
    comms::{
        buffer::SendBuffer,
        secure_channel::SecureChannel,
        tcp_codec::{FrameSizeLimit, Message, TcpCodec},
        tcp_types::{AcknowledgeMessage, HelloMessage, ReverseHelloMessage},
    },
    sync::RwLock,
    trace_read_lock, RequestMessage,
};
use opcua_crypto::SecurityPolicy;
use opcua_types::{DecodingOptions, Error, StatusCode};
use tokio::io::{AsyncRead, AsyncWrite, AsyncWriteExt};
use tokio_util::codec::FramedRead;
use tracing::error;

use crate::transport::{
    admission::{AdmittedRequest, RequestAdmission},
    core::{TransportCloseState, TransportState},
    state::SecureChannelState,
    tcp::TransportConfiguration,
    Connector, OutgoingMessage, Transport, TransportPollResult,
};

/// Result of a stream connection attempt, containing the read and write streams, and the
/// actual endpoint URL used.
pub struct StreamConnection<R, W> {
    reader: FramedRead<R, TcpCodec>,
    writer: W,
    endpoint_url: String,
}

impl<R, W> StreamConnection<R, W> {
    /// Create a new `StreamConnection`.
    pub fn new(reader: FramedRead<R, TcpCodec>, writer: W, endpoint_url: String) -> Self {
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
    default_endpoint_url: String,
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
    C: Fn(String, DecodingOptions, FrameSizeLimit) -> F + Send + Sync,
    F: Future<Output = Result<StreamConnection<R, W>, Error>> + Send + Sync,
{
    /// Create a new `StreamConnector` with the given connector function and default endpoint URL.
    pub fn new(connector: C, default_endpoint_url: String) -> Self {
        Self {
            connector,
            default_endpoint_url,
            _f: std::marker::PhantomData,
            _r: std::marker::PhantomData,
            _w: std::marker::PhantomData,
        }
    }

    async fn hello_exchange(
        reader: &mut FramedRead<R, TcpCodec>,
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

        writer
            .write_all(&opcua_types::SimpleBinaryEncodable::encode_to_vec(&hello))
            .await
            .map_err(|err| {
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
                if ack.send_buffer_size > hello.receive_buffer_size {
                    tracing::warn!("Acknowledged send buffer size is greater than receive buffer size in hello message!")
                }
                if ack.receive_buffer_size > hello.send_buffer_size {
                    tracing::warn!("Acknowledged receive buffer size is greater than send buffer size in hello message!")
                }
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
        let (decoding_options, policy) = {
            let secure_channel = trace_read_lock!(secure_channel);
            (
                secure_channel.decoding_options(),
                secure_channel.security_policy(),
            )
        };
        let mut connection = (self.connector)(
            self.default_endpoint_url.clone(),
            decoding_options,
            FrameSizeLimit::try_from(config.recv_buffer_size)
                .map_err(|status| Error::new(status, "Invalid local receive-frame size"))?,
        )
        .await?;

        let ack = Self::hello_exchange(
            &mut connection.reader,
            &mut connection.writer,
            &connection.endpoint_url,
            config,
        )
        .await?;
        connection.reader.decoder_mut().restrict_frame_size(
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
    C: Fn(String, DecodingOptions, FrameSizeLimit) -> F + Send + Sync,
    F: Future<Output = Result<StreamConnection<R, W>, Error>> + Send + Sync,
{
    type Transport = StreamTransport<R, W>;

    async fn connect(
        &self,
        channel: Arc<SecureChannelState>,
        outgoing_recv: tokio::sync::mpsc::Receiver<OutgoingMessage>,
        config: TransportConfiguration,
    ) -> Result<StreamTransport<R, W>, StatusCode> {
        let (connection, ack, policy) = self
            .connect_inner(channel.secure_channel(), &config)
            .await
            .map_err(|e| e.status())?;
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
            state: TransportState::new(channel, outgoing_recv, &config),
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

    fn default_endpoint(&self) -> opcua_types::EndpointDescription {
        opcua_types::EndpointDescription::from(self.default_endpoint_url.as_str())
    }
}

/// The encoded request keeps its native admission until transmission or owner drop.
struct ActiveSend {
    request_id: u32,
    deadline: Instant,
    _admission: Arc<RequestAdmission>,
}

/// Stream-based transport implementation.
/// This serves as the transport layer for OPC-UA over TCP, relying on
/// sending and receiving framed messages over a raw binary stream.
pub struct StreamTransport<R, W> {
    state: TransportState,
    read: Option<FramedRead<R, TcpCodec>>,
    write: Option<W>,
    send_buffer: SendBuffer,
    // Declare send guards after the buffer: field drop order releases payloads first.
    active_send: Option<ActiveSend>,
    retired_send: Option<ActiveSend>,
    should_close: bool,
    closed: TransportCloseState,
    connected_url: String,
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
        incoming: Option<Result<Message, std::io::Error>>,
    ) -> TransportPollResult {
        let Some(incoming) = incoming else {
            return TransportPollResult::Closed(StatusCode::BadCommunicationError);
        };
        match incoming {
            Ok(message) => {
                if let Err(e) = self.state.handle_incoming_message(message) {
                    TransportPollResult::Closed(e)
                } else {
                    TransportPollResult::IncomingMessage
                }
            }
            Err(err) => {
                error!("Error reading from stream {}", err);
                TransportPollResult::Closed(StatusCode::BadConnectionClosed)
            }
        }
    }

    async fn poll_inner(&mut self) -> TransportPollResult {
        if let Some(active) = &self.active_send {
            let (request_id, deadline) = (active.request_id, active.deadline);
            if let Some(status) = self.state.send_abandoned(request_id, deadline) {
                self.state.message_send_failed(request_id, status);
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
            tokio::select! {
                biased;
                status = self.state.wait_for_send_abandonment(request_id, deadline) => {
                    self.state.message_send_failed(request_id, status);
                    TransportPollResult::Closed(StatusCode::BadConnectionClosed)
                }
                result = self.send_buffer.read_into_async(write) => {
                    if let Err(error) = result {
                        error!("write bytes task failed: {}", error);
                        return TransportPollResult::Closed(StatusCode::BadCommunicationError);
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
                    let close_connection = matches!(outgoing, RequestMessage::CloseSecureChannel(_));
                    self.active_send = Some(ActiveSend { request_id, deadline, _admission: admission });
                    let secure_channel = trace_read_lock!(self.state.channel_state.secure_channel());
                    if let Err(error) = self.send_buffer.write(request_id, outgoing, &secure_channel) {
                        drop(secure_channel);
                        self.state.message_send_failed(request_id, error.status());
                        // The association cannot retain a partly encoded command
                        // after releasing its native request admission.
                        TransportPollResult::Closed(error.status())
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
        &self.connected_url
    }
}

/// Wait for a ReverseHello message from the given stream.
pub async fn wait_for_reverse_hello<R: AsyncRead + Unpin>(
    framed_read: &mut FramedRead<R, TcpCodec>,
) -> Result<ReverseHelloMessage, Error> {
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
    use crate::transport::admission::{ReplySender, RequestResponse, RequestSend};
    use arc_swap::ArcSwap;
    use opcua_core::comms::secure_channel::Role;
    use opcua_crypto::CertificateStore;
    use opcua_types::{
        DataValue, DateTime, NodeId, RequestHeader, Variant, WriteRequest, WriteValue,
    };
    use std::{path::Path, time::Duration};
    use tokio::{
        io::{split, AsyncReadExt, DuplexStream, ReadHalf, WriteHalf},
        sync::oneshot,
    };

    fn request(size: usize) -> RequestMessage {
        WriteRequest {
            request_header: RequestHeader::new(&NodeId::null(), &DateTime::null(), 1),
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
            Arc::new(RwLock::new(CertificateStore::new(Path::new(
                "unused-test-pki",
            )))),
            Role::Client,
            Default::default(),
        )));
        let channel = Arc::new(SecureChannelState::new(
            false,
            secure,
            Arc::new(ArcSwap::from_pointee(NodeId::null())),
        ));
        let (sender, receiver) = RequestSend::new(
            RequestSend::DEFAULT_SERVICE_LIMIT,
            crate::services::subscriptions::PublishLimits::DEFAULT_MAX_PENDING_REQUESTS,
        )
        .expect("valid native stream admission fixture");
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
                ),
                read: Some(FramedRead::new(
                    read,
                    TcpCodec::new(
                        DecodingOptions::default(),
                        FrameSizeLimit::try_from(8192_usize)
                            .expect("valid native test receive buffer"),
                    ),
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
        callback: Option<oneshot::Sender<RequestResponse>>,
        deadline: Instant,
    ) -> Result<(), StatusCode> {
        let admission = sender.admit(&request)?;
        let callback = callback.map(|callback| ReplySender::new(callback, Arc::clone(&admission)));
        sender.enqueue(OutgoingMessage {
            request,
            callback,
            deadline,
            admission,
        })
    }

    #[tokio::test]
    async fn frame_admission_rejects_oversized_header_without_peer_eof(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let (reader, mut peer) = tokio::io::duplex(16);
        let mut stream = FramedRead::new(
            reader,
            TcpCodec::new(
                DecodingOptions::default(),
                FrameSizeLimit::try_from(8192_usize).expect("valid native test receive buffer"),
            ),
        );
        let header = [b'M', b'S', b'G', b'F', 255, 255, 255, 255];
        peer.write_all(&header).await?;
        let result = tokio::time::timeout(Duration::from_millis(100), stream.next()).await?;
        assert!(
            matches!(result, Some(Err(ref error)) if error.kind() == std::io::ErrorKind::InvalidData)
        );
        drop(peer);
        Ok(())
    }

    #[tokio::test]
    async fn expired_alive_callback_and_closed_callback_are_skipped_before_sequence_assignment(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let (mut transport, _peer, sender) = fixture(8);
        let (expired, expired_rx) = oneshot::channel();
        enqueue(
            &sender,
            request(1),
            Some(expired),
            Instant::now() - Duration::from_secs(1),
        )
        .map_err(|_| "queue closed")?;
        let (cancelled, cancelled_rx) = oneshot::channel();
        drop(cancelled_rx);
        enqueue(
            &sender,
            request(2),
            Some(cancelled),
            Instant::now() + Duration::from_secs(1),
        )
        .map_err(|_| "queue closed")?;
        let (valid, _valid_rx) = oneshot::channel();
        enqueue(
            &sender,
            request(3),
            Some(valid),
            Instant::now() + Duration::from_secs(1),
        )
        .map_err(|_| "queue closed")?;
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
            Err(StatusCode::BadTimeout)
        ));
        Ok(())
    }

    #[tokio::test]
    async fn partial_write_expiry_and_receiver_cancellation_drop_both_io_halves(
    ) -> Result<(), Box<dyn std::error::Error>> {
        for cancel_receiver in [false, true] {
            let (mut transport, mut peer, sender) = fixture(8);
            let (callback, response) = oneshot::channel();
            enqueue(
                &sender,
                request(32768),
                Some(callback),
                Instant::now() + Duration::from_millis(50),
            )
            .map_err(|_| "queue closed")?;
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
                    Err(StatusCode::BadTimeout)
                ));
            }
        }
        Ok(())
    }

    #[tokio::test]
    async fn deadline_is_rechecked_between_chunks_without_caller_cancellation(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let (mut transport, mut peer, sender) = fixture(8192);
        let (callback, response) = oneshot::channel();
        enqueue(
            &sender,
            request(32768),
            Some(callback),
            Instant::now() + Duration::from_millis(30),
        )
        .map_err(|_| "queue closed")?;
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
            Err(StatusCode::BadTimeout)
        ));
        Ok(())
    }
    #[tokio::test]
    async fn request_uses_the_absolute_deadline_while_transport_is_not_polled(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let (sender, mut receiver) =
            RequestSend::new(std::num::NonZeroUsize::MIN, std::num::NonZeroUsize::MIN)?;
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
            Err(StatusCode::BadTimeout)
        ));
        assert!(
            callback.is_closed(),
            "timed-out request retained its response receiver"
        );
        Ok(())
    }
}
