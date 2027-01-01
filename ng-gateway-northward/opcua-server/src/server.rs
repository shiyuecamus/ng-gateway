//! OPC UA server runtime facade.
//!
//! We run an in-process OPC UA server (async-opcua-server) and expose a thin
//! handle to:
//! - reconcile + (re-)generate the application instance certificate before
//!   the server reads its PKI files, with a fully operator-controlled SAN list
//!   (see [`crate::pki`])
//! - bind a TCP listener on `bind_addr` (allowed to be wildcard) while the
//!   advertised endpoint URLs (`advertised_endpoints`) come from a separate
//!   field — this is what fixes KepServer's `Bad_TcpEndpointUrlInvalid` when
//!   the historical `host = "0.0.0.0"` leaked into endpoint discovery
//! - build / update AddressSpace (Objects/NG-Gateway/{channel}/{device}/{point})
//!   with full UTF-8 (CJK preserved) `NodeId`s, no string round-trip on the
//!   hot path
//! - dispatch OPC UA Write requests to gateway southward actions

use crate::{
    config::OpcuaServerPluginConfig,
    node_cache::NodeBinding,
    pki::CertSummary,
    protocol::validate_advertised_endpoints,
    sample_metadata::{apply_sample, metadata_node, node_properties},
    write_dispatch::{WriteDispatcher, WriteTiming},
};
use ng_gateway_models::value::data_type::DataType;
use ng_gateway_runtime::{admission::ByteBudget, allocation::Buffer};
use ng_gateway_sdk::{
    delivery::DeliveryError,
    delivery_view::BorrowedPointSample,
    error::{NorthwardError, NorthwardResult},
    log::fields as log_fields,
    southward::types::AccessMode,
};
use opcua_core::sync::RwLock;
use opcua_crypto::{CertificatePinLimits, CertificatePins, SecurityPolicy};
use opcua_nodes::{
    address_space::AddressSpace, import::ImportedItem, AccessLevel, NodeInsertTarget, NodeType,
    ObjectBuilder, VariableBuilder,
};
use opcua_server::{
    diagnostics::namespace::NamespaceMetadata,
    node_manager::{
        memory::{InMemoryNodeManager, InMemoryNodeManagerBuilder, InMemoryNodeManagerImpl},
        RequestContext, ServerContext, WriteNode,
    },
    ServerBuilder, ServerHandle, ANONYMOUS_USER_TOKEN_ID,
};
use opcua_types::{
    admission::{buffer::StagedVec, DecodeScope, Decoded},
    AttributeId, DataTypeId, DataValue, EncodingResult, Error as OpcuaTypesError, LocalizedText,
    MessageSecurityMode, NodeClass, NodeId, ObjectId, ServerState, StatusCode, Variant,
};
use std::{
    fs,
    future::{poll_fn, Future},
    net::SocketAddr,
    path::{Path, PathBuf},
    pin::pin,
    sync::Arc,
    task::Poll,
    time::Instant,
};
use tokio::{
    net::TcpListener,
    sync::{
        oneshot::{self, Receiver},
        Mutex,
    },
    task::JoinHandle,
};
use tokio_util::sync::CancellationToken;
use tracing::{info, warn, Instrument};
use uuid::Uuid;

type NgGatewayNodeManager = InMemoryNodeManager<NgGatewayNodeManagerImpl>;

fn configure_security_endpoints(
    builder: ServerBuilder,
    endpoint_path: &str,
    allow_no_security: bool,
    app_id: i32,
) -> ServerBuilder {
    let user_token_ids: &[&str] = &[ANONYMOUS_USER_TOKEN_ID];
    let mut builder = builder
        .add_endpoint(
            "basic256sha256_sign_encrypt",
            (
                endpoint_path,
                SecurityPolicy::Basic256Sha256,
                MessageSecurityMode::SignAndEncrypt,
                user_token_ids,
            ),
        )
        .default_endpoint("basic256sha256_sign_encrypt");
    if allow_no_security {
        warn!(
            target: log_fields::TARGET_PLUGIN,
            source = log_fields::SOURCE_PLUGIN,
            plugin_type = "opcua-server",
            app_id,
            "OPC UA no-security endpoint is explicitly enabled"
        );
        builder = builder.add_endpoint(
            "no_security",
            (
                endpoint_path,
                SecurityPolicy::None,
                MessageSecurityMode::None,
                user_token_ids,
            ),
        );
    }
    builder
}

struct NgGatewayNodeManagerImpl {
    name: String,
    namespaces: Vec<NamespaceMetadata>,
    root_id: Decoded<NodeId>,
    write_dispatch: Arc<WriteDispatcher>,
    cancellation: CancellationToken,
    incarnation: Uuid,
    allow_no_security_endpoint: bool,
}

#[async_trait::async_trait]
impl InMemoryNodeManagerImpl for NgGatewayNodeManagerImpl {
    async fn shutdown(&self) -> EncodingResult<()> {
        // The native manager owns write admission; the host dispatcher retains its own task lifecycle.
        self.cancellation.cancel();
        Ok(())
    }

    async fn init(
        &self,
        _address_space: &mut AddressSpace,
        _context: ServerContext,
    ) -> EncodingResult<()> {
        Ok(())
    }

