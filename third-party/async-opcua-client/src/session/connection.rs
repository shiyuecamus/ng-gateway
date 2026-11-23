use ng_gateway_runtime::admission::ByteBudget;
use opcua_types::admission::shared::SharedDecoded;
use opcua_types::admission::Decoded;
use std::{net::SocketAddr, str::FromStr, sync::Arc};

use opcua_core::{comms::url::is_opc_ua_binary_url, sync::RwLock};
use opcua_crypto::{CertificateStore, SecurityPolicy};
use opcua_types::namespaces::NamespaceMap;
use opcua_types::{
    ContextOwned, EndpointDescription, Error, MessageSecurityMode, StatusCode, TypeLoader,
    UserTokenType,
};
use tokio::net::TcpListener;

use crate::{
    reverse_connect::TcpConnectorReceiver,
    transport::{
        tcp::TransportConfiguration, ConnectorBuilder, ReverseHelloVerifier, ReverseTcpConnector,
    },
    AsyncSecureChannel, ClientConfig, IdentityToken,
};

use super::{Client, EndpointInfo, Session, SessionEventLoop};

struct SessionBuilderInner {
    allocation_budget: ByteBudget,
    user_identity_token: IdentityToken,
    type_loaders: Vec<Arc<dyn TypeLoader>>,
}

/// Trait for getting a connection builder for a given endpoint.
/// This is not the neatest interface, but it makes it possible to use a different
/// connection source in the session builder.
///
/// Essentially, ConnectionSource takes an endpoint, and returns a connector builder,
/// which is directly converted into a connector, which is then used to create a
/// transport.
///
/// In practice:
///
///  - A ConnectionSource uses an EndpointDescription to get a ConnectorBuilder.
///  - A ConnectorBuilder is directly converted into a Connector. This trait exists
///    so that methods that connect to an endpoint can take a type that implements ConnectorBuilder,
///    for example an endpoint description.
///  - A Connector is used to create a transport, which is then used to connect to the server.
pub trait ConnectionSource {
    /// The type of connector builder returned by this connection source.
    type Builder: ConnectorBuilder;

    /// Get a connector builder for the given endpoint description.
    fn get_connector(
        &self,
        endpoint: &SharedDecoded<EndpointDescription>,
    ) -> Result<Self::Builder, Error>;
}

/// Connection source for a direct OPC/TCP binary connection.
/// This is the default connection source used by the session builder, and by far the most
/// common when connecting to an OPC-UA server.
pub struct DirectConnectionSource;

impl ConnectionSource for DirectConnectionSource {
    type Builder = crate::transport::TcpConnector;
    fn get_connector(
        &self,
        endpoint: &SharedDecoded<EndpointDescription>,
    ) -> Result<Self::Builder, Error> {
        crate::transport::TcpConnector::try_from(endpoint.clone())
    }
}

/// Connection source for a reverse connection.
/// When using this, the server will initiate the connection to the client.
pub struct ReverseConnectionSource {
    listener: TcpConnectorReceiver,
    verifier: Option<Arc<dyn ReverseHelloVerifier + Send + Sync>>,
}

impl ReverseConnectionSource {
    /// Create a new reverse connection source with a TCP listener.
    pub fn new_listener(listener: Arc<TcpListener>) -> Self {
        Self {
            listener: TcpConnectorReceiver::Listener(listener),
            verifier: None,
        }
    }

    /// Create a new reverse connection source listening on the given address.
    pub fn new_address(address: SocketAddr) -> Self {
        Self {
            listener: TcpConnectorReceiver::Address(address),
            verifier: None,
        }
    }

    /// Set a custom verifier for the reverse connection source.
    /// If not set, the default verifier will be used, which
    /// simply compares the endpoint URL with the configured endpoint URL.
    pub fn with_verifier(
        mut self,
        verifier: impl ReverseHelloVerifier + Send + Sync + 'static,
    ) -> Self {
        self.verifier = Some(Arc::new(verifier));
        self
    }
}

impl ConnectionSource for ReverseConnectionSource {
    type Builder = ReverseTcpConnector;

    fn get_connector(
        &self,
        endpoint: &SharedDecoded<EndpointDescription>,
    ) -> Result<Self::Builder, Error> {
        if let Some(verifier) = self.verifier.clone() {
            Ok(ReverseTcpConnector::new(
                self.listener.clone(),
                verifier,
                endpoint.clone(),
            ))
        } else {
            Ok(ReverseTcpConnector::new_default(
                endpoint.clone(),
                self.listener.clone(),
            ))
        }
    }
}

