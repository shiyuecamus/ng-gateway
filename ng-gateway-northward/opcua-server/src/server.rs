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
    pki::CertSummary,
    protocol::validate_advertised_endpoints,
    sample_metadata::{apply_sample, ensure_metadata_node, metadata_node_id},
    write_dispatch::WriteDispatcher,
};
use base64::Engine;
use ng_gateway_sdk::{
    error::{NorthwardError, NorthwardResult},
    log::fields as log_fields,
    northward::model::PointMeta,
    sample::PointSample,
    southward::types::{AccessMode, DataType},
};
use opcua::{
    crypto::SecurityPolicy,
    nodes::NodeType,
    server::{
        address_space::{AccessLevel, AddressSpace, ObjectBuilder, VariableBuilder},
        diagnostics::NamespaceMetadata,
        node_manager::{
            memory::{InMemoryNodeManager, InMemoryNodeManagerBuilder, InMemoryNodeManagerImpl},
            RequestContext, ServerContext, WriteNode,
        },
        ServerBuilder, ANONYMOUS_USER_TOKEN_ID,
    },
    sync::RwLock,
    types::{
        AttributeId, DataTypeId, DataValue, MessageSecurityMode, NodeId, ObjectId, StatusCode,
        Variant,
    },
};
use std::{
    collections::BTreeMap,
    fs,
    net::SocketAddr,
    path::{Component, Path, PathBuf},
    sync::Arc,
    time::Instant,
};
use tokio::net::TcpListener;
use tokio_util::sync::CancellationToken;
use tracing::{info, warn, Instrument};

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
    write_dispatch: Arc<WriteDispatcher>,
    cancellation: CancellationToken,
    allow_no_security_endpoint: bool,
}

#[async_trait::async_trait]
impl InMemoryNodeManagerImpl for NgGatewayNodeManagerImpl {
    async fn init(&self, _address_space: &mut AddressSpace, _context: ServerContext) {}

    fn name(&self) -> &str {
        &self.name
    }

    fn namespaces(&self) -> Vec<NamespaceMetadata> {
        self.namespaces.clone()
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
        let received_at = Instant::now();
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
            let node_id = w.node_id.clone();
            let writable = {
                let space = address_space.read();
                matches!(space.find(&node_id), Some(NodeType::Variable(variable)) if variable.access_level().contains(AccessLevel::CURRENT_WRITE))
            };
            if !writable {
                write.set_status(StatusCode::BadNotWritable);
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
                .dispatch_write(&node_id, variant, received_at, &self.cancellation)
                .await
            {
                Ok(status) => status,
                Err(e) => {
                    warn!(node_id = %node_id, error = ?e, "Gateway write failed");
                    map_write_error(&e)
                }
            };
            write.set_status(status);

            // The command response is independent of field observations.
            // Only sample ingress may update the observed AddressSpace value.
        }

        Ok(())
    }
}