    fn name(&self) -> &str {
        &self.name
    }

    /// Admit complete row backing and every variable field before copying provider facts.
    fn namespaces(
        &self,
        budget: &ByteBudget,
    ) -> EncodingResult<StagedVec<Decoded<NamespaceMetadata>>> {
        let scope = DecodeScope::new(budget);
        let mut values = StagedVec::new(&scope, self.namespaces.len())?;
        values.reserve(self.namespaces.len())?;
        for value in &self.namespaces {
            values.push_with(|| Decoded::cloned(value, DecodeScope::new(budget)))?;
        }
        Ok(values)
    }

    async fn write(
        &self,
        context: &RequestContext,
        address_space: &RwLock<AddressSpace>,
        nodes_to_write: &mut [&mut WriteNode],
    ) -> Result<(), StatusCode> {
        if context.session().read().message_security_mode() == MessageSecurityMode::None
            && !self.allow_no_security_endpoint
        {
            for write in nodes_to_write.iter_mut() {
                write.set_status(StatusCode::BadSecurityModeInsufficient);
            }
            return Ok(());
        }
        let (Some(received_at), Some(deadline)) = (
            context.operation_received_at(),
            context.operation_deadline(),
        ) else {
            for write in nodes_to_write.iter_mut() {
                write.set_status(StatusCode::BadInvalidState);
            }
            return Ok(());
        };
        let timing = WriteTiming {
            received_at,
            deadline,
        };
        for write in nodes_to_write.iter_mut() {
            let w = write.value();
            // Only allow writing Value attribute
            if w.attribute_id != AttributeId::Value {
                write.set_status(StatusCode::BadNotWritable);
                continue;
            }
            if !w.index_range.is_none()
                || w.value.status.is_some()
                || w.value.source_timestamp.is_some()
                || w.value.server_timestamp.is_some()
                || w.value.source_picoseconds.is_some()
                || w.value.server_picoseconds.is_some()
            {
                write.set_status(StatusCode::BadWriteNotSupported);
                continue;
            }
            let node_id = &w.node_id;
            let rejection = {
                let space = address_space.read();
                match space.find_node(node_id) {
                    Some(NodeType::Variable(variable))
                        if variable.access_level().contains(AccessLevel::CURRENT_WRITE) =>
                    {
                        None
                    }
                    Some(_) => Some(StatusCode::BadNotWritable),
                    None => Some(StatusCode::BadNodeIdUnknown),
                }
            };
            if let Some(status) = rejection {
                write.set_status(status);
                continue;
            }

            let Some(variant) = w.value.value.as_ref() else {
                write.set_status(StatusCode::BadNothingToDo);
                continue;
            };

            // Dispatch to gateway directly with the typed `NodeId` — no
            // `to_string()` hot-path allocation; reverse-lookup uses the
            // NodeId's native `Hash + Eq`.
            let status = match self
                .write_dispatch
                .dispatch_write(
                    self.incarnation,
                    node_id,
                    variant,
                    timing,
                    &self.cancellation,
                )
                .await
            {
                Ok(status) => status,
                Err(e) => {
                    warn!(node_id = %node_id, error = ?e, "Gateway write failed");
                    e.status_code()
                }
            };
            write.set_status(status);

            // The command response is independent of field observations.
            // Only sample ingress may update the observed AddressSpace value.
        }

        Ok(())
    }
}

/// Live runtime metadata produced once during `OpcuaServerRuntime::start`.
///
/// Captured here so `OpcuaServerSession` can publish it without re-deriving
/// any protocol-specific details.
#[derive(Debug, Clone)]
pub struct ServerRuntimeMetadata {
    /// Local socket bind address (verbatim from config).
    pub bind_addr: String,
    /// Validated advertised endpoint URLs (canonicalised).
    pub advertised_endpoints: Vec<String>,
    /// Live application instance certificate summary at runtime start.
    pub cert_summary: CertSummary,
}

pub struct OpcuaServerRuntime {
    handle: ServerHandle,
    node_manager: Arc<NgGatewayNodeManager>,
    namespace_index: u16,
    incarnation: Uuid,
    metadata: ServerRuntimeMetadata,
    shutdown: CancellationToken,
    started: Option<Receiver<()>>,
    completion: Mutex<ServerCompletion>,
}

enum ServerCompletion {
    Running(JoinHandle<Result<(), String>>),
    Finished(Result<(), String>),
}

/// Inputs required by [`OpcuaServerRuntime::start`] to bind and bootstrap the OPC UA listener.
///
/// Grouped as a single parameter so callers can evolve the startup surface without
/// tripping readability or API limits (fewer positional arguments at callsites).
pub(crate) struct OpcuaServerRuntimeStartParams {
    /// Gateway-owned application identifier for diagnostics and tracing.
    pub(crate) app_id: i32,
    /// Identity of this actual native listener and model, passed by value.
    pub(crate) incarnation: Uuid,
    /// Original connector allocation domain, shared with PKI and all listener attempts.
    pub(crate) allocation_budget: ByteBudget,
    /// Canonical plugin configuration snapshot (immutable for the lifetime of the runtime).
    pub(crate) config: Arc<OpcuaServerPluginConfig>,
    /// Dispatcher that bridges OPC UA writes into gateway southward actions.
    pub(crate) write_dispatch: Arc<WriteDispatcher>,
    /// Fingerprint/metadata for the reconciled server certificate on disk.
    pub(crate) cert_summary: Arc<CertSummary>,
    /// Root directory housing server PKI material (trusted issuers/client certs).
    pub(crate) pki_dir: PathBuf,
    /// Cooperative shutdown signal propagated from the supervised northward lifecycle.
    pub(crate) shutdown: CancellationToken,
}

