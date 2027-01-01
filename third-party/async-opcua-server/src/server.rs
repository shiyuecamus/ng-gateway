use std::{
    net::{SocketAddr, ToSocketAddrs},
    sync::{
        atomic::{AtomicU16, AtomicU8},
        Arc,
    },
    time::Duration,
};

use crate::connections::ConnectionTasks;
use arc_swap::ArcSwap;
use futures::{future::Either, never::Never};
use opcua_core::{sync::RwLock, trace_read_lock, trace_write_lock};
use opcua_nodes::DefaultTypeTree;
use tokio::{
    net::TcpListener,
    pin,
    sync::Notify,
    task::{Id, JoinError},
};
use tokio_util::sync::CancellationToken;
use tracing::{debug, error, info, warn, Instrument};

use opcua_core::{config::Config, handle::AtomicHandle};
use opcua_crypto::CertificateStore;

use crate::{
    diagnostics::ServerDiagnostics,
    node_manager::{DefaultTypeTreeGetter, ServerContext},
    reverse_connect::{self, ReverseConnectionManager},
    session::controller::SessionStarter,
    transport::{
        tcp::{TcpConnector, TransportConfig},
        ReverseTcpConnector,
    },
    ServerStatusWrapper,
};
use opcua_types::{DateTime, LocalizedText, MessageSecurityMode, ServerState, UAString};

use super::{
    authenticator::DefaultAuthenticator,
    builder::ServerBuilder,
    config::ServerConfig,
    info::ServerInfo,
    node_manager::{NodeManagers, NodeManagersRef},
    server_handle::ServerHandle,
    session::manager::SessionManager,
    subscriptions::SubscriptionCache,
    ServerCapabilities,
};

/// The server struct. This is consumed when run, so you will typically not hold onto this for longer
/// periods of time.
pub struct Server {
    /// Certificate store
    certificate_store: Arc<RwLock<CertificateStore>>,
    /// Session manager
    session_manager: Arc<RwLock<SessionManager>>,
    /// Physical connection slots retain metadata until their real joins are observed.
    connections: ConnectionTasks,
    /// Server configuration, fixed after the server is started
    config: Arc<ServerConfig>,
    /// Context for use by connections to access general server state.
    info: Arc<ServerInfo>,
    /// Subscription cache, global because subscriptions outlive sessions.
    subscriptions: Arc<SubscriptionCache>,
    /// List of node managers
    node_managers: NodeManagers,
    /// Cancellation token
    token: CancellationToken,
    /// Notify that is woken up if a new session is added to the session manager.
    session_notify: Arc<Notify>,
    /// Wrapper managing the `ServerStatus` server variable.
    status: opcua_types::admission::shared::SharedDecoded<ServerStatusWrapper>,
    /// Manager for reverse connections. This does nothing unless users register
    /// reverse connect targets.
    reverse_connect_manager: ReverseConnectionManager,
}

impl Drop for Server {
    fn drop(&mut self) {
        self.token.cancel();
    }
}

