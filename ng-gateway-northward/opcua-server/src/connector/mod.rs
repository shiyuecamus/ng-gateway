//! OPC UA Server supervised connector.
//!
//! # Lifecycle ownership
//! The connector owns long-lived, cross-attempt resources:
//! - `NodeCache` — admits variable backing across attempts while each live
//!   binding is fenced by its actual server incarnation. Offline snapshots
//!   never present an old AddressSpace as a running model.
//! - `RuntimePublisher` — control-plane channel exposed to the inspector. Each
//!   attempt's session republishes its live runtime metadata via a RAII guard
//!   (see `crate::publication`).
//! - `OpcuaServerInspector` — handles `inspector:boot` capability calls.
//! - **Cert-expiry monitor** — spawned during construction and joined during
//!   connector shutdown.
//!
//! # Why not let the session own the inspector?
//! Inspector calls must succeed in any phase (pre-connect, connecting,
//! reconnecting, failed). Hosting the inspector at connector level makes its
//! availability orthogonal to session liveness; the inspector simply reports
//! whether a publication is live.
//!
//! # Async runtime semantics
//! `Connector::new` is now asynchronous and is polled on the plugin's own
//! `NG_RUNTIME` (the SDK FFI wrapper guarantees this hop). This unlocks
//! three correctness improvements over the previous design:
//!
//! 1.  **Bounded PKI bootstrap on the plugin runtime** —
//!     `pki::prepare_for_runtime` may take O(seconds) on a fresh app
//!     because of RSA-2048 keygen. A semaphore bounds concurrent work and
//!     `block_in_place` ensures construction cancellation cannot detach a
//!     still-mutating PKI task.
//! 2.  **Eager monitor spawn** —
//!     The cert-expiry monitor is spawned right here in construction with
//!     `tokio::spawn`, eliminating the previous `AtomicBool` lazy-spawn
//!     dance inside `connect()`.
//! 3.  **Owned monitor completion** — connector shutdown cancels and joins
//!     the monitor; caller cancellation retains the same join handle.

use super::{
    config::OpcuaServerPluginConfig,
    handle::OpcuaServerHandle,
    inspector::OpcuaServerInspector,
    node_cache::NodeCache,
    pki::{self, CertIntent, CertSummary},
    protocol::validate_advertised_endpoints,
    publication::{self, RuntimePublisher},
    queue::create_update_queue,
    server::{materialize_trusted_client_certs, OpcuaServerRuntime, OpcuaServerRuntimeStartParams},
    session::OpcuaServerSession,
    write_dispatch::WriteDispatcher,
};
use crate::readback;
use bytes::Bytes;
use ng_gateway_plugin_runtime::budget::native_budget;
use ng_gateway_runtime::admission::ByteBudget;
use ng_gateway_sdk::{
    capability::{Context, Definition, Reply},
    delivery::readback::{Request, Sink},
    error::{NorthwardError, NorthwardResult},
    log::fields as log_fields,
    northward::{
        opcua_server::{self, CAPABILITY_INSPECTOR_BOOT, CAPABILITY_PUBLIC_CERTIFICATE_BOOT},
        runtime_api::NorthwardRuntimeApi,
        NorthwardInitContext,
    },
    supervision::{
        protocol::{Connector, Session, SessionContext},
        state::{FailureKind, FailurePhase},
    },
};
use std::{path::PathBuf, sync::Arc, time::Instant};
use tokio::{
    runtime::{Handle, RuntimeFlavor},
    sync::{Mutex, Semaphore},
    task::{self as tokio_task, JoinHandle},
};
use tokio_util::sync::CancellationToken;
use tracing::{info, Instrument};
use uuid::Uuid;

/// One actual certificate material worker per plugin image. Bootstrap waits; public reads
/// fail closed while occupied, and every admitted poll retains the permit until work completes.
static PKI_MATERIAL_WORK: Semaphore = Semaphore::const_new(1);

enum MonitorCompletion {
    Running(JoinHandle<()>),
    Finished(Result<(), String>),
}

/// Connector-scoped owner for the certificate expiry monitor.
struct MonitorLifecycle {
    token: CancellationToken,
    completion: Mutex<MonitorCompletion>,
}