/// Type-state builder for a session and session event loop.
/// To use, you will typically first call [SessionBuilder::with_endpoints] to set
/// a list of available endpoints, then one of the `connect_to` methods, then finally
/// [SessionBuilder::build].
pub struct SessionBuilder<'a, T = (), R = (), C = DirectConnectionSource> {
    endpoint: T,
    config: &'a ClientConfig,
    endpoints: R,
    inner: SessionBuilderInner,
    connection_source: C,
}

impl<'a> SessionBuilder<'a, (), (), DirectConnectionSource> {
    /// Create a new, empty session builder.
    pub fn new(config: &'a ClientConfig, allocation_budget: ByteBudget) -> Self {
        Self {
            endpoint: (),
            config,
            endpoints: (),
            inner: SessionBuilderInner {
                allocation_budget,
                user_identity_token: IdentityToken::Anonymous,
                type_loaders: Vec::new(),
            },
            connection_source: DirectConnectionSource,
        }
    }
}

impl<'a, T, C> SessionBuilder<'a, T, (), C> {
    /// Set a list of available endpoints on the server.
    ///
    /// You'll typically get this from [Client::get_server_endpoints].
    pub fn with_endpoints(
        self,
        endpoints: Decoded<Vec<EndpointDescription>>,
    ) -> SessionBuilder<'a, T, Decoded<Vec<EndpointDescription>>, C> {
        SessionBuilder {
            inner: self.inner,
            endpoint: self.endpoint,
            config: self.config,
            endpoints,
            connection_source: self.connection_source,
        }
    }
}

impl<'a, T, R, C> SessionBuilder<'a, T, R, C> {
    /// Set the user identity token to use.
    pub fn user_identity_token(mut self, identity_token: IdentityToken) -> Self {
        self.inner.user_identity_token = identity_token;
        self
    }

    /// Add an initial type loader to the session. You can add more of these later.
    /// Note that custom type loaders will likely not work until namespaces
    /// are fetched from the server.
    pub fn type_loader(mut self, type_loader: Arc<dyn TypeLoader>) -> Self {
        self.inner.type_loaders.push(type_loader);
        self
    }

    fn endpoint_supports_token(&self, endpoint: &EndpointDescription) -> bool {
        match &self.inner.user_identity_token {
            IdentityToken::Anonymous => {
                endpoint.user_identity_tokens.is_none()
                    || endpoint
                        .user_identity_tokens
                        .as_ref()
                        .is_some_and(|e| e.iter().any(|p| p.token_type == UserTokenType::Anonymous))
            }
            IdentityToken::UserName(_, _) => endpoint
                .user_identity_tokens
                .as_ref()
                .is_some_and(|e| e.iter().any(|p| p.token_type == UserTokenType::UserName)),
            IdentityToken::X509(_, _) => endpoint
                .user_identity_tokens
                .as_ref()
                .is_some_and(|e| e.iter().any(|p| p.token_type == UserTokenType::Certificate)),
            IdentityToken::IssuedToken(_) => endpoint
                .user_identity_tokens
                .as_ref()
                .is_some_and(|e| e.iter().any(|p| p.token_type == UserTokenType::IssuedToken)),
        }
    }

    /// Set the connection source to use. This is used to create the transport
    /// connector. Defaults to a direct TCP connection, implemented by `()`.
    pub fn with_connector<CS>(self, connection_source: CS) -> SessionBuilder<'a, T, R, CS>
    where
        CS: ConnectionSource,
    {
        SessionBuilder {
            inner: self.inner,
            endpoint: self.endpoint,
            config: self.config,
            endpoints: self.endpoints,
            connection_source,
        }
    }
}

impl<'a, C> SessionBuilder<'a, (), Decoded<Vec<EndpointDescription>>, C> {
    /// Connect to an endpoint matching the given endpoint description.
    pub fn connect_to_matching_endpoint(
        self,
        endpoint: impl Into<EndpointDescription>,
    ) -> Result<SessionBuilder<'a, Decoded<EndpointDescription>, (), C>, Error> {
        let endpoint = endpoint.into();

        let security_policy = SecurityPolicy::from_str(endpoint.security_policy_uri.as_ref())
            .map_err(|_| {
                Error::new(
                    StatusCode::BadSecurityPolicyRejected,
                    format!(
                        "Invalid security policy: {}",
                        endpoint.security_policy_uri.as_ref()
                    ),
                )
            })?;
        let server_endpoint = Client::find_matching_endpoint(
            &self.endpoints,
            endpoint.endpoint_url.as_ref(),
            security_policy,
            endpoint.security_mode,
        )
        .ok_or(Error::new(
            StatusCode::BadTcpEndpointUrlInvalid,
            format!(
                "Cannot find matching endpoint for {}",
                endpoint.endpoint_url.as_ref()
            ),
        ))?;