fn map_write_error(err: &NorthwardError) -> StatusCode {
    match err {
        NorthwardError::NotFound { entity } => {
            // Entity-aware mapping for better client UX.
            if entity.starts_with("action:") {
                // Point exists but no corresponding southward action -> treat as not writable.
                StatusCode::BadNotWritable
            } else if entity.starts_with("device:") {
                StatusCode::BadNotConnected
            } else {
                // node_id / point / other
                StatusCode::BadNodeIdUnknown
            }
        }
        NorthwardError::NotConnected => StatusCode::BadNotConnected,
        NorthwardError::Timeout { .. } => StatusCode::BadTimeout,
        NorthwardError::ResourceExhausted { .. } => StatusCode::BadResourceUnavailable,
        NorthwardError::ValidationFailed { reason } => {
            // We currently surface a few stable reason strings from WriteDispatcher.
            // These validation failures occur before any host admission.
            let r = reason.as_str();
            if r.contains("not writeable") {
                StatusCode::BadUserAccessDenied
            } else if r.starts_with("type mismatch") {
                StatusCode::BadTypeMismatch
            } else if r.starts_with("out of range") {
                StatusCode::BadOutOfRange
            } else {
                StatusCode::BadInvalidArgument
            }
        }
        NorthwardError::GatewayError { reason } => {
            // Best-effort classification; core may return "channel X not connected"
            let r = reason.to_lowercase();
            if r.contains("not connected") || r.contains("disconnected") {
                StatusCode::BadNotConnected
            } else if r.contains("timeout") {
                StatusCode::BadTimeout
            } else {
                StatusCode::BadInternalError
            }
        }
        _ => StatusCode::BadInternalError,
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

#[derive(Clone)]
pub struct OpcuaServerRuntime {
    handle: opcua::server::ServerHandle,
    node_manager: Arc<NgGatewayNodeManager>,
    namespace_index: u16,
    root_id: NodeId,
    metadata: ServerRuntimeMetadata,
    shutdown: CancellationToken,
    completion: Arc<tokio::sync::Mutex<ServerCompletion>>,
}

enum ServerCompletion {
    Running(tokio::task::JoinHandle<Result<(), String>>),
    Finished(Result<(), String>),
}

/// Inputs required by [`OpcuaServerRuntime::start`] to bind and bootstrap the OPC UA listener.
///
/// Grouped as a single parameter so callers can evolve the startup surface without
/// tripping readability or API limits (fewer positional arguments at callsites).
pub(crate) struct OpcuaServerRuntimeStartParams {
    /// Gateway-owned application identifier for diagnostics and tracing.
    pub(crate) app_id: i32,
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
        let t_build = Instant::now();
        let (server, handle) = {
            let builder = ServerBuilder::new()
                .application_name("NG-Gateway OPC UA Server")
                .application_uri(config.application_uri.clone())
                .product_uri(config.product_uri.clone())
                // PKI is now plugin-managed via `crate::pki`; we never let
                // async-opcua auto-generate because its SAN list is non-extensible.
                .create_sample_keypair(false)
                .certificate_path("own/cert.der")
                .private_key_path("private/private.pem")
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
                    // Ensure our namespace is registered in both type tree and address space
                    let namespace_index = {
                        let mut type_tree = context.type_tree.write();
                        type_tree
                            .namespaces_mut()
                            .add_namespace(config_for_nm.namespace_uri.as_str())
                    };
                    address_space.add_namespace(&config_for_nm.namespace_uri, namespace_index);

                    // Create the root object: Objects/NG-Gateway
                    let root_id = NodeId::new(namespace_index, "NG-Gateway");
                    let _ = ObjectBuilder::new(&root_id, "NG-Gateway", "NG-Gateway")
                        .organized_by(ObjectId::ObjectsFolder)
                        .insert(address_space);

                    NgGatewayNodeManagerImpl {
                        name: "ng-gateway".to_string(),
                        namespaces: vec![NamespaceMetadata {
                            namespace_uri: config_for_nm.namespace_uri.clone(),
                            namespace_index,
                            ..Default::default()
                        }],
                        write_dispatch: Arc::clone(&write_dispatch_for_nm),
                        cancellation: write_cancellation.clone(),
                        allow_no_security_endpoint: config_for_nm.allow_no_security_endpoint,
                    }
                },
            ))
            .token(shutdown.clone());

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

        let namespace_index = handle
            .get_namespace_index(&config.namespace_uri)
            .unwrap_or(1);
        let root_id = NodeId::new(namespace_index, "NG-Gateway");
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
        let task = tokio::spawn(server.run_with(listener).instrument(server_span));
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

        Ok(Self {
            handle,
            node_manager,
            namespace_index,
            root_id,
            metadata,
            shutdown,
            completion: Arc::new(tokio::sync::Mutex::new(ServerCompletion::Running(task))),
        })
    }

    /// Confirm listener and native connection tasks have terminated before reuse.
    pub(crate) async fn shutdown(&self) -> NorthwardResult<()> {
        self.shutdown.cancel();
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
    /// Accepts a typed `&NodeId` to avoid the `from_str` round-trip that the
    /// previous string-centric implementation paid on every materialisation.
    pub fn upsert_point_node(&self, meta: &PointMeta, node_id: &NodeId) -> Result<(), StatusCode> {
        let channel_obj = NodeId::new(
            self.namespace_index,
            format!("ch.{}", meta.channel_name.as_ref()),
        );
        let device_obj = NodeId::new(
            self.namespace_index,
            format!(
                "ch.{}.dev.{}",
                meta.channel_name.as_ref(),
                meta.device_name.as_ref()
            ),
        );

        let mut as_write = self.node_manager.address_space().write();

        // Ensure hierarchy objects exist
        if !as_write.node_exists(&self.root_id) {
            let _ = ObjectBuilder::new(&self.root_id, "NG-Gateway", "NG-Gateway")
                .organized_by(ObjectId::ObjectsFolder)
                .insert(&mut *as_write);
        }
        if !as_write.node_exists(&channel_obj) {
            let browse = meta.channel_name.as_ref();
            let _ = ObjectBuilder::new(&channel_obj, browse, browse)
                .organized_by(self.root_id.clone())
                .insert(&mut *as_write);
        }
        if !as_write.node_exists(&device_obj) {
            let browse = meta.device_name.as_ref();
            let _ = ObjectBuilder::new(&device_obj, browse, browse)
                .organized_by(channel_obj.clone())
                .insert(&mut *as_write);
        }

        // Create variable if missing
        if !as_write.node_exists(node_id) {
            let dt = map_data_type(meta.data_type);
            let access = map_access_level(meta.access_mode);
            let mut vb =
                VariableBuilder::new(node_id, meta.point_key.as_ref(), meta.point_name.as_ref())
                    .data_type(dt)
                    .value(Variant::Empty)
                    .access_level(access)
                    .user_access_level(access)
                    .organized_by(device_obj.clone());
            if let Some(desc) = meta.description.as_ref() {
                vb = vb.description(desc.as_ref());
            }
            if !vb.insert(&mut *as_write) {
                return Err(StatusCode::BadInternalError);
            }
            let Some(NodeType::Variable(variable)) = as_write.find_mut(node_id) else {
                return Err(StatusCode::BadNodeIdUnknown);
            };
            variable.set_data_value(DataValue {
                value: Some(Variant::Empty),
                status: Some(StatusCode::BadWaitingForInitialData),
                ..Default::default()
            });
        }
        ensure_metadata_node(&mut as_write, node_id)
    }

    /// Delete a previously-materialised variable node.
    pub fn remove_node(&self, node_id: &NodeId) {
        let mut as_write = self.node_manager.address_space().write();
        let _ = as_write.delete(&metadata_node_id(node_id), true);
        let _ = as_write.delete(node_id, true);
    }

    /// Commit the observed value and its complete read-only metadata together.
    pub fn set_sample(&self, node_id: &NodeId, sample: &PointSample) -> Result<(), StatusCode> {
        let applied = {
            let mut space = self.node_manager.address_space().write();
            apply_sample(&mut space, node_id, sample)?
        };
        self.handle.subscriptions().notify_data_change(
            [
                (applied.value, node_id, AttributeId::Value),
                (applied.metadata, &applied.metadata_id, AttributeId::Value),
            ]
            .into_iter(),
        );
        Ok(())
    }
}