impl MonitorLifecycle {
    async fn shutdown(&self) -> NorthwardResult<()> {
        self.token.cancel();
        let mut completion = self.completion.lock().await;
        let result = match &mut *completion {
            MonitorCompletion::Running(task) => {
                let result = task
                    .await
                    .map_err(|error| format!("certificate monitor task failed: {error}"));
                *completion = MonitorCompletion::Finished(result.clone());
                result
            }
            MonitorCompletion::Finished(result) => result.clone(),
        };
        result.map_err(|reason| NorthwardError::ShutdownIncomplete { reason })
    }
}

impl Drop for MonitorLifecycle {
    fn drop(&mut self) {
        self.token.cancel();
    }
}

/// OPC UA Server connector — connector-level ownership of long-lived resources.
pub struct OpcuaServerConnector {
    config: Arc<OpcuaServerPluginConfig>,
    allocation_budget: ByteBudget,
    runtime: Arc<dyn NorthwardRuntimeApi>,
    /// App id (for log attribution and per-app overrides).
    app_id: i32,
    /// One request budget and reply owner survives listener/session replacement.
    write_dispatch: Arc<WriteDispatcher>,
    /// Connector-owned byte domain; bindings are fenced by the live server incarnation.
    node_cache: Arc<NodeCache>,
    /// Publisher half of the runtime-publication channel; shared with sessions.
    publisher: RuntimePublisher,
    /// Low-frequency capability inspector.
    inspector: Arc<OpcuaServerInspector>,
    /// PKI directory used by both the connector (for the expiry monitor) and
    /// the runtime start sequence.
    pki_dir: PathBuf,
    /// Active application instance fingerprint and startup summary.
    ///
    /// The fingerprint pins the certificate loaded by this connector. It is
    /// kept at connector scope so:
    /// - reconnect attempts reuse it without re-running the synchronous PKI
    ///   reconcile pipeline,
    /// - the supervision `connect()` path stays cheap and well within the
    ///   host-side `start_timeout_ms` budget,
    /// - exports can fence the active fingerprint and recompute current validity.
    cert_summary: Arc<CertSummary>,
    monitor_lifecycle: MonitorLifecycle,
}