        Ok(SessionBuilder {
            inner: self.inner,
            endpoint: self.endpoints.map(|_| server_endpoint),
            config: self.config,
            endpoints: (),
            connection_source: self.connection_source,
        })
    }

    /// Connect to the configured default endpoint, this will use the user identity token configured in the
    /// default endpoint.
    pub fn connect_to_default_endpoint(
        mut self,
    ) -> Result<SessionBuilder<'a, Decoded<EndpointDescription>, (), C>, Error> {
        let default_endpoint_id = self.config.default_endpoint.clone();
        let endpoint = if default_endpoint_id.is_empty() {
            return Err(Error::new(
                StatusCode::BadConfigurationError,
                "No default endpoint has been specified",
            ));
        } else if let Some(endpoint) = self.config.endpoints.get(&default_endpoint_id) {
            endpoint.clone()
        } else {
            return Err(Error::new(
                StatusCode::BadInvalidArgument,
                format!("Cannot find default endpoint with id {default_endpoint_id}"),
            ));
        };
        let user_identity_token = self.config.client_identity_token(
            &endpoint.user_token_id,
            opcua_types::admission::DecodeScope::new(&self.inner.allocation_budget),
        )?;
        let endpoint = self
            .config
            .endpoint_description_for_client_endpoint(&endpoint, &self.endpoints)?;
        self.inner.user_identity_token = user_identity_token;
        Ok(SessionBuilder {
            inner: self.inner,
            endpoint: self.endpoints.map(|_| endpoint),
            config: self.config,
            endpoints: (),
            connection_source: self.connection_source,
        })
    }

    /// Connect to the configured endpoint with the given id, this will use the user identity token configured in the
    /// configured endpoint.
    pub fn connect_to_endpoint_id(
        mut self,
        endpoint_id: impl Into<String>,
    ) -> Result<SessionBuilder<'a, Decoded<EndpointDescription>, (), C>, Error> {
        let endpoint_id = endpoint_id.into();
        let endpoint = self.config.endpoints.get(&endpoint_id).ok_or_else(|| {
            Error::new(
                StatusCode::BadInvalidArgument,
                format!("Cannot find endpoint with id {endpoint_id}"),
            )
        })?;
        let user_identity_token = self.config.client_identity_token(
            &endpoint.user_token_id,
            opcua_types::admission::DecodeScope::new(&self.inner.allocation_budget),
        )?;

        let endpoint = self
            .config
            .endpoint_description_for_client_endpoint(endpoint, &self.endpoints)?;
        self.inner.user_identity_token = user_identity_token;
        Ok(SessionBuilder {
            inner: self.inner,
            endpoint: self.endpoints.map(|_| endpoint),
            config: self.config,
            endpoints: (),
            connection_source: self.connection_source,
        })
    }

    /// Attempt to pick the "best" endpoint. If `secure` is `false` this means
    /// any unencrypted endpoint that supports the configured identity token.
    /// If `secure` is `true`, the endpoint that supports the configured identity token with the highest
    /// `securityLevel`.
    pub fn connect_to_best_endpoint(
        self,
        secure: bool,
    ) -> Result<SessionBuilder<'a, Decoded<EndpointDescription>, (), C>, Error> {
        let endpoint = if secure {
            self.endpoints
                .iter()
                .filter(|e| self.endpoint_supports_token(e))
                .max_by(|a, b| a.security_level.cmp(&b.security_level))
        } else {
            self.endpoints.iter().find(|e| {
                e.security_mode == MessageSecurityMode::None && self.endpoint_supports_token(e)
            })
        };
        let Some(endpoint) = endpoint else {
            return Err(Error::new(
                StatusCode::BadInvalidArgument,
                "No suitable endpoint found",
            ));
        };
        Ok(SessionBuilder {
            inner: self.inner,
            endpoint: {
                let selected = self
                    .endpoints
                    .iter()
                    .position(|candidate| std::ptr::eq(candidate, endpoint))
                    .ok_or_else(|| {
                        Error::new(
                            StatusCode::BadUnexpectedError,
                            "Selected endpoint is absent",
                        )
                    })?;
                self.endpoints
                    .map(|mut endpoints| endpoints.swap_remove(selected))
            },
            config: self.config,
            endpoints: (),
            connection_source: self.connection_source,
        })
    }
}