impl OpcuaServerRuntime {
    pub fn namespace_index(&self) -> u16 {
        self.namespace_index
    }

    pub fn metadata(&self) -> &ServerRuntimeMetadata {
        &self.metadata
    }

    /// Build, bind and spawn the OPC UA server task.
    ///
    /// # Lifecycle ownership
    /// PKI bootstrap (reconcile / generate / load / summary) **lives at
    /// connector scope**, not here. By the time this is called, the
    /// connector has already produced a valid `cert_summary` referring to
    /// the on-disk artefacts under `pki_dir`. This function therefore only
    /// performs cheap, deterministic work: validating endpoints, parsing
    /// the bind socket, materialising trusted client certs, building and
    /// binding the server. That keeps the connect-timeout budget tight even on
    /// weak hardware / debug builds where RSA keypair generation would
    /// otherwise dominate.
    pub async fn start(params: OpcuaServerRuntimeStartParams) -> NorthwardResult<Self> {
        let OpcuaServerRuntimeStartParams {
            app_id,
            incarnation,
            allocation_budget,
            config,
            write_dispatch,
            cert_summary,
            pki_dir,
            shutdown,
        } = params;

        let t0 = Instant::now();

        // Validate advertised endpoints up-front — cheaper to fail here than
        // halfway through PKI generation.
        let advertised = validate_advertised_endpoints(&config.advertised_endpoints)?;
        let primary = advertised[0].clone();

        // Parse bind address eagerly. Wildcards are explicitly allowed; the
        // advertised hostname is decoupled from this socket address.
        let bind_socket: SocketAddr =
            config
                .bind_addr
                .parse()
                .map_err(|e| NorthwardError::ConfigurationError {
                    message: format!(
                        "invalid bind_addr '{}': {e}; expected host:port (e.g. 0.0.0.0:4840)",
                        config.bind_addr
                    ),
                })?;

        // Root span for the whole runtime start sequence.
        //
        // IMPORTANT:
        // Some third-party crates may `tokio::spawn` during builder/setup phase
        // (e.g. inside `ServerBuilder.build()`), so we must enter this span
        // before any such calls to ensure `app_id` is inherited reliably.
        let runtime_span = tracing::info_span!(
            target: log_fields::TARGET_PLUGIN,
            "opcua-server-runtime",
            source = log_fields::SOURCE_PLUGIN,
            plugin_type = "opcua-server",
            app_id = i64::from(app_id)
        );
        let build_span_guard = runtime_span.enter();

        info!(
            target: log_fields::TARGET_PLUGIN,
            source = log_fields::SOURCE_PLUGIN,
            plugin_type = "opcua-server",
            app_id = app_id,
            bind_addr = %config.bind_addr,
            advertised_count = advertised.len(),
            primary_advertised = %primary.canonical(),
            namespace_uri = %config.namespace_uri,
            pki_dir = %pki_dir.display(),
            cert_thumbprint = %cert_summary.thumbprint_hex,
            "opcua-server runtime: building server"
        );

        // ---- Server build -------------------------------------------------
        let endpoint_path = primary.path.as_str();
        let config_for_nm = Arc::clone(&config);
        let write_dispatch_for_nm = Arc::clone(&write_dispatch);
        let write_cancellation = shutdown.child_token();
        // Revocation still closes write admission immediately. Cancel native
        // samplers only after the listener has finished starting them.
        let listener_stop = CancellationToken::new();
        let t_build = Instant::now();
        let (server, handle) = {
            let builder = ServerBuilder::new(allocation_budget.clone())
                .application_name("NG-Gateway OPC UA Server")
                .application_uri(config.application_uri.clone())
                .product_uri(config.product_uri.clone())
                // PKI is now plugin-managed via `crate::pki`; we never let
                // async-opcua auto-generate because its SAN list is non-extensible.
                .create_sample_keypair(false)
                .certificate_path("own/cert.der")
                .private_key_path("private/private.pem")
                .expected_certificate_sha256(cert_summary.sha256)
                .pki_dir(pki_dir.clone())
                .trust_client_certs(false)
                // `host()` and `port()` here only feed the advertised endpoint
                // URL composer in `info::base_endpoint()`; the actual TCP bind is
                // controlled by `Server::run_with(listener)` below.
                .host(primary.host.clone())
                .port(primary.port)
                .discovery_urls(config.advertised_endpoints.clone());
            let builder = configure_security_endpoints(
                builder,
                endpoint_path,
                config.allow_no_security_endpoint,
                app_id,
            )
            .with_node_manager(InMemoryNodeManagerBuilder::new(
                move |context: ServerContext, address_space: &mut AddressSpace| {
                    let indexes = address_space.register_namespaces(
                        &[config_for_nm.namespace_uri.as_str()],
                        context.type_tree.write().namespaces_mut(),
                    )?;
                    let namespace_index = *indexes.first().ok_or_else(|| {
                        OpcuaTypesError::new(
                            StatusCode::BadInternalError,
                            "Native namespace registration returned no index",
                        )
                    })?;
                    let budget = address_space.allocation_budget().clone();
                    let root_id = Decoded::<NodeId>::try_from((
                        namespace_index,
                        format_args!("NG-Gateway"),
                        DecodeScope::new(&budget),
                    ))?;
                    let root = node_properties(
                        &budget,
                        root_id.as_ref(),
                        NodeClass::Object,
                        "NG-Gateway",
                        "NG-Gateway",
                    )
                    .and_then(|properties| ObjectBuilder::new(properties, 1))?
                    .organized_by(&ObjectId::ObjectsFolder.into())?;
                    if !address_space.insert(root.try_into()?)? {
                        return Err(OpcuaTypesError::new(
                            StatusCode::BadNodeIdExists,
                            "Native root object already exists",
                        ));
                    }

                    Ok(NgGatewayNodeManagerImpl {
                        name: "ng-gateway".to_string(),
                        namespaces: vec![NamespaceMetadata {
                            namespace_uri: config_for_nm.namespace_uri.clone(),
                            namespace_index,
                            ..Default::default()
                        }],
                        root_id,
                        write_dispatch: Arc::clone(&write_dispatch_for_nm),
                        cancellation: write_cancellation.clone(),
                        incarnation,
                        allow_no_security_endpoint: config_for_nm.allow_no_security_endpoint,
                    })
                },
            ))
            .token(listener_stop.clone());

            // IMPORTANT:
            // `async-opcua-server` uses `tokio::spawn` in a few sync helpers
            // (e.g. SyncSampler), so we must ensure we are inside *our* Tokio
            // runtime context here.
            builder
                .build()
                .map_err(|e| NorthwardError::GatewayError { reason: e })?
        };
        info!(
            target: log_fields::TARGET_PLUGIN,
            source = log_fields::SOURCE_PLUGIN,
            plugin_type = "opcua-server",
            app_id = app_id,
            build_ms = t_build.elapsed().as_millis() as u64,
            "opcua-server runtime: ServerBuilder.build completed"
        );

        // Find our node manager
        let node_manager = handle
            .node_managers()
            .get_of_type::<NgGatewayNodeManager>()
            .ok_or(NorthwardError::GatewayError {
                reason: "failed to locate NG-Gateway node manager".to_string(),
            })?;

        let namespace_index = node_manager.inner().root_id.namespace;
        drop(build_span_guard);

        // ---- Bind dedicated listener (decoupled from advertised hostname) -
        let t_bind = Instant::now();
        let listener =
            TcpListener::bind(bind_socket)
                .await
                .map_err(|e| NorthwardError::GatewayError {
                    reason: format!("failed to bind {bind_socket}: {e}"),
                })?;
        info!(
            target: log_fields::TARGET_PLUGIN,
            source = log_fields::SOURCE_PLUGIN,
            plugin_type = "opcua-server",
            app_id = app_id,
            bind_addr = %bind_socket,
            bind_ms = t_bind.elapsed().as_millis() as u64,
            "opcua-server runtime: TCP listener bound"
        );

        // Run server in background using OUR listener so the bind address can
        // be a wildcard (multi-NIC / Docker) without polluting the endpoint URL.
        let server_span = tracing::info_span!(
            target: log_fields::TARGET_PLUGIN,
            "opcua-server-run",
            source = log_fields::SOURCE_PLUGIN,
            plugin_type = "opcua-server",
            app_id = i64::from(app_id)
        );
        if shutdown.is_cancelled() {
            return Err(NorthwardError::NotConnected);
        }
        let stop = shutdown.clone();
        let status = handle.status.clone();
        let (ready, started) = oneshot::channel();
        let task = tokio::spawn(
            async move {
                let mut serving = pin!(server.run_with(listener));
                // Only the listener advances the native status to Running.
                // Observe it on the same poll, without a clock-based delay
                // or a second task competing for ownership of the server.
                let early = poll_fn(|cx| match serving.as_mut().poll(cx) {
                    Poll::Ready(result) => Poll::Ready(Some(result)),
                    Poll::Pending if status.state() == ServerState::Running => Poll::Ready(None),
                    Poll::Pending => Poll::Pending,
                })
                .await;
                if let Some(result) = early {
                    return result;
                }
                if ready.send(()).is_err() {
                    listener_stop.cancel();
                }
                tokio::select! {
                    result = &mut serving => result,
                    _ = stop.cancelled() => {
                        listener_stop.cancel();
                        serving.await
                    }
                }
            }
            .instrument(server_span),
        );
        info!(
            target: log_fields::TARGET_PLUGIN,
            source = log_fields::SOURCE_PLUGIN,
            plugin_type = "opcua-server",
            app_id = app_id,
            namespace_index = namespace_index,
            total_start_ms = t0.elapsed().as_millis() as u64,
            "opcua-server runtime: server task spawned"
        );

        let metadata = ServerRuntimeMetadata {
            bind_addr: config.bind_addr.clone(),
            advertised_endpoints: advertised.iter().map(|e| e.canonical()).collect(),
            // Reuse the connector-owned summary so all attempts/sessions
            // observe a stable, single source of truth for the live cert.
            cert_summary: cert_summary.as_ref().clone(),
        };

        // Return the listener owner before the next await. Initialization
        // and shutdown both retain the very same join even if a waiter exits.
        Ok(Self {
            handle,
            node_manager,
            namespace_index,
            incarnation,
            metadata,
            shutdown,
            started: Some(started),
            completion: Mutex::new(ServerCompletion::Running(task)),
        })
    }