impl OpcuaServerConnector {
    /// Build the connector from initialisation context.
    ///
    /// # Async semantics
    /// This future is polled on the plugin's own `NG_RUNTIME` (guaranteed by
    /// the SDK FFI wrapper). It is therefore safe to call `tokio::spawn`,
    /// `tokio::task::spawn_blocking`, etc. directly.
    ///
    /// # What this function does
    /// 1. Downcasts and validates the configuration (cheap, sync).
    /// 2. Validates the advertised-endpoint list and derives the
    ///    [`CertIntent`] (cheap, sync).
    /// 3. Runs the PKI reconcile/generate/load pipeline within a bounded
    ///    `block_in_place` region so cancellation cannot orphan a mutation.
    /// 4. Materialises the connector-scoped resources (`NodeCache`,
    ///    publisher channel, inspector).
    /// 5. Spawns the cert-expiry monitor on the plugin runtime and retains its
    ///    join handle until explicit connector shutdown.
    ///
    /// # Cancellation
    /// Cancellation before the semaphore is acquired performs no PKI work.
    /// Once the synchronous mutation starts it finishes before this future can
    /// be cancelled. No `.await` occurs between monitor spawn and ownership.
    pub async fn from_init(ctx: NorthwardInitContext) -> NorthwardResult<Self> {
        let config = ctx
            .config
            .downcast_arc::<OpcuaServerPluginConfig>()
            .map_err(|_| NorthwardError::ConfigurationError {
                message: "Failed to downcast to OpcuaServerPluginConfig".to_string(),
            })?;
        config.validate_resource_limits()?;
        // Delegate plugin memory accounting to the host's original ByteBudget rather than a detached root.
        let allocation_budget = native_budget(&ctx.allocation_budget)
            .map_err(|error| NorthwardError::MemoryAdmission { kind: error.kind() })?;

        // Validate the advertised-endpoint list and derive the certificate
        // intent. Failing here surfaces misconfiguration BEFORE the
        // supervisor goes through its connect/backoff machinery, which
        // improves UX for create-app requests by funnelling the error into
        // the same API response that already drives the create flow.
        let advertised = validate_advertised_endpoints(&config.advertised_endpoints)?;
        let intent = CertIntent::new(&config.application_uri, &advertised);

        let pki_dir = ctx
            .installation_root
            .resolve(format!("pki/plugin/{}", ctx.app_id));
        let app_name_for_cert = format!("NG-Gateway OPC UA Server (app {})", ctx.app_id);
        let app_id = ctx.app_id;

        // `spawn_blocking` cannot be aborted once started. Its detached work
        // could archive the same PKI files after a replacement constructor
        // begins. `block_in_place` hands other work off the worker thread but
        // keeps the mutation inside this construction task until completion.
        let pki_permit =
            PKI_MATERIAL_WORK
                .acquire()
                .await
                .map_err(|error| NorthwardError::RuntimeError {
                    reason: format!("PKI bootstrap semaphore unavailable: {error}"),
                })?;
        let runtime = Handle::try_current().map_err(|error| NorthwardError::RuntimeError {
            reason: format!("OPC UA PKI bootstrap requires the plugin runtime: {error}"),
        })?;
        if !matches!(runtime.runtime_flavor(), RuntimeFlavor::MultiThread) {
            return Err(NorthwardError::RuntimeError {
                reason: "OPC UA PKI bootstrap requires a multithreaded plugin runtime".into(),
            });
        }
        let cert_summary = {
            let pki_dir = pki_dir.clone();
            let product_uri = config.product_uri.clone();
            let trusted_client_certs = config.trusted_client_certs.clone();
            let warn_days = config.cert_expiry_warn_days;
            let intent = intent.clone();
            let certificate_budget = allocation_budget.clone();
            tokio_task::block_in_place(move || {
                let summary = pki::prepare_for_runtime(
                    &pki_dir,
                    &app_name_for_cert,
                    &product_uri,
                    &intent,
                    warn_days,
                    app_id,
                    &certificate_budget,
                )?;
                materialize_trusted_client_certs(
                    &pki_dir,
                    &trusted_client_certs,
                    &certificate_budget,
                )?;
                Ok::<_, NorthwardError>(summary)
            })?
        };
        drop(pki_permit);

        let node_cache = Arc::new(NodeCache::new(&allocation_budget));
        let (publisher, subscriber) = publication::channel();
        let inspector = Arc::new(OpcuaServerInspector::new(
            Arc::clone(&config),
            Arc::clone(&ctx.runtime),
            Arc::clone(&node_cache),
            subscriber,
        ));

        let write_dispatch = Arc::new(WriteDispatcher::new(
            Arc::clone(&config),
            Arc::clone(&ctx.runtime),
            Arc::clone(&node_cache),
            ctx.events_tx,
        )?);

        // There are no fallible operations or awaits after spawning this task.
        let monitor_token = CancellationToken::new();
        let monitor_span = tracing::info_span!(
            target: log_fields::TARGET_PLUGIN,
            "opcua-server-cert-monitor",
            source = log_fields::SOURCE_PLUGIN,
            plugin_type = "opcua-server",
            app_id = i64::from(app_id),
        );
        let departed = monitor_token.clone().drop_guard();
        let monitor = pki::run_expiry_monitor(
            pki_dir.clone(),
            config.application_uri.clone(),
            config.cert_expiry_warn_days,
            app_id,
            monitor_token.child_token(),
            allocation_budget.clone(),
        )
        .instrument(monitor_span);
        let monitor_task = tokio::spawn(async move {
            let _departed = departed;
            monitor.await;
        });

        Ok(Self {
            config,
            allocation_budget,
            runtime: ctx.runtime,
            app_id,
            write_dispatch,
            node_cache,
            publisher,
            inspector,
            pki_dir,
            cert_summary: Arc::new(cert_summary),
            monitor_lifecycle: MonitorLifecycle {
                token: monitor_token,
                completion: Mutex::new(MonitorCompletion::Running(monitor_task)),
            },
        })
    }
}

#[async_trait::async_trait]
impl Connector for OpcuaServerConnector {
    type InitContext = NorthwardInitContext;
    type Handle = OpcuaServerHandle;
    type Session = OpcuaServerSession;

