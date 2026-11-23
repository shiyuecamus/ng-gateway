use opcua_core::{comms::frame_buffer::FrameBuffer, sync::RwLock};
use opcua_types::ContextOwned;
use std::{
    sync::Arc,
    time::{Duration, Instant},
};

use opcua_core::{
    comms::{
        buffer::SendBuffer,
        secure_channel::SecureChannel,
        tcp_codec::{FrameSizeLimit, Message, TcpCodec},
        tcp_types::{AcknowledgeMessage, ErrorMessage},
    },
    messages::body::MessageBody,
};
use tracing::error;
use tracing_futures::Instrument;

use crate::info::ServerInfo;
use opcua_types::{ResponseHeader, ServiceFault, StatusCode};

use futures::StreamExt;
use opcua_core::comms::frame_reader::FrameReader;
use tokio::{
    io::{AsyncWriteExt, ReadHalf, WriteHalf},
    net::TcpStream,
};
use tokio_util::sync::CancellationToken;

use super::{
    connect::Connector,
    receive::{Request, RequestReceiver},
};

/// Transport implementation for opc.tcp.
pub(crate) struct TcpTransport {
    /// Same original context used before HELLO and throughout the secure association.
    pub(crate) encoding_context: Arc<RwLock<ContextOwned>>,
    read: FrameReader<ReadHalf<TcpStream>>,
    write: WriteHalf<TcpStream>,
    send_buffer: SendBuffer,
    state: TransportState,
    receiver: RequestReceiver,
    /// Client protocol version set during HELLO
    pub(crate) client_protocol_version: u32,
}

#[cfg(test)]
#[path = "tcp_receive_tests.rs"]
mod receive_tests;

enum TransportState {
    Running,
    Closing,
}

#[derive(Debug, Clone)]
pub(crate) struct TransportConfig {
    pub send_buffer_size: usize,
    pub receive_buffer_size: usize,
    pub max_message_size: usize,
    pub max_chunk_count: usize,
    pub hello_timeout: Duration,
}

#[derive(Debug)]
/// Result of polling a TCP transport.
pub(crate) enum TransportPollResult {
    OutgoingMessageSent,
    IncomingChunk,
    IncomingMessage(opcua_types::admission::Decoded<Request>),
    Error(StatusCode),
    RecoverableError(StatusCode, u32, u32),
    Closed,
}

pub(crate) struct TcpConnector {
    encoding_context: Arc<RwLock<ContextOwned>>,
    read: FrameReader<ReadHalf<TcpStream>>,
    write: WriteHalf<TcpStream>,
    deadline: Instant,
    config: TransportConfig,
}

impl TcpConnector {
    pub(crate) fn new(
        stream: TcpStream,
        config: TransportConfig,
        encoding_context: Arc<RwLock<ContextOwned>>,
    ) -> Result<Self, StatusCode> {
        let decoding_options = encoding_context.read().options().clone();
        let budget = encoding_context.read().allocation_budget().clone();
        let frame_limit = FrameSizeLimit::try_from(config.receive_buffer_size)?;
        let (read, write) = tokio::io::split(stream);
        let read = FrameReader::new(
            read,
            TcpCodec::new(decoding_options.clone(), frame_limit, budget),
        );
        Ok(TcpConnector {
            encoding_context,
            read,
            write,
            deadline: Instant::now() + config.hello_timeout,
            config,
        })
    }

    pub(super) fn new_split(
        read: FrameReader<ReadHalf<TcpStream>>,
        write: WriteHalf<TcpStream>,
        config: TransportConfig,
        encoding_context: Arc<RwLock<ContextOwned>>,
    ) -> Self {
        TcpConnector {
            encoding_context,
            read,
            write,
            deadline: Instant::now() + config.hello_timeout,
            config,
        }
    }