    /// Initialization belongs to the already supervised session. The owner
    /// joins any early failure through its normal shutdown path.
    pub(crate) async fn wait_running(&mut self) -> NorthwardResult<()> {
        let started = self.started.take().ok_or(NorthwardError::NotConnected)?;
        if started.await.is_err() || self.shutdown.is_cancelled() {
            return Err(NorthwardError::NotConnected);
        }
        Ok(())
    }

    /// Identity of the actual listener/model whose callbacks this runtime owns.
    pub fn incarnation(&self) -> Uuid {
        self.incarnation
    }

    /// Confirm listener and native connection tasks have terminated before reuse.
    pub(crate) async fn shutdown(&self) -> NorthwardResult<()> {
        self.shutdown.cancel();
        self.terminated().await
    }

    /// Observe early listener exit without asking the native server to stop.
    /// Cancellation of this waiter leaves the join handle with its sole owner.
    pub(crate) async fn terminated(&self) -> NorthwardResult<()> {
        let mut completion = self.completion.lock().await;
        if let ServerCompletion::Running(task) = &mut *completion {
            let outcome = task
                .await
                .map_err(|error| format!("OPC UA server owner failed: {error}"))
                .and_then(|result| result);
            *completion = ServerCompletion::Finished(outcome);
        }
        match &*completion {
            ServerCompletion::Finished(Ok(())) => Ok(()),
            ServerCompletion::Finished(Err(reason)) => Err(NorthwardError::ShutdownIncomplete {
                reason: reason.clone(),
            }),
            ServerCompletion::Running(_) => Err(NorthwardError::ShutdownIncomplete {
                reason: "OPC UA server owner still running".into(),
            }),
        }
    }