/// Parse and bound the full trust list before a desired app revision is committed.
pub(crate) fn validate_trusted_client_certs(certs: &[String]) -> NorthwardResult<()> {
    parse_trusted_client_certs(certs)?;
    Ok(())
}

fn parse_trusted_client_certs(certs: &[String]) -> NorthwardResult<BTreeMap<String, Vec<u8>>> {
    const MAX_CERTS: usize = 64;
    const MAX_INPUT_BYTES: usize = 128 * 1024;
    const MAX_DER_BYTES: usize = 64 * 1024;
    const MAX_TOTAL_BYTES: usize = 4 * 1024 * 1024;

    let invalid = |message: String| NorthwardError::ConfigurationError { message };
    if certs.len() > MAX_CERTS {
        return Err(invalid("too many trusted client certificates".into()));
    }
    let mut pins = BTreeMap::new();
    let mut total = 0usize;
    for (index, input) in certs.iter().enumerate() {
        if input.is_empty() || input.len() > MAX_INPUT_BYTES {
            return Err(invalid(format!(
                "trusted_client_certs[{index}] size is invalid"
            )));
        }
        let cert = if input.contains("-----BEGIN CERTIFICATE-----") {
            opcua::crypto::X509::from_pem(input.as_bytes())
                .map_err(|_| invalid(format!("trusted_client_certs[{index}] is invalid PEM")))?
        } else {
            let compact: String = input.chars().filter(|ch| !ch.is_whitespace()).collect();
            let der = base64::engine::general_purpose::STANDARD
                .decode(compact)
                .map_err(|_| invalid(format!("trusted_client_certs[{index}] is invalid base64")))?;
            opcua::crypto::X509::from_der(&der)
                .map_err(|_| invalid(format!("trusted_client_certs[{index}] is invalid DER")))?
        };
        let der = cert
            .to_der()
            .map_err(|_| invalid(format!("trusted_client_certs[{index}] cannot encode DER")))?;
        if der.len() > MAX_DER_BYTES {
            return Err(invalid(format!(
                "trusted_client_certs[{index}] DER is too large"
            )));
        }
        total = total
            .checked_add(der.len())
            .ok_or_else(|| invalid("trusted client certificate total size overflow".into()))?;
        if total > MAX_TOTAL_BYTES {
            return Err(invalid(
                "trusted client certificate total size is too large".into(),
            ));
        }
        let filename = opcua::crypto::CertificateStore::cert_file_name(&cert);
        if filename.contains('\\')
            || !matches!(
                Path::new(&filename)
                    .components()
                    .collect::<Vec<_>>()
                    .as_slice(),
                [Component::Normal(_)]
            )
        {
            return Err(invalid(format!(
                "trusted_client_certs[{index}] filename is unsafe"
            )));
        }
        if let Some(previous) = pins.insert(filename, der.clone()) {
            if previous != der {
                return Err(invalid(
                    "trusted client certificate thumbprint collision".into(),
                ));
            }
        }
    }

    Ok(pins)
}