impl Server {
    pub(crate) fn new_from_builder(builder: ServerBuilder) -> Result<(Self, ServerHandle), String> {
        if let Err(e) = builder.config.validate() {
            return Err(format!(
                "Builder configuration is invalid: {}",
                e.join(", ")
            ));
        }

        let mut config = builder.config;

        let application_name = config.application_name.clone();
        let application_uri = UAString::from(&config.application_uri);
        let product_uri = UAString::from(&config.product_uri);
        let servers = vec![config.application_uri.clone()];
        /* let base_endpoint = format!(
            "opc.tcp://{}:{}",
            config.tcp_config.host, config.tcp_config.port
        ); */

        // let diagnostics = Arc::new(RwLock::new(ServerDiagnostics::default()));
        let send_buffer_size = config.limits.send_buffer_size;
        let receive_buffer_size = config.limits.receive_buffer_size;

        let allocation_budget = builder.allocation_budget;

        let application_description = if config.create_sample_keypair {
            Some(config.application_description())
        } else {
            None
        };

        let (mut certificate_store, server_certificate, server_pkey) =
            CertificateStore::new_with_x509_data(
                &config.pki_dir,
                false,
                config.certificate_path.as_deref(),
                config.private_key_path.as_deref(),
                application_description,
                allocation_budget.clone(),
            );

        if (server_certificate.is_none() || server_pkey.is_none())
            && config
                .endpoints
                .values()
                .any(|endpoint| endpoint.message_security_mode() != MessageSecurityMode::None)
        {
            return Err("Secure server endpoints require a readable matching application certificate and private key".into());
        }
        if builder.expected_certificate_sha256.is_some_and(|expected| {
            !server_certificate
                .as_ref()
                .is_some_and(|certificate| certificate.matches_sha256(expected))
        }) {
            return Err("Application certificate changed after identity preparation".into());
        }

        config
            .read_x509_thumbprints(opcua_types::admission::DecodeScope::new(&allocation_budget))?;

        if config.certificate_validation.trust_client_certs {
            info!("Server has chosen to auto trust client certificates. You do not want to do this in production code.");
            certificate_store.set_trust_unknown_certs(true);
        }
        certificate_store.set_check_time(config.certificate_validation.check_time);

        let config = Arc::new(config);

        let service_level = Arc::new(AtomicU8::new(255));

        let type_tree = Arc::new(RwLock::new(DefaultTypeTree::new(
            opcua_types::namespaces::NamespaceMap::new(allocation_budget.clone()),
        )));

        let certificate_store = Arc::new(RwLock::new(certificate_store));
        let info = ServerInfo {
            allocation_budget,
            certificate_store: Arc::clone(&certificate_store),
            authenticator: builder
                .authenticator
                .unwrap_or_else(|| Arc::new(DefaultAuthenticator::new(config.user_tokens.clone()))),
            application_uri,
            product_uri,
            application_name: LocalizedText {
                locale: UAString::null(),
                text: UAString::from(application_name),
            },
            start_time: ArcSwap::new(Arc::new(opcua_types::DateTime::now())),
            servers,
            config: config.clone(),
            server_certificate,
            server_pkey,
            operational_limits: config.limits.operational.clone(),
            state: ArcSwap::new(Arc::new(ServerState::Shutdown)),
            send_buffer_size,
            receive_buffer_size,
            type_tree: type_tree.clone(),
            subscription_id_handle: AtomicHandle::new(1),
            monitored_item_id_handle: AtomicHandle::new(1),
            secure_channel_id_handle: Arc::new(AtomicHandle::new(1)),
            capabilities: ServerCapabilities::default(),
            service_level: service_level.clone(),
            port: AtomicU16::new(config.tcp_config.port),
            type_tree_getter: builder
                .type_tree_getter
                .unwrap_or_else(|| Arc::new(DefaultTypeTreeGetter)),
            type_loaders: RwLock::new(builder.type_loaders),
            diagnostics: ServerDiagnostics {
                enabled: config.diagnostics,
                ..Default::default()
            },
        };

        for (id, endpoint) in &config.endpoints {
            info.advertised_user_token_policies(endpoint)
                .map_err(|error| {
                    format!("Invalid user token policies for endpoint {id}: {error}")
                })?;
        }
        if info.server_certificate.is_none() {
            info!("Server has no application identity; only no-security endpoints are configured");
        }
        let info = Arc::new(info);
        let subscriptions = Arc::new(SubscriptionCache::new(
            config.limits.subscriptions,
            &info.allocation_budget,
            builder.token.clone(),
        ));

        let node_managers_ref = NodeManagersRef::new_empty();
        let status_wrapper = opcua_types::admission::shared::SharedDecoded::build(
            opcua_types::admission::DecodeScope::new(&info.allocation_budget),
            |_| {
                ServerStatusWrapper::new(
                    &builder.build_info,
                    Arc::clone(&subscriptions),
                    &info.allocation_budget,
                )
            },
        )
        .map_err(|error| error.to_string())?;
        let context = ServerContext {
            node_managers: node_managers_ref.clone(),
            subscriptions: subscriptions.clone(),
            info: info.clone(),
            authenticator: info.authenticator.clone(),
            type_tree: type_tree.clone(),
            type_tree_getter: info.type_tree_getter.clone(),
            status: status_wrapper.clone(),
        };

        let mut final_node_managers = Vec::new();
        for nm_builder in builder.node_managers {
            final_node_managers.push(
                nm_builder
                    .build(context.clone())
                    .map_err(|error| format!("Node manager construction failed: {error}"))?,
            );
        }

        let node_managers = NodeManagers::new(final_node_managers);
        node_managers_ref.init_from_node_managers(node_managers.clone());

        let session_notify = Arc::new(Notify::new());
        let session_manager = Arc::new(RwLock::new(SessionManager::new(
            info.clone(),
            session_notify.clone(),
        )));

        let (reverse_connect_manager, reverse_connect_handle) =
            reverse_connect::ReverseConnectionManager::new(Duration::from_millis(
                config.reverse_connect_failure_delay_ms,
            ));

        let connections =
            ConnectionTasks::new(&info.allocation_budget, config.limits.max_connections)
                .map_err(|error| format!("Connection metadata admission failed: {error}"))?;
        let handle = ServerHandle::new(
            info.clone(),
            service_level,
            subscriptions.clone(),
            node_managers.clone(),
            session_manager.clone(),
            type_tree.clone(),
            status_wrapper.clone(),
            builder.token.clone(),
            reverse_connect_handle,
        );
        Ok((
            Self {
                certificate_store,
                session_manager,
                connections,
                subscriptions,
                config,
                info,
                node_managers,
                token: builder.token,
                session_notify,
                status: status_wrapper.clone(),
                reverse_connect_manager,
            },
            handle,
        ))
    }

    /// Get a reference to the SubscriptionCache containing all subscriptions on the server.
    pub fn subscriptions(&self) -> Arc<SubscriptionCache> {
        self.subscriptions.clone()
    }

    #[allow(clippy::await_holding_lock)]
    async fn initialize_node_managers(&self, context: &ServerContext) -> Result<(), String> {
        info!("Initializing node managers");
        {
            if self.node_managers.is_empty() {
                return Err("No node managers defined, server is invalid".to_string());
            }

            // Normally we would strongly attempt to avoid holding a lock over an await point,
            // but during initialization we essentially own the type tree, so this shouldn't deadlock
            // unless a manager for whatever reason attempts to lock the type tree again.
            let mut type_tree = trace_write_lock!(self.info.type_tree);

            for mgr in self.node_managers.iter() {
                mgr.init(&mut type_tree, context.clone())
                    .await
                    .map_err(|error| {
                        format!("Node manager {} initialization failed: {error}", mgr.name())
                    })?;
            }
        }
        Ok(())
    }