    /// Create / update a `Variable` node for a given point.
    ///
    /// Both point and property identities belong to one admitted binding.
    pub fn upsert_point_node(
        &self,
        binding: &NodeBinding,
        previous: Option<&NodeBinding>,
    ) -> EncodingResult<()> {
        let meta = &binding.meta;
        let node_id = binding.node_id.as_ref();
        let metadata_id = &binding.metadata_id;
        let old = previous.map(|entry| entry.node_id.as_ref());
        let mut space = self.node_manager.address_space().write();
        if let Some(previous) = previous.filter(|old| {
            old.node_id.as_ref() == node_id
                && old.meta.access_mode != AccessMode::Write
                && meta.access_mode != AccessMode::Write
        }) {
            let mut access_only = previous.meta.clone();
            access_only.access_mode = meta.access_mode;
            if access_only == *meta
                && matches!(
                    space.find_node(metadata_id.as_ref()),
                    Some(NodeType::Variable(_))
                )
            {
                if let Some(NodeType::Variable(variable)) = space.find_node_mut(node_id) {
                    let level = map_access_level(meta.access_mode);
                    variable.set_access_level(level);
                    variable.set_user_access_level(level);
                    return Ok(());
                }
            }
        }
        let budget = space.allocation_budget().clone();
        let channel = Decoded::<NodeId>::try_from((
            self.namespace_index,
            format_args!("ch.{}", meta.channel_name.as_ref()),
            DecodeScope::new(&budget),
        ))?;
        let device = Decoded::<NodeId>::try_from((
            self.namespace_index,
            format_args!(
                "ch.{}.dev.{}",
                meta.channel_name.as_ref(),
                meta.device_name.as_ref()
            ),
            DecodeScope::new(&budget),
        ))?;
        let mut ready = StagedVec::<ImportedItem>::new(&DecodeScope::new(&budget), 5)?;
        let objects = NodeId::from(ObjectId::ObjectsFolder);
        for (id, name, parent) in [
            (
                self.node_manager.inner().root_id.as_ref(),
                "NG-Gateway",
                &objects,
            ),
            (
                channel.as_ref(),
                meta.channel_name.as_ref(),
                self.node_manager.inner().root_id.as_ref(),
            ),
            (device.as_ref(), meta.device_name.as_ref(), channel.as_ref()),
        ] {
            if !space.node_exists(id) {
                ready.push_with(|| {
                    node_properties(&budget, id, NodeClass::Object, name, name)
                        .and_then(|properties| ObjectBuilder::new(properties, 1))?
                        .organized_by(parent)?
                        .try_into()
                })?;
            }
        }
        {
            ready.push_with(|| {
                let mut builder = node_properties(
                    &budget,
                    node_id,
                    NodeClass::Variable,
                    meta.point_key.as_ref(),
                    meta.point_name.as_ref(),
                )
                .and_then(|properties| VariableBuilder::new(properties, 1))?
                .data_type(
                    DecodeScope::new(&budget)
                        .finish(map_data_type(meta.logical_data_type()).into()),
                )?
                .data_value(DecodeScope::new(&budget).finish(DataValue {
                    value: Some(Variant::Empty),
                    status: Some(StatusCode::BadWaitingForInitialData),
                    ..Default::default()
                }))?
                .access_level(map_access_level(meta.access_mode))
                .user_access_level(map_access_level(meta.access_mode))
                .organized_by(device.as_ref())?;
                if let Some(description) = meta.description.as_ref() {
                    builder = builder.description(Decoded::<LocalizedText>::try_from((
                        "",
                        description.as_ref(),
                        DecodeScope::new(&budget),
                    ))?)?;
                }
                builder.try_into()
            })?;
        }
        ready.push_with(|| metadata_node(node_id, metadata_id.as_ref(), &budget))?;
        space.upsert_batch(ready)?;
        if let Some(old) = old.filter(|old| *old != node_id) {
            let _ = space.delete_property(old, old.namespace, "SampleMetadata");
            let _ = space.delete(old, true);
        }
        Ok(())
    }