    async fn connect_inner(
        &mut self,
        info: Arc<ServerInfo>,
    ) -> Result<(SendBuffer, u32), ErrorMessage> {
        let hello = match self.read.next().await {
            Some(Ok(Message::Hello(hello))) => Ok(hello),
            Some(Ok(bad_msg)) => Err(ErrorMessage::new(
                StatusCode::BadCommunicationError,
                &format!("Expected a hello message, got {bad_msg:?} instead"),
            )),
            Some(Err(communication_err)) => Err(ErrorMessage::new(
                StatusCode::BadCommunicationError,
                &format!(
                    "Communication error while waiting for Hello message: {communication_err}"
                ),
            )),
            None => Err(ErrorMessage::new(
                StatusCode::BadCommunicationError,
                "Stream closed",
            )),
        }?;

        let mut buffer = SendBuffer::new(
            self.config.send_buffer_size,
            self.config.max_message_size,
            self.config.max_chunk_count,
            true,
        );

        let endpoint_scope = opcua_types::admission::DecodeScope::new(
            self.encoding_context.read().allocation_budget(),
        );
        let endpoints = info
            .endpoints(&hello.endpoint_url, &None, &endpoint_scope)
            .map_err(|error| {
                ErrorMessage::new(error.status(), "Endpoint certificate admission failed")
            })?;

        if !endpoints.is_some_and(|e| hello.is_endpoint_url_valid(&e)) {
            return Err(ErrorMessage::new(
                StatusCode::BadTcpEndpointUrlInvalid,
                "HELLO endpoint url is invalid",
            ));
        }
        if !hello.is_valid_buffer_sizes() {
            return Err(ErrorMessage::new(
                StatusCode::BadCommunicationError,
                "HELLO buffer sizes are invalid",
            ));
        }

        // Version 0 is supported and no unsigned client offer can be lower.
        // Preserve the original offer separately for the SecureChannel consistency check.
        let acknowledge = AcknowledgeMessage::new(
            0,
            (self.config.receive_buffer_size as u32).min(hello.send_buffer_size),
            (buffer.send_buffer_size as u32).min(hello.receive_buffer_size),
            u32::try_from(self.config.max_message_size).map_err(|_| {
                ErrorMessage::new(StatusCode::BadOutOfRange, "Invalid incoming message size")
            })?,
            u32::try_from(self.config.max_chunk_count).map_err(|_| {
                ErrorMessage::new(StatusCode::BadOutOfRange, "Invalid incoming chunk count")
            })?,
        );
        self.read.codec_mut().restrict_frame_size(
            FrameSizeLimit::try_from(acknowledge.receive_buffer_size).map_err(|status| {
                ErrorMessage::new(status, "Invalid negotiated receive-frame size")
            })?,
        );
        buffer.revise(
            acknowledge.send_buffer_size as usize,
            hello.max_message_size as usize,
            hello.max_chunk_count as usize,
        );

        let buf = FrameBuffer::encode(&acknowledge, self.read.allocation_budget())
            .map_err(|e| ErrorMessage::new(e.status(), "Failed to encode ack"))?;

        self.write.write_all(buf.as_ref()).await.map_err(|e| {
            ErrorMessage::new(
                StatusCode::BadCommunicationError,
                &format!("Failed to send ack: {e}"),
            )
        })?;

        Ok((buffer, hello.protocol_version))
    }
}

impl Connector for TcpConnector {
    async fn connect(
        mut self,
        info: Arc<ServerInfo>,
        token: CancellationToken,
    ) -> Result<TcpTransport, StatusCode> {
        let err = tokio::select! {
            _ = tokio::time::sleep_until(self.deadline.into()) => {
                ErrorMessage::new(StatusCode::BadTimeout, "Timeout waiting for HELLO")
            }
            _ = token.cancelled() => {
                ErrorMessage::new(StatusCode::BadServerHalted, "Server closed")
            }
            r = self.connect_inner(info).instrument(tracing::info_span!("OPC-UA TCP handshake")) => {
                match r {
                    Ok((buffer, client_protocol_version)) => return Ok(TcpTransport::new(
                        self.read,
                        self.write,
                        buffer,
                        RequestReceiver::new(self.config.max_message_size, self.config.max_chunk_count),
                        Arc::clone(&self.encoding_context),
                        client_protocol_version,
                    )),
                    Err(e) => e,
                }
            }
        };

        match FrameBuffer::encode(&err, self.read.allocation_budget()) {
            Ok(buf) => {
                if let Err(error) = self.write.write_all(buf.as_ref()).await {
                    error!(%error, "Failed to send final UACP error");
                }
            }
            Err(error) => error!(%error, "Final UACP error exceeded remaining frame admission"),
        }

        Err(err.error)
    }
}