impl<'a, R, C> SessionBuilder<'a, (), R, C> {
    /// Connect directly to an endpoint description, this does not require you to list
    /// endpoints on the server first.
    pub fn connect_to_endpoint_directly(
        self,
        endpoint: Decoded<EndpointDescription>,
    ) -> Result<SessionBuilder<'a, Decoded<EndpointDescription>, R, C>, Error> {
        if !is_opc_ua_binary_url(endpoint.endpoint_url.as_ref()) {
            return Err(Error::new(
                StatusCode::BadTcpEndpointUrlInvalid,
                format!(
                    "Endpoint url {} is not a valid / supported url",
                    endpoint.endpoint_url
                ),
            ));
        }
        Ok(SessionBuilder {
            endpoint,
            config: self.config,
            endpoints: self.endpoints,
            inner: self.inner,
            connection_source: self.connection_source,
        })
    }
}

type ResultEventLoop<C> =
    SessionEventLoop<<<C as ConnectionSource>::Builder as ConnectorBuilder>::ConnectorType>;

impl<R, C> SessionBuilder<'_, Decoded<EndpointDescription>, R, C>
where
    C: ConnectionSource,
{
    /// Build the session and session event loop. Note that you will need to
    /// start polling the event loop before a connection is actually established.
    pub fn build(
        self,
        certificate_store: Arc<RwLock<CertificateStore>>,
    ) -> Result<(SharedDecoded<Session>, ResultEventLoop<C>), Error> {
        if !ng_gateway_runtime::admission::ByteBudget::is_same_domain(
            self.endpoint.allocation_budget(),
            &self.inner.allocation_budget,
        ) {
            return Err(StatusCode::BadInvalidArgument.into());
        }
        let ctx = self.make_encoding_context();
        let endpoint = SharedDecoded::from(self.endpoint);
        let connector = self
            .connection_source
            .get_connector(&endpoint)?
            .build(&self.inner.allocation_budget)?;
        Session::new(
            Self::build_channel_inner(
                certificate_store,
                self.inner.user_identity_token,
                endpoint,
                self.config,
                ctx,
            ),
            self.config,
            connector,
        )
    }

    fn make_encoding_context(&self) -> ContextOwned {
        let mut encoding_context = ContextOwned::new_default(
            NamespaceMap::new(self.inner.allocation_budget.clone()),
            self.config.decoding_options.as_comms_decoding_options(),
        );

        for loader in self.inner.type_loaders.iter().cloned() {
            encoding_context.loaders_mut().add(loader);
        }

        encoding_context
    }

    fn build_channel_inner(
        certificate_store: Arc<RwLock<CertificateStore>>,
        identity_token: IdentityToken,
        endpoint: SharedDecoded<EndpointDescription>,
        config: &ClientConfig,
        ctx: ContextOwned,
    ) -> AsyncSecureChannel {
        AsyncSecureChannel::new(
            certificate_store,
            EndpointInfo {
                endpoint,
                user_identity_token: identity_token,
                preferred_locales: config.preferred_locales.clone(),
            },
            config.session_retry_policy(),
            config.performance.ignore_clock_skew,
            TransportConfiguration {
                send_buffer_size: config.decoding_options.max_chunk_size,
                recv_buffer_size: config.decoding_options.max_incoming_chunk_size,
                max_message_size: config.decoding_options.max_message_size,
                max_chunk_count: config.decoding_options.max_chunk_count,
                max_pending_service_requests: config.max_pending_service_requests,
                max_pending_publish_requests: config.max_pending_publish_requests,
            },
            config.channel_lifetime,
            Arc::new(RwLock::new(ctx)),
        )
    }

    /// Build a channel only, not creating a session.
    /// This is useful if you want to manage the session lifetime yourself.
    pub fn build_channel(
        self,
        certificate_store: Arc<RwLock<CertificateStore>>,
    ) -> Result<AsyncSecureChannel, Error> {
        if !ng_gateway_runtime::admission::ByteBudget::is_same_domain(
            self.endpoint.allocation_budget(),
            &self.inner.allocation_budget,
        ) {
            return Err(StatusCode::BadInvalidArgument.into());
        }
        let ctx = self.make_encoding_context();
        let endpoint = SharedDecoded::from(self.endpoint);
        Ok(Self::build_channel_inner(
            certificate_store,
            self.inner.user_identity_token,
            endpoint,
            self.config,
            ctx,
        ))
    }
}