    /// Delete a previously-materialised variable node.
    pub fn remove_node(&self, node_id: &NodeId) {
        let mut as_write = self.node_manager.address_space().write();
        let _ = as_write.delete_property(node_id, node_id.namespace, "SampleMetadata");
        let _ = as_write.delete(node_id, true);
    }

    /// Commit value/metadata pairs under one address-space lock, then hand
    /// notifications to the native subscription manager in original order.
    /// Any applied prefix prevents a retry of the whole input.
    pub(super) fn apply_samples<'row, 'payload: 'row>(
        &self,
        rows: impl Clone + Iterator<Item = (&'row NodeBinding, &'row BorrowedPointSample<'payload>)>,
        budget: &ByteBudget,
        deadline: Instant,
    ) -> Result<(), DeliveryError> {
        let mut applied = Buffer::try_with_capacity(budget, rows.clone().count())
            .map_err(|error| DeliveryError::ReceivingCapacity { kind: error.kind() })?;
        let mut failure = None;
        {
            let mut space = self.node_manager.address_space().write();
            for (binding, sample) in rows.clone() {
                if Instant::now() >= deadline {
                    failure = Some(DeliveryError::TimedOut);
                    break;
                }
                match apply_sample(
                    &mut space,
                    binding.node_id.as_ref(),
                    binding.metadata_id.as_ref(),
                    sample,
                ) {
                    Ok(value) => applied
                        .try_push_with(|| value)
                        .map_err(|_| DeliveryError::OutcomeUnknown)?,
                    Err(error) => {
                        failure = Some(DeliveryError::Transient(
                            StatusCode::from(error).to_string(),
                        ));
                        break;
                    }
                }
            }
        }
        if applied.is_empty() {
            return match failure {
                Some(error) => Err(error),
                None => Ok(()),
            };
        }
        let subscriptions = self.handle.subscriptions();
        let mut notifications = subscriptions
            .notification_batch(applied.len() * 2)
            .map_err(|_| DeliveryError::OutcomeUnknown)?;
        for (sample, (binding, _)) in applied.into_iter().zip(rows) {
            notifications
                .data(binding.node_id.as_ref(), AttributeId::Value, sample.value)
                .map_err(|_| DeliveryError::OutcomeUnknown)?;
            notifications
                .data(
                    binding.metadata_id.as_ref(),
                    AttributeId::Value,
                    sample.metadata,
                )
                .map_err(|_| DeliveryError::OutcomeUnknown)?;
        }
        notifications
            .commit()
            .and_then(|outcome| outcome.ensure_success())
            .map_err(|_| DeliveryError::OutcomeUnknown)?;
        if failure.is_some() {
            Err(DeliveryError::OutcomeUnknown)
        } else {
            Ok(())
        }
    }
}

/// Parse and bound the full trust list before a desired app revision is committed.
pub(crate) fn validate_trusted_client_certs(certs: &mut [String]) -> NorthwardResult<()> {
    CertificatePins::normalize(
        certs,
        CertificatePinLimits {
            certificates: 64,
            total_bytes: 4 * 1024 * 1024,
        },
    )
    .map_err(|error| NorthwardError::ConfigurationError {
        message: format!("trusted client certificates: {error}"),
    })
}