    #[cfg(feature = "discovery-server-registration")]
    async fn run_discovery_server_registration(info: Arc<ServerInfo>) -> Never {
        let registered_server = info.registered_server();
        let Some(discovery_server_url) = info.config.discovery_server_url.as_ref() else {
            loop {
                futures::future::pending::<()>().await;
            }
        };
        crate::discovery::periodic_discovery_server_registration(
            discovery_server_url,
            registered_server,
            info.config.pki_dir.clone(),
            Duration::from_secs(5 * 60),
            info.allocation_budget.clone(),
        )
        .await
    }

    /// Run the server using a given TCP listener.
    /// The configured TCP endpoint is used to create endpoint descriptions even
    /// when the listener is bound to a different local socket.
    ///
    /// This matters for container, Docker bridge, Kubernetes NodePort, and
    /// reverse-proxy deployments where the listener address is an internal
    /// socket while strict clients must see the externally reachable endpoint
    /// URL in `GetEndpointsResponse`.
    pub async fn run_with(mut self, listener: TcpListener) -> Result<(), String> {
        let context = ServerContext {
            node_managers: self.node_managers.as_weak(),
            subscriptions: self.subscriptions.clone(),
            info: self.info.clone(),
            authenticator: self.info.authenticator.clone(),
            type_tree: self.info.type_tree.clone(),
            type_tree_getter: self.info.type_tree_getter.clone(),
            status: self.status.clone(),
        };
        let outcome = self.run_listener(listener, &context).await;
        self.token.cancel();
        let cleanup = self.shutdown_workers().await;
        outcome.and(cleanup)
    }

    /// Unconditionally join every initialized or partially initialized producer before returning.
    async fn shutdown_workers(&self) -> Result<(), String> {
        let mut failed = false;
        for manager in self.node_managers.iter() {
            if let Err(error) = manager.shutdown().await {
                warn!(status = %error.status(), "Node manager worker shutdown failed");
                failed = true;
            }
        }
        if let Err(error) = self.status.sampler().shutdown().await {
            warn!(status = %error.status(), "Server status worker shutdown failed");
            failed = true;
        }
        if failed {
            Err("One or more periodic workers failed during shutdown".to_owned())
        } else {
            Ok(())
        }
    }

