use ng_gateway_runtime::admission::ByteBudget;
use opcua_core::comms::url::EndpointUrl;
use opcua_types::admission::{shared::SharedDecoded, DecodeScope, Decoded};
use std::{net::SocketAddr, sync::Arc};

use crate::transport::{
    state::SecureChannelState,
    stream::{wait_for_reverse_hello, StreamConnection},
    StreamConnector, StreamTransport,
};

use super::connect::Connector;
use opcua_core::comms::frame_reader::FrameReader;
use opcua_core::comms::{
    tcp_codec::{FrameSizeLimit, TcpCodec},
    url::{hostname_port_from_url, is_opc_ua_binary_url},
};
use opcua_types::{DecodingOptions, EndpointDescription, Error, StatusCode};
use tokio::{
    io::{ReadHalf, WriteHalf},
    net::{TcpListener, TcpStream},
};
use tracing::{debug, error, warn};

/// Type alias for a stream transport over TCP streams.
pub type TcpTransport = StreamTransport<ReadHalf<TcpStream>, WriteHalf<TcpStream>>;

#[derive(Debug, Clone)]
/// Internal configuration options for transports.
pub struct TransportConfiguration {
    /// Size of the send buffer in bytes. This is effectively just the
    /// maximum chunk size.
    pub send_buffer_size: usize,
    /// Size of the receive buffer in bytes.
    pub recv_buffer_size: usize,
    /// Maximum message size supported by the transport.
    pub max_message_size: usize,
    /// Maximum number of chunks in a message.
    pub max_chunk_count: usize,
    /// Ordinary service ownership retained across queue, transport and reply handover.
    pub max_pending_service_requests: std::num::NonZeroUsize,
    /// Publish ownership cannot consume the service or maintenance reserve.
    pub max_pending_publish_requests: std::num::NonZeroUsize,
}
/// Connector for `opc.tcp` transport.
pub struct TcpConnector {
    endpoint_url: EndpointUrl,
}

impl TcpConnector {
    /// Create a new `TcpConnector` with the given endpoint URL.
    pub fn new(endpoint_url: &str, scope: DecodeScope) -> Result<Self, Error> {
        if is_opc_ua_binary_url(endpoint_url) {
            Ok(Self {
                endpoint_url: EndpointUrl::new(endpoint_url, scope)?,
            })
        } else {
            Err(Error::new(
                StatusCode::BadInvalidArgument,
                format!("Invalid OPC-UA URL: {}", endpoint_url),
            ))
        }
    }

    async fn connect_tcp(
        endpoint_url: EndpointUrl,
        decoding_options: DecodingOptions<'static>,
        frame_limit: FrameSizeLimit,
        budget: ByteBudget,
    ) -> Result<StreamConnection<ReadHalf<TcpStream>, WriteHalf<TcpStream>>, Error> {
        let (host, port) = hostname_port_from_url(
            endpoint_url.as_ref(),
            opcua_core::constants::DEFAULT_OPC_UA_SERVER_PORT,
        )
        .map_err(|e| Error::new(e, "Failed to resolve URL to hostname and port"))?;

        let addr = {
            let addr = format!("{host}:{port}");
            match tokio::net::lookup_host(addr).await {
                Ok(mut addrs) => {
                    if let Some(addr) = addrs.next() {
                        addr
                    } else {
                        error!(
                            "Invalid address {}, does not resolve to any socket",
                            endpoint_url
                        );
                        return Err(Error::new(
                            StatusCode::BadTcpEndpointUrlInvalid,
                            format!(
                                "Invalid address {}, does not resolve to any socket",
                                endpoint_url
                            ),
                        ));
                    }
                }
                Err(e) => {
                    error!("Invalid address {}, cannot be parsed {:?}", endpoint_url, e);
                    return Err(Error::new(
                        StatusCode::BadTcpEndpointUrlInvalid,
                        format!("Invalid address {}, cannot be parsed {:?}", endpoint_url, e),
                    ));
                }
            }
        };

        debug!("Connecting to {} with url {}", addr, endpoint_url);

        let socket = TcpStream::connect(addr).await.map_err(|err| {
            error!("Could not connect to host {}, {:?}", addr, err);
            Error::new(
                StatusCode::BadCommunicationError,
                format!("Could not connect to host {}, {:?}", addr, err),
            )
        })?;

        let (reader, writer) = tokio::io::split(socket);
        Ok(StreamConnection::new(
            FrameReader::new(reader, TcpCodec::new(decoding_options, frame_limit, budget)),
            writer,
            endpoint_url,
        ))
    }
}

