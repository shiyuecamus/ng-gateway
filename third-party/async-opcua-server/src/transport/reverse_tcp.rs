use opcua_core::{comms::frame_buffer::FrameBuffer, sync::RwLock};
use opcua_types::ContextOwned;
use std::{net::SocketAddr, sync::Arc, time::Instant};

use opcua_core::comms::frame_reader::FrameReader;
use opcua_core::comms::{
    tcp_codec::{FrameSizeLimit, TcpCodec},
    tcp_types::ReverseHelloMessage,
};
use opcua_types::{Error, StatusCode};
use tokio::{
    io::{AsyncWriteExt, ReadHalf, WriteHalf},
    net::TcpStream,
};
use tracing::debug;
use tracing_futures::Instrument;

use crate::transport::{
    tcp::{TcpConnector, TransportConfig},
    Connector,
};

pub(crate) struct ReverseTcpConnector {
    deadline: Instant,
    config: TransportConfig,
    encoding_context: Arc<RwLock<ContextOwned>>,
    target: SocketAddr,
    server_uri: String,
    endpoint_url: String,
}

impl ReverseTcpConnector {
    pub(crate) fn new(
        config: TransportConfig,
        encoding_context: Arc<RwLock<ContextOwned>>,
        target: SocketAddr,
        server_uri: String,
        endpoint_url: String,
    ) -> Self {
        Self {
            deadline: Instant::now() + config.hello_timeout,
            config,
            encoding_context,
            target,
            server_uri,
            endpoint_url,
        }
    }

    async fn reverse_hello(
        &mut self,
    ) -> Result<(FrameReader<ReadHalf<TcpStream>>, WriteHalf<TcpStream>), Error> {
        let frame_limit = FrameSizeLimit::try_from(self.config.receive_buffer_size)
            .map_err(|status| Error::new(status, "Invalid local receive-frame size"))?;
        let stream = TcpStream::connect(self.target).await.map_err(|e| {
            Error::new(
                StatusCode::BadCommunicationError,
                format!("Failed to connect to {}: {}", self.target, e),
            )
        })?;

        let (read_half, mut write_half) = tokio::io::split(stream);
        let read = FrameReader::new(
            read_half,
            TcpCodec::new(
                self.encoding_context.read().options().clone(),
                frame_limit,
                self.encoding_context.read().allocation_budget().clone(),
            ),
        );

        let reverse_hello =
            ReverseHelloMessage::new(self.server_uri.as_ref(), self.endpoint_url.as_ref());
        let buf = FrameBuffer::encode(&reverse_hello, read.allocation_budget())?;

        write_half.write_all(buf.as_ref()).await.map_err(|e| {
            Error::new(
                opcua_types::StatusCode::BadCommunicationError,
                format!("Failed to send reverse hello: {}", e),
            )
        })?;
        Ok((read, write_half))
    }
}

impl Connector for ReverseTcpConnector {
    async fn connect(
        mut self,
        info: std::sync::Arc<crate::ServerInfo>,
        token: tokio_util::sync::CancellationToken,
    ) -> Result<super::tcp::TcpTransport, opcua_types::StatusCode> {
        tokio::select! {
            _ = tokio::time::sleep_until(self.deadline.into()) => {
                debug!("Timeout sending REVERSE HELLO to {}", self.target);
                Err(StatusCode::BadTimeout)
            }
            r = self.reverse_hello().instrument(tracing::info_span!("OPC-UA TCP Reverse Hello")) => {
                match r {
                    Ok((read, write)) => {
                        let inner = TcpConnector::new_split(
                            read,
                            write,
                            self.config,
                            Arc::clone(&self.encoding_context),
                        );
                        inner.connect(info, token).await
                    }
                    Err(e) => {
                        debug!("Error sending REVERSE HELLO to {}: {}", self.target, e);
                        Err(e.status())
                    }
                }
            }
        }
    }
}