    async fn new(ctx: Self::InitContext) -> Result<Self, <Self::Session as Session>::Error>
    where
        Self: Sized,
    {
        Self::from_init(ctx).await
    }

    async fn connect(
        &self,
        ctx: SessionContext,
    ) -> Result<Self::Session, <Self::Session as Session>::Error> {
        let connect_span_guard = ctx.span.enter();
        let t0 = Instant::now();
        info!(
            target: log_fields::TARGET_PLUGIN,
            attempt = ctx.attempt,
            source = log_fields::SOURCE_PLUGIN,
            plugin_type = "opcua-server",
            app_id = self.app_id,
            bind_addr = %self.config.bind_addr,
            advertised_count = self.config.advertised_endpoints.len(),
            namespace_uri = %self.config.namespace_uri,
            pki_dir = %self.pki_dir.display(),
            cert_thumbprint = %self.cert_summary.thumbprint_hex,
            "opcua-server connect: starting (build server + bind/listen)"
        );

        if self.monitor_lifecycle.token.is_cancelled() {
            return Err(NorthwardError::NotConnected);
        }
        let (update_tx, update_rx) = create_update_queue(
            self.config.update_queue_capacity,
            self.config.drop_policy,
            &self.allocation_budget,
        )
        .map_err(|error| NorthwardError::MemoryAdmission { kind: error.kind() })?;

        let incarnation = Uuid::new_v4();
        let handle = Arc::new(OpcuaServerHandle::new(
            Arc::clone(&self.config),
            Arc::clone(&self.runtime),
            Arc::clone(&self.node_cache),
            update_tx,
            Arc::clone(&self.write_dispatch),
        ));

        let t_server = Instant::now();
        drop(connect_span_guard);
        let server = OpcuaServerRuntime::start(OpcuaServerRuntimeStartParams {
            app_id: self.app_id,
            incarnation,
            allocation_budget: self.allocation_budget.clone(),
            config: Arc::clone(&self.config),
            write_dispatch: Arc::clone(&handle.write_dispatch),
            cert_summary: Arc::clone(&self.cert_summary),
            pki_dir: self.pki_dir.clone(),
            shutdown: ctx.cancel.child_token(),
        })
        .await?;

        self.node_cache.begin_attempt(incarnation);
        let ready_span_guard = ctx.span.enter();
        info!(
            target: log_fields::TARGET_PLUGIN,
            attempt = ctx.attempt,
            source = log_fields::SOURCE_PLUGIN,
            plugin_type = "opcua-server",
            app_id = self.app_id,
            server_start_ms = t_server.elapsed().as_millis() as u64,
            total_connect_ms = t0.elapsed().as_millis() as u64,
            "opcua-server connect: runtime ready"
        );
        drop(ready_span_guard);

        Ok(OpcuaServerSession::new(
            self.app_id,
            handle,
            server,
            self.monitor_lifecycle.token.clone(),
            update_rx,
            Arc::clone(&self.publisher),
        ))
    }

    async fn shutdown(&self) -> NorthwardResult<()> {
        self.monitor_lifecycle.shutdown().await
    }