    /// Serve connections while the outer owner guarantees unconditional worker cleanup.
    async fn run_listener(
        &mut self,
        listener: TcpListener,
        context: &ServerContext,
    ) -> Result<(), String> {
        self.initialize_node_managers(context).await?;
        // Worker startup belongs to the running server, never fallible synchronous construction.
        self.status
            .sampler()
            .run(Duration::from_secs(1), Arc::clone(&self.subscriptions))
            .map_err(|error| error.to_string())?;

        self.status
            .set_server_started()
            .map_err(|error| error.to_string())?;
        self.info.start_time.store(Arc::new(DateTime::now()));

        let addr = listener
            .local_addr()
            .map_err(|e| format!("Failed to bind socket: {e:?}"))?;
        info!("Now listening for connections on {addr}");

        self.log_endpoint_info();

        #[cfg(feature = "discovery-server-registration")]
        let discovery_fut = Self::run_discovery_server_registration(self.info.clone());

        #[cfg(not(feature = "discovery-server-registration"))]
        let discovery_fut = futures::future::pending();

        pin!(discovery_fut);

        let subscription_fut =
            Self::run_subscription_ticks(self.config.subscription_poll_interval_ms, context);
        pin!(subscription_fut);

        let session_expiry_fut =
            Self::run_session_expiry(&self.session_manager, &self.session_notify);
        pin!(session_expiry_fut);

        let mut stop_deadline = None;
        let mut forced_abort = false;
        loop {
            let capacity_available = !self.connections.is_full();
            let conn_fut = if self.connections.is_empty() {
                if self.token.is_cancelled() {
                    break;
                }
                Either::Left(futures::future::pending::<
                    Option<Result<(Id, ()), JoinError>>,
                >())
            } else {
                Either::Right(self.connections.join_next_with_id())
            };

            let drain_timeout = match stop_deadline.filter(|_| !forced_abort) {
                Some(deadline) => Either::Left(tokio::time::sleep_until(deadline)),
                None => Either::Right(futures::future::pending::<()>()),
            };
            tokio::select! {
                biased;
                _ = self.token.cancelled(), if stop_deadline.is_none() => {
                    stop_deadline = Some(tokio::time::Instant::now()
                        .checked_add(Duration::from_millis(self.config.connection_shutdown_grace_ms))
                        .ok_or_else(|| "Connection shutdown deadline cannot be scheduled".to_owned())?);
                    self.connections.request_close_all();
                }
                _ = drain_timeout => {
                    forced_abort = true;
                    self.connections.abort_all();
                }
                conn_res = conn_fut => {
                    match conn_res {
                        Some(Ok((id, ()))) => {
                            info!(connection_id = ?id, "Connection terminated");
                        },
                        Some(Err(error)) => {
                            error!(connection_id = ?error.id(), cancelled = error.is_cancelled(),
                                panicked = error.is_panic(), "Connection task terminated abnormally");
                        },
                        None => {},
                    }
                }
                _ = &mut subscription_fut, if stop_deadline.is_none() => {}
                _ = &mut discovery_fut, if stop_deadline.is_none() => {}
                _ = &mut session_expiry_fut, if stop_deadline.is_none() => {}
                rs = listener.accept(), if stop_deadline.is_none() && capacity_available => {
                    match rs {
                        Ok((socket, addr)) => {
                            info!("Accept new connection from {addr}");
                            let info = Arc::clone(&self.info);
                            let session_manager = Arc::clone(&self.session_manager);
                            let certificate_store = Arc::clone(&self.certificate_store);
                            let node_managers = self.node_managers.clone();
                            let subscriptions = Arc::clone(&self.subscriptions);
                            let span = tracing::Span::current();
                            if let Err(error) = self.connections.spawn(move |control| async move {
                                let connector = match TcpConnector::new(socket, TransportConfig {
                                    send_buffer_size: info.config.limits.send_buffer_size,
                                    max_message_size: info.config.limits.max_message_size,
                                    max_chunk_count: info.config.limits.max_chunk_count,
                                    receive_buffer_size: info.config.limits.receive_buffer_size,
                                    hello_timeout: Duration::from_secs(info.config.tcp_config.hello_timeout as u64),
                                }, Arc::new(RwLock::new(info.initial_encoding_context()))) {
                                    Ok(connector) => connector,
                                    Err(status) => { error!(%status, "Connection frame admission failed"); return; }
                                };
                                let conn = match SessionStarter::new(connector, info, session_manager,
                                    certificate_store, node_managers, subscriptions) {
                                    Ok(conn) => conn,
                                    Err(error) => { error!(status=%error.status(), "Connection work metadata admission failed"); return; }
                                };
                                conn.run(control, |_| {}).await;
                            }.instrument(span)) {
                                error!(status=%error.status(), "Physical connection admission failed");
                            }
                        }
                        Err(error) => error!(%error, "Failed to accept client connection"),
                    }
                }
                rev_connect = self.reverse_connect_manager.wait_for_connection(), if stop_deadline.is_none() && capacity_available => {
                    debug!("Attempting reverse connection to {:?}", rev_connect.target.address);
                    let info = Arc::clone(&self.info);
                    let session_manager = Arc::clone(&self.session_manager);
                    let certificate_store = Arc::clone(&self.certificate_store);
                    let node_managers = self.node_managers.clone();
                    let subscriptions = Arc::clone(&self.subscriptions);
                    let span = tracing::Span::current();
                    if let Err(error) = self.connections.spawn(move |control| async move {
                        let rev_handle = rev_connect.handle;
                        let connector = ReverseTcpConnector::new(TransportConfig {
                            send_buffer_size: info.config.limits.send_buffer_size,
                            max_message_size: info.config.limits.max_message_size,
                            max_chunk_count: info.config.limits.max_chunk_count,
                            receive_buffer_size: info.config.limits.receive_buffer_size,
                            hello_timeout: Duration::from_secs(info.config.tcp_config.hello_timeout as u64),
                        }, Arc::new(RwLock::new(info.initial_encoding_context())),
                            rev_connect.target.address, info.application_uri.to_string(), rev_connect.target.endpoint_url);
                        let conn = match SessionStarter::new(connector, info, session_manager,
                            certificate_store, node_managers, subscriptions) {
                            Ok(conn) => conn,
                            Err(error) => {
                                rev_handle.set_result(error.status());
                                error!(status=%error.status(), "Reverse connection work admission failed");
                                return;
                            }
                        };
                        conn.run(control, |status| rev_handle.set_result(status)).await;
                    }.instrument(span)) {
                        error!(status=%error.status(), "Reverse physical connection admission failed");
                    }
                }
            }
        }

        if forced_abort {
            return Err(
                "Connection shutdown exceeded grace; remaining tasks were aborted and joined"
                    .to_owned(),
            );
        }
        Ok(())
    }

    /// Run the server. The provided `token` can be used to stop the server gracefully.
    pub async fn run(self) -> Result<(), String> {
        let addr = self.get_socket_address();

        let Some(addr) = addr else {
            error!("Cannot resolve server address, check server configuration");
            return Err("Cannot resolve server address, check server configuration".to_owned());
        };

        info!("Try to bind address at {addr}");
        let listener = match TcpListener::bind(&addr).await {
            Ok(listener) => listener,
            Err(e) => {
                error!("Failed to bind socket: {:?}", e);
                return Err(format!("Failed to bind socket: {e:?}"));
            }
        };

        self.run_with(listener).await
    }

    async fn run_subscription_ticks(interval: u64, context: &ServerContext) -> Never {
        if interval == 0 {
            futures::future::pending().await
        } else {
            let context = context.clone();
            let mut tick = tokio::time::interval(Duration::from_millis(interval));
            tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            loop {
                tick.tick().await;

                context.subscriptions.periodic_tick(&context).await;
            }
        }
    }

    async fn run_session_expiry(sessions: &RwLock<SessionManager>, notify: &Notify) -> Never {
        loop {
            let ((expiry, expired), notified) = {
                let session_lck = trace_read_lock!(sessions);
                // Make sure to create the notified future while we still hold the lock.
                (session_lck.check_session_expiry(), notify.notified())
            };
            if !expired.is_empty() {
                for id in expired {
                    let retired = { sessions.write().expire_session(&id) };
                    if let Some((session, continuations)) = retired {
                        continuations.retire();
                        drop(session);
                    }
                }
            }
            tokio::select! {
                _ = tokio::time::sleep_until(expiry.into()) => {}
                _ = notified => {}
            }
        }
    }