impl TryFrom<SharedDecoded<EndpointDescription>> for TcpConnector {
    type Error = Error;
    fn try_from(endpoint: SharedDecoded<EndpointDescription>) -> Result<Self, Error> {
        if !is_opc_ua_binary_url(endpoint.endpoint_url.as_ref()) {
            return Err(StatusCode::BadInvalidArgument.into());
        }
        Ok(Self {
            endpoint_url: EndpointUrl::from(endpoint),
        })
    }
}

impl Connector for TcpConnector {
    type Transport = TcpTransport;

    async fn connect(
        &self,
        channel: Arc<SecureChannelState>,
        outgoing_recv: crate::transport::admission::RequestRecv,
        config: TransportConfiguration,
    ) -> Result<TcpTransport, Error> {
        let inner = StreamConnector::new(Self::connect_tcp, self.endpoint_url.clone());
        inner.connect(channel, outgoing_recv, config).await
    }

    fn default_endpoint(&self, budget: &ByteBudget) -> Result<Decoded<EndpointDescription>, Error> {
        if !self.endpoint_url.is_admitted_by(budget) {
            return Err(StatusCode::BadInvalidArgument.into());
        }
        EndpointDescription::unsecured(self.endpoint_url.as_ref(), DecodeScope::new(budget))
    }
}

#[derive(Clone)]
/// Receiver for a reverse TCP connection.
pub enum TcpConnectorReceiver {
    /// Pre-established TCP listener.
    Listener(Arc<TcpListener>),
    /// Address to bind to and listen for a connection.
    Address(SocketAddr),
}

/// Trait for verifying the server URI in a ReverseHello message.
pub trait ReverseHelloVerifier {
    /// Verify that the server URI and endpoint URL are valid and accepted.
    fn verify(&self, endpoint_url: &str, server_url: &str) -> Result<(), StatusCode>;
}

impl<T> ReverseHelloVerifier for T
where
    T: for<'a> Fn(&'a str, &'a str) -> Result<(), StatusCode>,
{
    fn verify(&self, endpoint_url: &str, server_url: &str) -> Result<(), StatusCode> {
        self(endpoint_url, server_url)
    }
}

/// Connector for reverse connections over opc/tcp.
/// This connector will listen for a connection from the server and then
/// use that to connect, instead of the other way around like the normal
/// direct connector.
pub struct ReverseTcpConnector {
    listener: TcpConnectorReceiver,
    verifier: Option<Arc<dyn ReverseHelloVerifier + Send + Sync>>,
    target_endpoint: SharedDecoded<EndpointDescription>,
}

impl ReverseTcpConnector {
    /// Create a new `ReverseTcpConnector` with the given listener and verifier.
    pub fn new(
        listener: TcpConnectorReceiver,
        verifier: Arc<dyn ReverseHelloVerifier + Send + Sync>,
        target_endpoint: SharedDecoded<EndpointDescription>,
    ) -> Self {
        Self {
            listener,
            verifier: Some(verifier),
            target_endpoint,
        }
    }

    /// Create a new `ReverseTcpConnector` with the given listener and verifier.
    pub fn new_listener(
        listener: tokio::net::TcpListener,
        verifier: Arc<dyn ReverseHelloVerifier + Send + Sync>,
        target_endpoint: SharedDecoded<EndpointDescription>,
    ) -> Self {
        Self {
            listener: TcpConnectorReceiver::Listener(Arc::new(listener)),
            verifier: Some(verifier),
            target_endpoint,
        }
    }

    /// Create a new `ReverseTcpConnector` with the given address and verifier.
    /// This will bind to the address and listen for a connection.
    ///
    /// The provided endpoint is the expected endpoint for the
    pub fn new_address(
        address: SocketAddr,
        verifier: Arc<dyn ReverseHelloVerifier + Send + Sync>,
        target_endpoint: SharedDecoded<EndpointDescription>,
    ) -> Self {
        Self {
            listener: TcpConnectorReceiver::Address(address),
            verifier: Some(verifier),
            target_endpoint,
        }
    }

    /// Create a new `ReverseConnectionBuilder` with a default verifier that just compares the
    /// endpoint URL with the target endpoint.
    pub fn new_default(
        target_endpoint: SharedDecoded<EndpointDescription>,
        listener: TcpConnectorReceiver,
    ) -> Self {
        Self {
            verifier: None,
            target_endpoint,
            listener,
        }
    }