impl TcpTransport {
    fn new(
        read: FrameReader<ReadHalf<TcpStream>>,
        write: WriteHalf<TcpStream>,
        send_buffer: SendBuffer,
        receiver: RequestReceiver,
        encoding_context: Arc<RwLock<ContextOwned>>,
        client_protocol_version: u32,
    ) -> Self {
        Self {
            encoding_context,
            read,
            write,
            state: TransportState::Running,
            receiver,
            client_protocol_version,
            send_buffer,
        }
    }

    /// Set the transport state to closing, once the final message is sent
    /// the connection will be closed.
    pub(crate) fn set_closing(&mut self) {
        self.state = TransportState::Closing;
    }

    pub(crate) fn is_closing(&self) -> bool {
        matches!(self.state, TransportState::Closing)
    }

    pub(crate) fn enqueue_error(
        &mut self,
        message: ErrorMessage,
        channel: &SecureChannel,
    ) -> Result<(), StatusCode> {
        self.send_buffer.write_error(message, channel)
    }

    pub(crate) fn enqueue_message_for_send(
        &mut self,
        channel: &mut SecureChannel,
        message: MessageBody,
        request_id: u32,
    ) -> Result<(), StatusCode> {
        match self.send_buffer.write(request_id, message, channel) {
            Ok(_) => Ok(()),
            Err(e) => {
                tracing::warn!("Failed to encode outgoing message: {e:?}");
                if let Some((request_id, request_handle)) = e.full_context() {
                    self.send_buffer.write(
                        request_id,
                        ServiceFault {
                            response_header: ResponseHeader::new_service_result(
                                request_handle,
                                e.into(),
                            ),
                        },
                        channel,
                    )?;
                    Ok(())
                } else {
                    Err(e.into())
                }
            }
        }
    }

    pub(crate) async fn poll(&mut self, channel: &mut SecureChannel) -> TransportPollResult {
        // Either we've got something in the send buffer, which we can send,
        // or we're waiting for more outgoing messages.
        // We won't wait for outgoing messages while sending, since that
        // could cause the send buffer to fill up.

        // If there's nothing in the send buffer, but there are chunks available,
        // write them to the send buffer before proceeding.
        if self.send_buffer.should_encode_chunks() {
            if let Err(e) = self.send_buffer.encode_next_chunk(channel) {
                return TransportPollResult::Error(e);
            }
        }

        // If there is something in the send buffer, write to the stream.
        // If not, wait for outgoing messages.
        // Either way, listen to incoming messages while we do this.
        if self.send_buffer.can_read() {
            tokio::select! {
                r = self.send_buffer.read_into_async(&mut self.write, &*channel) => {
                    if let Err(e) = r {
                        error!("write bytes task failed: {}", e);
                        return TransportPollResult::Error(e.status());
                    }
                    TransportPollResult::OutgoingMessageSent
                }
                incoming = self.read.next() => {
                    self.handle_incoming_message(incoming, channel)
                }
            }
        } else {
            if self.is_closing() {
                return TransportPollResult::Closed;
            }
            let incoming = self.read.next().await;
            self.handle_incoming_message(incoming, channel)
        }
    }

    fn handle_incoming_message(
        &mut self,
        incoming: Option<Result<Message, opcua_types::Error>>,
        channel: &mut SecureChannel,
    ) -> TransportPollResult {
        let Some(incoming) = incoming else {
            return TransportPollResult::Closed;
        };
        match incoming {
            Ok(message) => match self.receiver.receive(message, channel) {
                Ok(None) => TransportPollResult::IncomingChunk,
                Ok(Some(message)) => TransportPollResult::IncomingMessage(message),
                Err(e) => {
                    if let Some((id, handle)) = e.full_context() {
                        TransportPollResult::RecoverableError(e.status(), id, handle)
                    } else {
                        TransportPollResult::Error(e.status())
                    }
                }
            },
            Err(err) => {
                error!("Error reading from stream {:?}", err);
                TransportPollResult::Error(err.status())
            }
        }
    }
}