    /// Log information about the endpoints on this server
    fn log_endpoint_info(&self) {
        info!("OPC UA Server: {}", self.info.application_name);
        info!("Base url: {}", self.info.base_endpoint());
        info!("Supported endpoints:");
        for (id, endpoint) in &self.config.endpoints {
            let users: Vec<String> = endpoint.user_token_ids.iter().cloned().collect();
            let users = users.join(", ");
            info!("Endpoint \"{}\": {}", id, endpoint.path);
            info!("  Security Mode:    {}", endpoint.security_mode);
            info!("  Security Policy:  {}", endpoint.security_policy);
            info!("  Supported user tokens - {}", users);
        }
    }

    /// Returns the server socket address.
    fn get_socket_address(&self) -> Option<SocketAddr> {
        // Resolve this host / port to an address (or not)
        let address = format!(
            "{}:{}",
            self.config.tcp_config.host, self.config.tcp_config.port
        );
        if let Ok(mut addrs_iter) = address.to_socket_addrs() {
            addrs_iter.next()
        } else {
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ng_gateway_runtime::admission::ByteBudget;
    use opcua_core::comms::{frame_buffer::FrameBuffer, tcp_types::HelloMessage};
    use std::{
        path::PathBuf,
        time::{SystemTime, UNIX_EPOCH},
    };
    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt},
        net::TcpStream,
        time,
    };

    /// Build a unique temporary PKI path without adding test-only dependencies.
    fn temp_pki_dir(test_name: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("system clock must be after UNIX_EPOCH")
            .as_nanos();
        std::env::temp_dir().join(format!("async-opcua-server-{test_name}-{nanos}"))
    }

    #[tokio::test]
    async fn secure_endpoint_without_matching_identity_fails_before_runtime_construction(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let path = temp_pki_dir("secure-identity-required");
        let root = ByteBudget::control_bytes()?;
        let budget =
            ByteBudget::try_new(root + opcua_types::ContextOwned::DEFAULT_ALLOCATION_BYTES)?;
        let mut builder = ServerBuilder::new_anonymous("required identity", budget.clone())
            .application_uri("urn:ng:test:required-identity")
            .pki_dir(&path)
            .create_sample_keypair(false);
        builder.config_mut().endpoints.insert(
            "secure".into(),
            crate::config::ServerEndpoint::new(
                "/",
                opcua_crypto::SecurityPolicy::Basic256Sha256,
                MessageSecurityMode::SignAndEncrypt,
                &[crate::config::ANONYMOUS_USER_TOKEN_ID.to_owned()],
            ),
        );
        let built = builder.build();
        assert!(matches!(built, Err(ref error)
            if error == "Secure server endpoints require a readable matching application certificate and private key"));
        assert_eq!(budget.used_bytes(), root);
        std::fs::remove_dir_all(path)?;
        Ok(())
    }

    #[tokio::test]
    async fn run_with_preserves_configured_public_endpoint_port() {
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("test listener must bind");
        let listener_addr = listener
            .local_addr()
            .expect("listener must expose local_addr");
        let advertised_port = if listener_addr.port() == 32_762 {
            32_763
        } else {
            32_762
        };
        let advertised_host = "192.0.2.10";
        let advertised_endpoint = format!("opc.tcp://{advertised_host}:{advertised_port}/");

        let budget = {
            let root = ng_gateway_runtime::admission::ByteBudget::control_bytes()
                .expect("test root layout");
            ng_gateway_runtime::admission::ByteBudget::try_new(
                root.checked_add(opcua_types::ContextOwned::DEFAULT_ALLOCATION_BYTES)
                    .expect("test quota total"),
            )
            .expect("test budget admission")
        };
        let (server, handle) =
            ServerBuilder::new_anonymous("run_with public endpoint test", budget.clone())
                .application_uri("urn:async-opcua-server:run-with-public-endpoint-test")
                .product_uri("urn:async-opcua-server:run-with-public-endpoint-test")
                .pki_dir(temp_pki_dir("run-with-preserves-public-endpoint-port"))
                .host(advertised_host)
                .port(advertised_port)
                .discovery_urls(vec![advertised_endpoint.clone()])
                .build()
                .expect("server builder must produce a valid test server");

        assert_eq!(
            handle.info().base_endpoint(),
            advertised_endpoint.trim_end_matches('/')
        );

        assert!(ng_gateway_runtime::admission::ByteBudget::is_same_domain(
            &budget,
            &handle.info().allocation_budget
        ));
        let server_task = tokio::spawn(server.run_with(listener));

        let _stream = time::timeout(Duration::from_secs(2), TcpStream::connect(listener_addr))
            .await
            .expect("server must start accepting on the internal listener")
            .expect("client must connect to internal listener");

        assert_eq!(
            handle.info().base_endpoint(),
            advertised_endpoint.trim_end_matches('/')
        );
        assert!(handle
            .info()
            .new_endpoint_descriptions(
                advertised_endpoint.as_str(),
                &opcua_types::admission::DecodeScope::new(&budget)
            )
            .expect("endpoint admission must succeed")
            .expect("advertised endpoint must resolve")
            .iter()
            .all(|endpoint| endpoint.endpoint_url.as_ref() == advertised_endpoint));

        handle.cancel();
        time::timeout(Duration::from_secs(2), server_task)
            .await
            .expect("server must stop after cancellation")
            .expect("server task must not panic")
            .expect("server must exit cleanly");
    }

