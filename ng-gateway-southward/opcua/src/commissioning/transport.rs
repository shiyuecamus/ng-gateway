//! OPC TCP on an already authorized lab address. Never follow a discovery redirect.

use ng_gateway_runtime::admission::ByteBudget;
use ng_gateway_sdk::southward::commissioning::{Context, IsolatedTarget};
use ng_gateway_southward_transport::isolated;
use opcua_client::{
    transport::{
        admission::RequestRecv, Connector, SecureChannelState, StreamConnection, StreamConnector,
        StreamTransport, TransportConfiguration,
    },
    ConnectionSource,
};
use opcua_core::comms::{
    frame_reader::FrameReader,
    tcp_codec::{FrameSizeLimit, TcpCodec},
    url::EndpointUrl,
};
use opcua_types::{
    admission::{shared::SharedDecoded, DecodeScope, Decoded},
    DecodingOptions, EndpointDescription, Error, StatusCode,
};
use std::{
    net::{IpAddr, SocketAddr},
    sync::Arc,
};
use sync_wrapper::SyncFuture;
use tokio::{
    io::{self, ReadHalf, WriteHalf},
    net::TcpStream,
};
use url::Url;

/// Reject ambiguous URLs and nonlocal references before opening any socket.
pub(super) fn address(url: &str) -> Option<SocketAddr> {
    let url = Url::parse(url).ok()?;
    if url.scheme() != "opc.tcp"
        || url.password().is_some()
        || !url.username().is_empty()
        || url.fragment().is_some()
        || url.query().is_some()
    {
        return None;
    }
    let host = url
        .host_str()?
        .trim_start_matches('[')
        .trim_end_matches(']')
        .parse::<IpAddr>()
        .ok()?;
    Some(SocketAddr::new(host, url.port().unwrap_or(4840)))
}

/// Discovery and activation each acquire their own one-shot transport authority.
#[derive(Clone)]
pub(super) struct Bound {
    pub url: EndpointUrl,
    pub target: Arc<IsolatedTarget>,
    pub context: Context,
}

impl ConnectionSource for Bound {
    type Builder = Self;
    fn get_connector(&self, endpoint: &SharedDecoded<EndpointDescription>) -> Result<Self, Error> {
        if endpoint.endpoint_url.as_ref() != self.url.as_ref() {
            return Err(StatusCode::BadTcpEndpointUrlInvalid.into());
        }
        Ok(self.clone())
    }
}

impl Connector for Bound {
    type Transport = StreamTransport<ReadHalf<TcpStream>, WriteHalf<TcpStream>>;
    async fn connect(
        &self,
        channel: Arc<SecureChannelState>,
        outgoing: RequestRecv,
        config: TransportConfiguration,
    ) -> Result<Self::Transport, Error> {
        let request = self.clone();
        let connector = StreamConnector::new(
            move |url: EndpointUrl,
                  options: DecodingOptions<'static>,
                  limit: FrameSizeLimit,
                  budget: ByteBudget| {
                let request = request.clone();
                async move {
                    if address(url.as_ref()) != Some(request.target.endpoint)
                        || url.as_ref() != request.url.as_ref()
                    {
                        return Err(Error::from(StatusCode::BadTcpEndpointUrlInvalid));
                    }
                    let stream =
                        SyncFuture::new(isolated::connect(&request.target, &request.context))
                            .await
                            .map_err(|_| Error::from(StatusCode::BadCommunicationError))?;
                    let (rx, tx) = io::split(stream);
                    Ok(StreamConnection::new(
                        FrameReader::new(rx, TcpCodec::new(options, limit, budget)),
                        tx,
                        url,
                    ))
                }
            },
            self.url.clone(),
        );
        connector.connect(channel, outgoing, config).await
    }
    fn default_endpoint(&self, budget: &ByteBudget) -> Result<Decoded<EndpointDescription>, Error> {
        if !self.url.is_admitted_by(budget) {
            return Err(StatusCode::BadInvalidArgument.into());
        }
        EndpointDescription::unsecured(self.url.as_ref(), DecodeScope::new(budget))
    }
}