#[cfg(test)]
mod shared_session_factory_tests {
    use super::*;
    use crate::{lifecycle::SessionLifecycle, ClientBuilder};
    use opcua_core::config::Config;
    use opcua_types::admission::{cloning::AdmittedClone, DecodeScope};

    /// Construct actual caller-owned channel inputs before isolating Session factory admission.
    fn fixture() -> anyhow::Result<(
        Client,
        AsyncSecureChannel,
        crate::transport::TcpConnector,
        tempfile::TempDir,
        ByteBudget,
    )> {
        let budget = {
            let root = ByteBudget::control_bytes().expect("test root layout");
            ByteBudget::try_new(root.checked_add(4 * 1024 * 1024).expect("test quota total"))
                .expect("test budget admission")
        };
        let directory = tempfile::tempdir()?;
        let client = ClientBuilder::new(directory.path(), budget.clone())
            .application_name("Shared Session identity")
            .application_uri("urn:ng:shared-session")
            .product_uri("urn:ng:shared-session-product")
            .client()
            .map_err(|errors| anyhow::anyhow!(errors.join("; ")))?;
        let source = EndpointDescription::from("opc.tcp://127.0.0.1:4840/");
        let scope = DecodeScope::new(&budget);
        let copied = source.try_clone(&scope)?;
        let endpoint = scope.finish(copied);
        let builder = client
            .session_builder()
            .connect_to_endpoint_directly(endpoint)?;
        let channel = builder.build_channel(Arc::clone(client.certificate_store()))?;
        let connector =
            crate::transport::TcpConnector::try_from(channel.endpoint_info().endpoint.clone())?;
        Ok((client, channel, connector, directory, budget))
    }

    /// Lifecycle-only credit cannot hide the actual shared Session/header/text allocations.
    #[test]
    fn shared_session_factory_refuses_body_when_only_actual_lifecycle_credit_remains(
    ) -> anyhow::Result<()> {
        let (client, channel, connector, directory, budget) = fixture()?;
        let baseline = budget.used_bytes();
        let lifecycle = SessionLifecycle::new(&budget)?;
        let lifecycle_bytes = budget.used_bytes() - baseline;
        drop(lifecycle);
        assert_eq!(budget.used_bytes(), baseline);
        let pressure = budget
            .reserve(budget.limit() - baseline - lifecycle_bytes)
            .ok_or_else(|| anyhow::anyhow!("fixture original quota pressure"))?;
        let result = Session::new(channel, &client.config, connector);
        let error = match result {
            Err(error) => error,
            Ok(_) => anyhow::bail!("actual shared Session storage escaped original admission"),
        };
        assert_eq!(error.status(), StatusCode::BadEncodingLimitsExceeded);
        drop(error);
        drop(pressure);
        drop(client);
        drop(directory);
        assert_eq!(
            budget.used_bytes(),
            ByteBudget::control_bytes().expect("root layout")
        );
        Ok(())
    }

    /// Original identity semantics and actual shared allocation survive zero-credit observer cloning.
    #[test]
    fn shared_session_identity_clone_at_full_quota_and_final_observer_keep_exact_backing(
    ) -> anyhow::Result<()> {
        let (client, channel, connector, directory, budget) = fixture()?;
        let expected = client.config.application_description();
        let (session, event_loop) = Session::new(channel, &client.config, connector)?;
        assert_eq!(session.application_description, expected);
        assert_eq!(
            session.session_name.as_ref(),
            client.config.session_name.as_str()
        );
        let published = std::ptr::from_ref::<Session>(&session);
        let retained = budget.used_bytes();
        let pressure = budget
            .reserve(budget.limit() - retained)
            .ok_or_else(|| anyhow::anyhow!("fixture full original quota"))?;
        let observer = session.clone();
        assert!(SharedDecoded::ptr_eq(&session, &observer));
        assert_eq!(std::ptr::from_ref::<Session>(&observer), published);
        assert_eq!(budget.used_bytes(), budget.limit());
        drop(session);
        drop(event_loop);
        drop(pressure);
        assert!(budget.used_bytes() > ByteBudget::control_bytes().expect("root layout"));
        assert_eq!(std::ptr::from_ref::<Session>(&observer), published);
        drop(observer);
        drop(client);
        drop(directory);
        assert_eq!(
            budget.used_bytes(),
            ByteBudget::control_bytes().expect("root layout")
        );
        Ok(())
    }
}