/// Replace the complete client trust list before the listener is created.
/// Removing a pin therefore revokes it on the next configured plugin instance.
pub(crate) fn materialize_trusted_client_certs(
    pki_dir: &Path,
    certs: &[String],
    budget: &ByteBudget,
) -> NorthwardResult<()> {
    let pins = CertificatePins::parse(
        certs,
        CertificatePinLimits {
            certificates: 64,
            total_bytes: 4 * 1024 * 1024,
        },
        DecodeScope::new(budget),
    )
    .map_err(|error| NorthwardError::ConfigurationError {
        message: format!("trusted client certificates: {error}"),
    })?;
    let invalid = |message: String| NorthwardError::ConfigurationError { message };
    let rejected = pki_dir.join("rejected");
    fs::create_dir_all(&rejected)
        .map_err(|error| invalid(format!("cannot create client rejection store: {error}")))?;
    let stage = tempfile::tempdir_in(pki_dir)
        .map_err(|error| invalid(format!("cannot stage client trust list: {error}")))?;
    for (filename, certificate) in pins.iter() {
        fs::write(stage.path().join(filename), certificate.as_der())
            .map_err(|error| invalid(format!("cannot stage client certificate pin: {error}")))?;
    }

    let trusted = pki_dir.join("trusted");
    if let Ok(metadata) = fs::symlink_metadata(&trusted) {
        if !metadata.is_dir() || metadata.file_type().is_symlink() {
            return Err(invalid(
                "client trust store is not a regular directory".into(),
            ));
        }
    }
    for (filename, _) in pins.iter() {
        let old_rejection = rejected.join(filename);
        if old_rejection.exists() {
            fs::remove_file(&old_rejection)
                .map_err(|error| invalid(format!("cannot clear client rejection: {error}")))?;
        }
    }

    let backup = if trusted.exists() {
        let backup = tempfile::tempdir_in(pki_dir).map_err(|error| {
            invalid(format!("cannot stage previous client trust list: {error}"))
        })?;
        fs::remove_dir(backup.path())
            .map_err(|error| invalid(format!("cannot prepare client trust backup: {error}")))?;
        fs::rename(&trusted, backup.path())
            .map_err(|error| invalid(format!("cannot move previous client trust list: {error}")))?;
        Some(backup)
    } else {
        None
    };
    if let Err(error) = fs::rename(stage.path(), &trusted) {
        if let Some(ref backup) = backup {
            fs::rename(backup.path(), &trusted).map_err(|restore_error| {
                invalid(format!(
                    "client trust replacement failed: {error}; restoration failed: {restore_error}"
                ))
            })?;
        }
        return Err(invalid(format!("client trust replacement failed: {error}")));
    }
    if let Some(backup) = backup {
        backup.close().map_err(|error| {
            invalid(format!("cannot remove previous client trust list: {error}"))
        })?;
    }
    Ok(())
}

fn map_access_level(mode: AccessMode) -> AccessLevel {
    match mode {
        AccessMode::Read => AccessLevel::CURRENT_READ,
        AccessMode::Write => AccessLevel::CURRENT_WRITE,
        AccessMode::ReadWrite => AccessLevel::CURRENT_READ | AccessLevel::CURRENT_WRITE,
    }
}

fn map_data_type(dt: DataType) -> DataTypeId {
    match dt {
        DataType::Boolean => DataTypeId::Boolean,
        DataType::Int8 => DataTypeId::SByte,
        DataType::UInt8 => DataTypeId::Byte,
        DataType::Int16 => DataTypeId::Int16,
        DataType::UInt16 => DataTypeId::UInt16,
        DataType::Int32 => DataTypeId::Int32,
        DataType::UInt32 => DataTypeId::UInt32,
        DataType::Int64 => DataTypeId::Int64,
        DataType::Int128 => DataTypeId::String,
        DataType::UInt64 => DataTypeId::UInt64,
        DataType::Float32 => DataTypeId::Float,
        DataType::Float64 => DataTypeId::Double,
        DataType::String => DataTypeId::String,
        DataType::Binary => DataTypeId::ByteString,
        DataType::Timestamp => DataTypeId::DateTime,
    }
}

#[cfg(test)]
mod trust_tests {
    use super::{configure_security_endpoints, materialize_trusted_client_certs};
    use base64::{engine::general_purpose, Engine as _};
    use ng_gateway_runtime::admission::ByteBudget;
    use opcua_crypto::{CertificateStore, SecurityPolicy, X509Data, X509};
    use opcua_server::ServerBuilder;
    use opcua_types::{ApplicationDescription, ApplicationType, ContextOwned};
    use sha2::{Digest, Sha256};
    use std::{error::Error as StdError, fs, path::Path};

    #[test]
    fn no_security_endpoint_requires_explicit_configuration() {
        let secure = configure_security_endpoints(
            ServerBuilder::new(
                ByteBudget::try_new(
                    ByteBudget::control_bytes()
                        .expect("test root layout")
                        .checked_add(ContextOwned::DEFAULT_ALLOCATION_BYTES)
                        .expect("test quota total"),
                )
                .expect("server fixture root admission"),
            ),
            "/",
            false,
            1,
        );
        assert_eq!(secure.config().endpoints.len(), 1);
        assert!(!secure.config().endpoints.contains_key("no_security"));
        assert_eq!(
            secure.config().default_endpoint.as_deref(),
            Some("basic256sha256_sign_encrypt")
        );

        let both = configure_security_endpoints(
            ServerBuilder::new(
                ByteBudget::try_new(
                    ByteBudget::control_bytes()
                        .expect("test root layout")
                        .checked_add(ContextOwned::DEFAULT_ALLOCATION_BYTES)
                        .expect("test quota total"),
                )
                .expect("server fixture root admission"),
            ),
            "/",
            true,
            1,
        );
        assert_eq!(both.config().endpoints.len(), 2);
        assert!(both.config().endpoints.contains_key("no_security"));
        assert_eq!(
            both.config().default_endpoint.as_deref(),
            Some("basic256sha256_sign_encrypt")
        );
    }