    /// An expired connection deadline drains one final error and retires the real socket owner.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn expired_connection_deadline_drains_error_before_server_stop(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let path = temp_pki_dir("expired-connection-drain");
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let address = listener.local_addr()?;
        let endpoint = format!("opc.tcp://{address}/");
        let mut builder = ServerBuilder::new_anonymous(
            "expired connection drain",
            ng_gateway_runtime::admission::ByteBudget::try_new(
                ng_gateway_runtime::admission::ByteBudget::control_bytes()
                    .expect("test root layout")
                    .checked_add(opcua_types::ContextOwned::DEFAULT_ALLOCATION_BYTES)
                    .expect("test quota total"),
            )
            .expect("server fixture root admission"),
        )
        .application_uri("urn:expired-connection-drain")
        .pki_dir(&path)
        .host("127.0.0.1")
        .port(address.port())
        .discovery_urls(vec![endpoint.clone()])
        .create_sample_keypair(false);
        builder.config_mut().tcp_config.hello_timeout = 1;
        builder.config_mut().connection_shutdown_grace_ms = 250;
        let (server, handle) = builder.build().map_err(std::io::Error::other)?;
        let budget = handle.info().allocation_budget.clone();
        let running = tokio::spawn(server.run_with(listener));
        let mut stream =
            time::timeout(Duration::from_secs(2), TcpStream::connect(address)).await??;
        let peer_budget = {
            let root = ByteBudget::control_bytes().expect("test root layout");
            ByteBudget::try_new(root.checked_add(4096).expect("test quota total"))
                .expect("test budget admission")
        };
        let hello = HelloMessage::new(&endpoint, 65536, 65536, 65536, 8);
        let frame = FrameBuffer::encode(&hello, &peer_budget)?;
        stream.write_all(frame.as_ref()).await?;
        drop(frame);
        assert_eq!(
            peer_budget.used_bytes(),
            ByteBudget::control_bytes().expect("root layout")
        );
        // HEL succeeds, then the independent peer deliberately never opens a channel.
        for expected in [b"ACK", b"ERR"] {
            let mut header = [0; 8];
            time::timeout(Duration::from_secs(2), stream.read_exact(&mut header)).await??;
            assert_eq!(&header[..3], expected);
            let size = u32::from_le_bytes(header[4..8].try_into()?) as usize;
            assert!((8..=65536).contains(&size));
            let mut body = vec![0; size - 8];
            time::timeout(Duration::from_secs(2), stream.read_exact(&mut body)).await??;
            if expected == b"ERR" {
                assert_eq!(
                    u32::from_le_bytes(body.get(..4).ok_or("missing error status")?.try_into()?),
                    opcua_types::StatusCode::BadTimeout.bits()
                );
            }
        }
        let mut byte = [0];
        assert_eq!(
            time::timeout(Duration::from_millis(500), stream.read(&mut byte)).await??,
            0,
            "final error must be followed by actual connection retirement"
        );
        drop(stream);
        handle.cancel();
        time::timeout(Duration::from_secs(2), running)
            .await??
            .map_err(std::io::Error::other)?;
        drop(handle);
        time::timeout(Duration::from_secs(2), async {
            while budget.used_bytes() != ByteBudget::control_bytes().expect("root layout") {
                tokio::task::yield_now().await;
            }
        })
        .await?;
        std::fs::remove_dir_all(path)?;
        Ok(())
    }

    /// A node-manager namespace refusal aborts construction and retires every earlier owner.
    #[tokio::test]
    async fn native_namespace_cache_factory_refusal_aborts_without_partial_server(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let path = temp_pki_dir("namespace-factory-refusal");
        let observed = Arc::new(std::sync::Mutex::new(None::<ByteBudget>));
        let observed_in = Arc::clone(&observed);
        let result = ServerBuilder::new_anonymous(
            "namespace factory refusal",
            ng_gateway_runtime::admission::ByteBudget::try_new(
                ng_gateway_runtime::admission::ByteBudget::control_bytes()
                    .expect("test root layout")
                    .checked_add(opcua_types::ContextOwned::DEFAULT_ALLOCATION_BYTES)
                    .expect("test quota total"),
            )
            .expect("server fixture root admission"),
        )
        .application_uri("urn:namespace-factory-refusal")
        .pki_dir(&path)
        .create_sample_keypair(false)
        .with_node_manager(
            move |context: crate::node_manager::ServerContext| -> opcua_types::EncodingResult<
                crate::node_manager::memory::SimpleNodeManager,
            > {
                let budget = context.info.allocation_budget.clone();
                *observed_in
                    .lock()
                    .expect("test observer must not be poisoned") = Some(budget.clone());
                let occupied = budget
                    .reserve(budget.limit() - budget.used_bytes())
                    .ok_or_else(|| {
                        opcua_types::Error::new(
                            opcua_types::StatusCode::BadInternalError,
                            "test quota fill failed",
                        )
                    })?;
                let mut map = opcua_types::namespaces::NamespaceMap::new(budget.clone());
                let result = map.add_namespace("urn:must-refuse");
                drop(occupied);
                result?;
                Err(opcua_types::Error::new(
                    opcua_types::StatusCode::BadInternalError,
                    "namespace admission incorrectly succeeded",
                ))
            },
        )
        .build();
        let error = match result {
            Ok(_) => return Err("partial server escaped a failed namespace factory".into()),
            Err(error) => error,
        };
        assert!(error.contains("BadEncodingLimitsExceeded"), "{error}");
        let budget = observed
            .lock()
            .expect("test observer must not be poisoned")
            .take()
            .ok_or("namespace factory did not run")?;
        assert_eq!(
            budget.used_bytes(),
            ByteBudget::control_bytes().expect("root layout")
        );
        if path.is_dir() {
            std::fs::remove_dir_all(path)?;
        }
        Ok(())
    }
    /// Exercise the actual server supervisor's terminal-task branch and association metadata.
    async fn observe_terminal_connection_retirement(
        panic_task: bool,
    ) -> Result<(), Box<dyn std::error::Error>> {
        let path = temp_pki_dir("terminal-connection-retirement");
        let (mut server, handle) = ServerBuilder::new_anonymous(
            "terminal connection retirement",
            ng_gateway_runtime::admission::ByteBudget::try_new(
                ng_gateway_runtime::admission::ByteBudget::control_bytes()
                    .expect("test root layout")
                    .checked_add(opcua_types::ContextOwned::DEFAULT_ALLOCATION_BYTES)
                    .expect("test quota total"),
            )
            .expect("server fixture root admission"),
        )
        .application_uri("urn:terminal-connection-retirement")
        .pki_dir(&path)
        .create_sample_keypair(false)
        .build()
        .map_err(std::io::Error::other)?;
        let budget = handle.info().allocation_budget.clone();
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let work_retired = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let lifetime = ConnectionLifetime(Arc::clone(&work_retired));
        let mut observed = None;
        if panic_task {
            server.connections.spawn(|control| {
                observed = Some(control);
                async move {
                    let _lifetime = lifetime;
                    panic!("synthetic connection task failure");
                }
            })?;
        } else {
            let id = server.connections.spawn(|control| {
                observed = Some(control);
                async move {
                    let _lifetime = lifetime;
                    futures::future::pending::<()>().await;
                }
            })?;
            assert!(server.connections.abort(id));
        }
        time::timeout(Duration::from_secs(1), async {
            while !work_retired.load(std::sync::atomic::Ordering::Acquire) {
                tokio::task::yield_now().await;
            }
        })
        .await?;
        let control = observed.ok_or("original connection control was not captured")?;
        let running = tokio::spawn(server.run_with(listener));
        let retired = time::timeout(Duration::from_millis(250), control.closed())
            .await
            .is_ok();
        handle.cancel();
        time::timeout(Duration::from_secs(2), running)
            .await??
            .map_err(std::io::Error::other)?;
        drop(control);
        drop(handle);
        time::timeout(Duration::from_secs(2), async {
            while budget.used_bytes() != ByteBudget::control_bytes().expect("root layout") {
                tokio::task::yield_now().await;
            }
        })
        .await?;
        std::fs::remove_dir_all(path)?;
        assert!(
            retired,
            "terminal connection task retained association state until the whole server stopped"
        );
        Ok(())
    }

    /// A panic must retire its exact association before the whole server stops.
    #[tokio::test]
    async fn server_retires_association_after_connection_task_panic(
    ) -> Result<(), Box<dyn std::error::Error>> {
        observe_terminal_connection_retirement(true).await
    }

    /// Task abortion has the same retirement obligation as a normal connection close.
    #[tokio::test]
    async fn server_retires_association_after_connection_task_abort(
    ) -> Result<(), Box<dyn std::error::Error>> {
        observe_terminal_connection_retirement(false).await
    }
    /// An unresponsive connection cannot block shutdown after repeated idempotent close intent.
    #[tokio::test]
    async fn server_stop_reclaims_unresponsive_connection_after_repeated_close_intent(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let path = temp_pki_dir("bounded-connection-drain");
        let mut builder = ServerBuilder::new_anonymous(
            "bounded connection drain",
            ng_gateway_runtime::admission::ByteBudget::try_new(
                ng_gateway_runtime::admission::ByteBudget::control_bytes()
                    .expect("test root layout")
                    .checked_add(opcua_types::ContextOwned::DEFAULT_ALLOCATION_BYTES)
                    .expect("test quota total"),
            )
            .expect("server fixture root admission"),
        )
        .application_uri("urn:bounded-connection-drain")
        .pki_dir(&path)
        .create_sample_keypair(false);
        builder.config_mut().connection_shutdown_grace_ms = 25;
        let (mut server, handle) = builder.build().map_err(std::io::Error::other)?;
        let budget = handle.info().allocation_budget.clone();
        let retired = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let lifetime = ConnectionLifetime(Arc::clone(&retired));
        let mut observed = None;
        server.connections.spawn(|control| {
            observed = Some(control);
            async move {
                let _lifetime = lifetime;
                futures::future::pending::<()>().await;
            }
        })?;
        let control = observed.ok_or("unresponsive connection control was not captured")?;
        for _ in 0..5 {
            control.close();
        }
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let mut running = tokio::spawn(server.run_with(listener));
        time::timeout(Duration::from_secs(2), async {
            while handle.status.state() != ServerState::Running {
                tokio::task::yield_now().await;
            }
        })
        .await?;
        let stop_started = std::time::Instant::now();
        handle.cancel();
        let completion = time::timeout(Duration::from_millis(500), &mut running).await;
        let bounded = completion.is_ok();
        let joined_before_return = retired.load(std::sync::atomic::Ordering::SeqCst);
        if !bounded {
            // RED cleanup must retire the deliberately broken owner instead of leaving a task behind.
            running.abort();
            let outcome = running.await;
            assert!(matches!(outcome, Err(error) if error.is_cancelled()));
        }
        if let Ok(result) = completion {
            let outcome = result?;
            assert!(matches!(outcome, Err(ref error) if error ==
                "Connection shutdown exceeded grace; remaining tasks were aborted and joined"));
            assert!(
                stop_started.elapsed() >= Duration::from_millis(25),
                "connection tasks were aborted before their graceful deadline"
            );
        }
        drop(control);
        drop(handle);
        time::timeout(Duration::from_secs(2), async {
            while budget.used_bytes() != ByteBudget::control_bytes().expect("root layout") {
                tokio::task::yield_now().await;
            }
        })
        .await?;
        std::fs::remove_dir_all(path)?;
        assert!(
            bounded,
            "server stop remained blocked by an unresponsive connection"
        );
        assert!(
            joined_before_return,
            "server returned before the actual connection task retired"
        );
        Ok(())
    }

    /// Observe destruction of the real pending connection future, independently of its JoinHandle.
    struct ConnectionLifetime(Arc<std::sync::atomic::AtomicBool>);

    impl Drop for ConnectionLifetime {
        fn drop(&mut self) {
            self.0.store(true, std::sync::atomic::Ordering::SeqCst);
        }
    }
    /// A deliberately partial initialization still owns a real periodic worker until joined.
    struct FailingStartupBackend {
        sampler: crate::node_manager::SyncSampler,
        shutdown_observed: Arc<std::sync::atomic::AtomicBool>,
    }

    #[async_trait::async_trait]
    impl crate::node_manager::memory::InMemoryNodeManagerImpl for FailingStartupBackend {
        async fn init(
            &self,
            _space: &mut opcua_nodes::address_space::AddressSpace,
            context: ServerContext,
        ) -> opcua_types::EncodingResult<()> {
            self.sampler
                .run(Duration::from_millis(1), Arc::clone(&context.subscriptions))?;
            Err(opcua_types::Error::new(
                opcua_types::StatusCode::BadInternalError,
                "Expected partial initialization refusal",
            ))
        }

        async fn shutdown(&self) -> opcua_types::EncodingResult<()> {
            self.sampler.shutdown().await?;
            self.shutdown_observed
                .store(true, std::sync::atomic::Ordering::SeqCst);
            Ok(())
        }

        fn name(&self) -> &str {
            "failing startup owner"
        }
        fn namespaces(
            &self,
            budget: &ng_gateway_runtime::admission::ByteBudget,
        ) -> opcua_types::EncodingResult<
            opcua_types::admission::buffer::StagedVec<
                opcua_types::admission::Decoded<crate::diagnostics::namespace::NamespaceMetadata>,
            >,
        > {
            opcua_types::admission::buffer::StagedVec::new(
                &opcua_types::admission::DecodeScope::new(budget),
                0,
            )
        }
    }

    /// Actual run_with cleanup joins every initialized producer on the original failure path.
    #[tokio::test]
    async fn server_partial_initialization_joins_real_workers_before_returning_failure(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let path = temp_pki_dir("joined-partial-initialization");
        let observed = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let backend_observed = Arc::clone(&observed);
        let (server, handle) = ServerBuilder::new_anonymous(
            "joined partial initialization",
            ng_gateway_runtime::admission::ByteBudget::try_new(
                ng_gateway_runtime::admission::ByteBudget::control_bytes()
                    .expect("test root layout")
                    .checked_add(opcua_types::ContextOwned::DEFAULT_ALLOCATION_BYTES)
                    .expect("test quota total"),
            )
            .expect("server fixture root admission"),
        )
        .application_uri("urn:joined-partial-initialization")
        .pki_dir(&path)
        .create_sample_keypair(false)
        .with_node_manager(
            crate::node_manager::memory::InMemoryNodeManagerBuilder::new(
                move |context: ServerContext,
                      _space: &mut opcua_nodes::address_space::AddressSpace| {
                    Ok(FailingStartupBackend {
                        sampler: crate::node_manager::SyncSampler::new(
                            &context.info.allocation_budget,
                        )?,
                        shutdown_observed: Arc::clone(&backend_observed),
                    })
                },
            ),
        )
        .build()
        .map_err(std::io::Error::other)?;
        let budget = handle.info().allocation_budget.clone();
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let outcome = time::timeout(Duration::from_secs(2), server.run_with(listener)).await?;
        assert!(
            outcome.is_err(),
            "partial initialization unexpectedly succeeded"
        );
        assert!(
            observed.load(std::sync::atomic::Ordering::SeqCst),
            "server returned before joining the real partially initialized manager"
        );
        drop(handle);
        assert_eq!(
            budget.used_bytes(),
            ByteBudget::control_bytes().expect("root layout"),
            "partial initialization returned while producer owners still held original credit"
        );
        std::fs::remove_dir_all(path)?;
        Ok(())
    }
}