/// Replace the complete client trust list before the listener is created.
/// Removing a pin therefore revokes it on the next configured plugin instance.
pub(crate) fn materialize_trusted_client_certs(
    pki_dir: &Path,
    certs: &[String],
) -> NorthwardResult<()> {
    let pins = parse_trusted_client_certs(certs)?;
    let invalid = |message: String| NorthwardError::ConfigurationError { message };
    let rejected = pki_dir.join("rejected");
    fs::create_dir_all(&rejected)
        .map_err(|error| invalid(format!("cannot create client rejection store: {error}")))?;
    let stage = tempfile::tempdir_in(pki_dir)
        .map_err(|error| invalid(format!("cannot stage client trust list: {error}")))?;
    for (filename, der) in &pins {
        fs::write(stage.path().join(filename), der)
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
    for filename in pins.keys() {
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
    use base64::Engine as _;
    use opcua::{
        crypto::{CertificateStore, SecurityPolicy, X509Data, X509},
        server::ServerBuilder,
        types::{ApplicationDescription, ApplicationType},
    };
    use std::{fs, path::Path};

    #[test]
    fn no_security_endpoint_requires_explicit_configuration() {
        let secure = configure_security_endpoints(ServerBuilder::new(), "/", false, 1);
        assert_eq!(secure.config().endpoints.len(), 1);
        assert!(!secure.config().endpoints.contains_key("no_security"));
        assert_eq!(
            secure.config().default_endpoint.as_deref(),
            Some("basic256sha256_sign_encrypt")
        );

        let both = configure_security_endpoints(ServerBuilder::new(), "/", true, 1);
        assert_eq!(both.config().endpoints.len(), 2);
        assert!(both.config().endpoints.contains_key("no_security"));
        assert_eq!(
            both.config().default_endpoint.as_deref(),
            Some("basic256sha256_sign_encrypt")
        );
    }

    fn certificate(path: &Path, uri: &str) -> Result<X509, Box<dyn std::error::Error>> {
        let description = ApplicationDescription {
            application_uri: uri.into(),
            product_uri: uri.into(),
            application_name: uri.into(),
            application_type: ApplicationType::Client,
            ..Default::default()
        };
        let data: X509Data = (description, Some(vec!["127.0.0.1".into()])).into();
        let (_, cert, key) =
            CertificateStore::new_with_x509_data(path, false, None, None, Some(data));
        if key.is_none() {
            return Err("certificate fixture did not create a key".into());
        }
        cert.ok_or_else(|| "certificate fixture did not create a certificate".into())
    }

    #[test]
    fn replacing_client_pins_revokes_old_and_empty_configuration_clears_trust(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let pki = dir.path().join("server");
        fs::create_dir_all(pki.join("rejected"))?;
        let first = certificate(&dir.path().join("first"), "urn:client:first")?;
        let second = certificate(&dir.path().join("second"), "urn:client:second")?;
        let first_name = CertificateStore::cert_file_name(&first);
        fs::write(pki.join("rejected").join(&first_name), first.to_der()?)?;
        materialize_trusted_client_certs(
            &pki,
            &[base64::engine::general_purpose::STANDARD.encode(first.to_der()?)],
        )?;
        assert!(!pki.join("rejected").join(&first_name).exists());
        let store = CertificateStore::new(&pki);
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
            &[base64::engine::general_purpose::STANDARD.encode(second.to_der()?)],
        )?;
        let store = CertificateStore::new(&pki);
        assert!(!pki.join("trusted").join(first_name).exists());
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

        materialize_trusted_client_certs(&pki, &[])?;
        assert_eq!(fs::read_dir(pki.join("trusted"))?.count(), 0);
        assert!(CertificateStore::new(&pki)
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