    fn certificate(path: &Path, uri: &str, budget: &ByteBudget) -> Result<X509, Box<dyn StdError>> {
        let description = ApplicationDescription {
            application_uri: uri.into(),
            product_uri: uri.into(),
            application_name: uri.into(),
            application_type: ApplicationType::Client,
            ..Default::default()
        };
        let data: X509Data = (description, Some(vec!["127.0.0.1".into()])).into();
        let (_, cert, key) = CertificateStore::new_with_x509_data(
            path,
            false,
            None,
            None,
            Some(data),
            budget.clone(),
        );
        if key.is_none() {
            return Err("certificate fixture did not create a key".into());
        }
        cert.ok_or_else(|| "certificate fixture did not create a certificate".into())
    }

    #[test]
    fn replaced_matching_pair_is_refused_against_prepared_identity_before_runtime(
    ) -> Result<(), Box<dyn StdError>> {
        let original = tempfile::tempdir()?;
        let replacement = tempfile::tempdir()?;
        let budget = ByteBudget::try_new(
            ByteBudget::control_bytes()? + ContextOwned::DEFAULT_ALLOCATION_BYTES,
        )?;
        let uri = "urn:ng:test:prepared-server-identity";
        let first = certificate(original.path(), uri, &budget)?;
        let second = certificate(replacement.path(), uri, &budget)?;
        let expected: [u8; 32] = Sha256::digest(first.as_der()).into();
        assert!(first.matches_sha256(expected));
        assert!(!second.matches_sha256(expected));
        for name in ["own/cert.der", "private/private.pem"] {
            fs::copy(replacement.path().join(name), original.path().join(name))?;
        }
        let public_before = fs::read(original.path().join("own/cert.der"))?;
        let key_time = fs::metadata(original.path().join("private/private.pem"))?.modified()?;
        let baseline = budget.used_bytes();
        let builder = configure_security_endpoints(
            ServerBuilder::new(budget.clone())
                .application_name("Prepared server identity")
                .application_uri(uri)
                .product_uri(uri)
                .discovery_urls(vec!["/".to_owned()])
                .pki_dir(original.path())
                .create_sample_keypair(false)
                .expected_certificate_sha256(expected),
            "/",
            false,
            1,
        );
        let error = builder
            .build()
            .err()
            .ok_or("replacement identity unexpectedly reached runtime construction")?;
        assert_eq!(
            error,
            "Application certificate changed after identity preparation"
        );
        assert_eq!(budget.used_bytes(), baseline);
        assert_eq!(
            fs::read(original.path().join("own/cert.der"))?,
            public_before
        );
        assert_eq!(
            fs::metadata(original.path().join("private/private.pem"))?.modified()?,
            key_time
        );
        Ok(())
    }

    #[test]
    fn replacing_client_pins_revokes_old_and_empty_configuration_clears_trust(
    ) -> Result<(), Box<dyn StdError>> {
        let dir = tempfile::tempdir()?;
        let budget = {
            let root = ByteBudget::control_bytes().expect("test root layout");
            ByteBudget::try_new(
                root.checked_add(ContextOwned::DEFAULT_ALLOCATION_BYTES)
                    .expect("test quota total"),
            )
            .expect("test budget admission")
        };
        let pki = dir.path().join("server");
        fs::create_dir_all(pki.join("rejected"))?;
        let first = certificate(&dir.path().join("first"), "urn:client:first", &budget)?;
        let second = certificate(&dir.path().join("second"), "urn:client:second", &budget)?;
        let first_name = CertificateStore::cert_file_name(&first)?;
        fs::write(
            pki.join("rejected").join(first_name.as_str()),
            first.as_der(),
        )?;
        materialize_trusted_client_certs(
            &pki,
            &[general_purpose::STANDARD.encode(first.as_der())],
            &budget,
        )?;
        assert!(!pki.join("rejected").join(first_name.as_str()).exists());
        let store = CertificateStore::new(&pki, budget.clone());
        store.validate_application_instance_cert(
            &first,
            SecurityPolicy::Basic256Sha256,
            None,
            Some("urn:client:first"),
        )?;
        assert!(store
            .validate_application_instance_cert(
                &second,
                SecurityPolicy::Basic256Sha256,
                None,
                Some("urn:client:second"),
            )
            .is_err());

        materialize_trusted_client_certs(
            &pki,
            &[general_purpose::STANDARD.encode(second.as_der())],
            &budget,
        )?;
        let store = CertificateStore::new(&pki, budget.clone());
        assert!(!pki.join("trusted").join(first_name.as_str()).exists());
        assert!(store
            .validate_application_instance_cert(
                &first,
                SecurityPolicy::Basic256Sha256,
                None,
                Some("urn:client:first"),
            )
            .is_err());
        store.validate_application_instance_cert(
            &second,
            SecurityPolicy::Basic256Sha256,
            None,
            Some("urn:client:second"),
        )?;

        materialize_trusted_client_certs(&pki, &[], &budget)?;
        assert_eq!(fs::read_dir(pki.join("trusted"))?.count(), 0);
        assert!(CertificateStore::new(&pki, budget.clone())
            .validate_application_instance_cert(
                &second,
                SecurityPolicy::Basic256Sha256,
                None,
                Some("urn:client:second"),
            )
            .is_err());
        Ok(())
    }
}