    fn plugin_capabilities() -> &'static [Definition] {
        opcua_server::CAPABILITIES
    }

    async fn invoke_capability(
        &self,
        capability_id: &str,
        request: Bytes,
        context: Context,
    ) -> NorthwardResult<Reply> {
        context.check()?;
        match capability_id {
            CAPABILITY_INSPECTOR_BOOT => self.inspector.handle(request, context).await,
            id if id == Sink::Opcua.id() => {
                let request = Request::decode(&request, Sink::Opcua, self.app_id)?;
                let result = readback::read(&self.config, request, &context).await?;
                context.respond(&result).map_err(Into::into)
            }
            CAPABILITY_PUBLIC_CERTIFICATE_BOOT
                if serde_json::from_slice::<()>(&request).is_ok() =>
            {
                let _permit = PKI_MATERIAL_WORK.try_acquire().map_err(|_| {
                    NorthwardError::ResourceExhausted {
                        resource: "OPC UA certificate material worker".into(),
                    }
                })?;
                let runtime = Handle::try_current().map_err(|_| NorthwardError::NotConnected)?;
                if runtime.runtime_flavor() != RuntimeFlavor::MultiThread {
                    return Err(NorthwardError::RuntimeError {
                        reason: "certificate work requires the multithreaded plugin runtime".into(),
                    });
                }
                // The material permit and byte owners remain inside this poll until real work ends.
                let allocation = native_budget(context.allocation_budget())
                    .map_err(|error| NorthwardError::MemoryAdmission { kind: error.kind() })?;
                let certificate = tokio_task::block_in_place(|| {
                    pki::read_public_certificate(
                        &self.pki_dir,
                        &self.cert_summary,
                        self.config.cert_expiry_warn_days,
                        &allocation,
                    )
                })?;
                context.respond(certificate.as_ref()).map_err(Into::into)
            }
            CAPABILITY_PUBLIC_CERTIFICATE_BOOT => Err(NorthwardError::ConfigurationError {
                message: "public certificate capability expects a null request".into(),
            }),
            other => Err(NorthwardError::CapabilityNotSupported {
                capability_id: other.to_string(),
            }),
        }
    }

    fn classify_error(
        &self,
        _: FailurePhase,
        err: &<Self::Session as Session>::Error,
    ) -> FailureKind {
        match err {
            NorthwardError::ShutdownIncomplete { .. } => FailureKind::ShutdownIncomplete,
            NorthwardError::ConfigurationError { .. } => FailureKind::Fatal,
            _ => FailureKind::Retryable,
        }
    }
}

#[cfg(test)]
#[path = "../../tests/unit/session.rs"]
mod session_tests;

#[cfg(test)]
mod tests {
    use super::{MonitorCompletion, MonitorLifecycle, OpcuaServerConnector};
    use crate::config::OpcuaServerPluginConfig;
    use ng_gateway_sdk::{
        admission::ByteBudget as SdkByteBudget,
        error::{NorthwardError, NorthwardResult},
        installation::InstallationRoot,
        northward::{
            event_ingress::NorthwardEventSender,
            extension::ExtensionStore,
            model::PointSnapshot,
            runtime_api::{NorthwardRuntimeApi, PointChanges, PointList, ScopeChanges},
            NorthwardInitContext,
        },
        retry::RetryPolicy,
        supervision::observer::NoopObserverFactory,
    };
    use serde_json::Value;
    use std::{collections::HashMap, error::Error as StdError, sync::Arc};
    use tempfile::TempDir;
    use tokio::{
        sync::{mpsc, oneshot, Mutex, Semaphore},
        time::{timeout, Duration},
    };
    use tokio_util::sync::CancellationToken;

    pub(super) struct StubRuntime;

    #[async_trait::async_trait]
    impl ExtensionStore for StubRuntime {
        async fn delete(&self, _: &str) -> NorthwardResult<bool> {
            Err(NorthwardError::NotConnected)
        }
        async fn delete_many(&self, _: &[&str]) -> NorthwardResult<u64> {
            Err(NorthwardError::NotConnected)
        }
        async fn exists(&self, _: &str) -> NorthwardResult<bool> {
            Err(NorthwardError::NotConnected)
        }
        async fn keys(&self) -> NorthwardResult<Vec<String>> {
            Err(NorthwardError::NotConnected)
        }
        async fn clear(&self) -> NorthwardResult<u64> {
            Err(NorthwardError::NotConnected)
        }
        async fn len(&self) -> NorthwardResult<usize> {
            Err(NorthwardError::NotConnected)
        }
        async fn get_raw(&self, _: &str) -> NorthwardResult<Option<Value>> {
            Err(NorthwardError::NotConnected)
        }
        async fn set_raw(&self, _: &str, _: Value) -> NorthwardResult<()> {
            Err(NorthwardError::NotConnected)
        }
        async fn get_many_raw(&self, _: &[&str]) -> NorthwardResult<HashMap<String, Value>> {
            Err(NorthwardError::NotConnected)
        }
    }