    async fn reverse_connect_tcp(
        listener: &TcpListener,
        verifier: Option<&(dyn ReverseHelloVerifier + Send + Sync)>,
        target_endpoint: &EndpointDescription,
        endpoint_url: EndpointUrl,
        decoding_options: DecodingOptions<'static>,
        frame_limit: FrameSizeLimit,
        budget: ByteBudget,
    ) -> Result<StreamConnection<ReadHalf<TcpStream>, WriteHalf<TcpStream>>, Error> {
        let (stream, addr) = listener.accept().await.map_err(|err| {
            error!(
                "Could not accept connection from host {:?}, {:?}",
                endpoint_url, err
            );
            Error::new(
                StatusCode::BadCommunicationError,
                format!(
                    "Could not accept connection from host {:?}, {:?}",
                    endpoint_url, err
                ),
            )
        })?;

        debug!("Accepted connection from {} for url {}", addr, endpoint_url);

        let (reader, writer) = tokio::io::split(stream);
        let mut framed_read =
            FrameReader::new(reader, TcpCodec::new(decoding_options, frame_limit, budget));
        // Wait for a ReverseHello message from the server
        let reverse_hello = wait_for_reverse_hello(&mut framed_read).await?;

        // Preserve custom acceptance and the exact existing default trailing-slash comparison.
        if let Some(verifier) = verifier {
            verifier
                .verify(
                    reverse_hello.endpoint_url.as_ref(),
                    reverse_hello.server_uri.as_ref(),
                )
                .map_err(|error| {
                    Error::new(error, "Failed to verify URIs in reverse hello message")
                })?;
        } else {
            let expected = target_endpoint.endpoint_url.as_ref().trim_end_matches('/');
            if expected != reverse_hello.endpoint_url.as_ref().trim_end_matches('/') {
                warn!(
                    "Rejected reverse connection to endpoint URL: {}, expected {}",
                    reverse_hello.endpoint_url, expected
                );
                return Err(StatusCode::BadTcpEndpointUrlInvalid.into());
            }
        }
        let connected_url = EndpointUrl::from(reverse_hello.map(|message| message.endpoint_url));

        Ok(StreamConnection::new(framed_read, writer, connected_url))
    }
}

impl Connector for ReverseTcpConnector {
    type Transport = TcpTransport;

    async fn connect(
        &self,
        channel: Arc<SecureChannelState>,
        outgoing_recv: crate::transport::admission::RequestRecv,
        config: TransportConfiguration,
    ) -> Result<TcpTransport, Error> {
        match &self.listener {
            TcpConnectorReceiver::Listener(listener) => {
                let verifier = self.verifier.as_deref();
                let inner = StreamConnector::new(
                    |endpoint_url: EndpointUrl,
                     decoding_options: DecodingOptions<'static>,
                     frame_limit: FrameSizeLimit,
                     budget: ByteBudget| {
                        Self::reverse_connect_tcp(
                            listener,
                            verifier,
                            &self.target_endpoint,
                            endpoint_url,
                            decoding_options,
                            frame_limit,
                            budget,
                        )
                    },
                    EndpointUrl::from(self.target_endpoint.clone()),
                );
                inner.connect(channel, outgoing_recv, config).await
            }
            TcpConnectorReceiver::Address(addr) => {
                let listener = TcpListener::bind(addr).await.map_err(|err| {
                    error!("Could not bind to address {}, {:?}", addr, err);
                    Error::new(
                        StatusCode::BadCommunicationError,
                        format!("Could not bind to address {}, {:?}", addr, err),
                    )
                })?;
                let verifier = self.verifier.as_deref();
                let inner = StreamConnector::new(
                    |endpoint_url: EndpointUrl,
                     decoding_options: DecodingOptions<'static>,
                     frame_limit: FrameSizeLimit,
                     budget: ByteBudget| {
                        Self::reverse_connect_tcp(
                            &listener,
                            verifier,
                            &self.target_endpoint,
                            endpoint_url,
                            decoding_options,
                            frame_limit,
                            budget,
                        )
                    },
                    EndpointUrl::from(self.target_endpoint.clone()),
                );
                inner.connect(channel, outgoing_recv, config).await
            }
        }
    }

    fn default_endpoint(&self, budget: &ByteBudget) -> Result<Decoded<EndpointDescription>, Error> {
        if !self.target_endpoint.is_admitted_by(budget) {
            return Err(StatusCode::BadInvalidArgument.into());
        }
        Decoded::cloned(self.target_endpoint.as_ref(), DecodeScope::new(budget))
    }
}