    impl NorthwardRuntimeApi for StubRuntime {
        fn get_point_meta(&self, _: i32) -> NorthwardResult<Option<PointSnapshot>> {
            Ok(None)
        }
        fn get_point_meta_by_path(
            &self,
            _: &str,
            _: &str,
            _: &str,
        ) -> NorthwardResult<Option<PointSnapshot>> {
            Ok(None)
        }
        fn subscribe_point_changes(&self) -> NorthwardResult<PointChanges> {
            Err(NorthwardError::NotConnected)
        }
        fn list_point_meta(&self) -> NorthwardResult<PointList> {
            Ok(PointList::Local(Vec::new()))
        }
        fn subscribe_scope_changes(&self) -> NorthwardResult<ScopeChanges> {
            Err(NorthwardError::NotConnected)
        }
    }

    /// `OpcuaServerConnector::from_init` must delegate native runtime storage directly into
    /// the caller's original host `ByteBudget` rather than creating a detached root.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn from_init_delegates_allocation_budget_to_original_host_domain(
    ) -> Result<(), Box<dyn StdError>> {
        let root_dir = TempDir::new()?;
        let host_budget = SdkByteBudget::try_new(8 * 1024 * 1024)?;
        let installation_root = InstallationRoot::new(root_dir.path(), &host_budget)?;
        let (events_tx, _events_rx) = mpsc::channel(8);
        let config = OpcuaServerPluginConfig {
            advertised_endpoints: vec!["opc.tcp://127.0.0.1:4840/".to_string()],
            ..OpcuaServerPluginConfig::default()
        };
        let stub = Arc::new(StubRuntime);
        let ctx = NorthwardInitContext {
            installation_root,
            allocation_budget: host_budget.clone(),
            extension_store: stub.clone(),
            app_id: 901,
            app_name: "opcua-budget-test".to_string(),
            config: Arc::new(config),
            events_tx: NorthwardEventSender::from(events_tx),
            runtime: stub,
            retry_policy: RetryPolicy::default(),
            observer_factory: Arc::new(NoopObserverFactory),
        };
        let connector = OpcuaServerConnector::from_init(ctx).await?;
        let used_before = host_budget.used_bytes();
        let lease = connector
            .allocation_budget
            .reserve(4096)
            .ok_or("delegated reserve must succeed within host budget")?;
        assert!(
            host_budget.used_bytes() >= used_before + 4096,
            "connector allocations must charge the original host ByteBudget"
        );
        drop(lease);
        assert_eq!(host_budget.used_bytes(), used_before);
        connector.monitor_lifecycle.shutdown().await?;
        Ok(())
    }

    #[tokio::test]
    async fn monitor_shutdown_retains_join_after_caller_cancellation(
    ) -> Result<(), Box<dyn StdError>> {
        let token = CancellationToken::new();
        let child = token.child_token();
        let (started, ready) = oneshot::channel();
        let release = Arc::new(Semaphore::new(0));
        let task_release = Arc::clone(&release);
        let task = tokio::spawn(async move {
            let _ = started.send(());
            child.cancelled().await;
            if let Ok(permit) = task_release.acquire().await {
                permit.forget();
            }
        });
        ready.await?;
        let lifecycle = Arc::new(MonitorLifecycle {
            token,
            completion: Mutex::new(MonitorCompletion::Running(task)),
        });
        let waiter_lifecycle = Arc::clone(&lifecycle);
        let waiter = tokio::spawn(async move { waiter_lifecycle.shutdown().await });
        timeout(Duration::from_secs(1), lifecycle.token.cancelled()).await?;
        waiter.abort();
        assert!(matches!(waiter.await, Err(error) if error.is_cancelled()));
        assert!(timeout(Duration::from_millis(20), lifecycle.shutdown())
            .await
            .is_err());
        release.add_permits(1);
        timeout(Duration::from_secs(1), lifecycle.shutdown()).await??;
        lifecycle.shutdown().await?;
        Ok(())
    }

    #[tokio::test]
    async fn monitor_join_failure_is_sticky() {
        let lifecycle = MonitorLifecycle {
            token: CancellationToken::new(),
            completion: Mutex::new(MonitorCompletion::Running(tokio::spawn(async {
                panic!("fixture monitor failed");
            }))),
        };
        let first = lifecycle
            .shutdown()
            .await
            .err()
            .map(|error| error.to_string());
        let second = lifecycle
            .shutdown()
            .await
            .err()
            .map(|error| error.to_string());
        assert!(first
            .as_deref()
            .is_some_and(|error| error.contains("fixture monitor failed")));
        assert_eq!(first, second);
    }
}
