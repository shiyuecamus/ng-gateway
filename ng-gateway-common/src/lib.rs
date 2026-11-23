//! Application service owners are retained before activation and never replayed.
mod banner;
pub mod log;
pub mod metrics;
pub mod permission;
mod process;
pub mod settings;
mod shutdown;

use log::{cleanup::CleanupWorker, host::Logger};
use ng_gateway_error::{
    lifecycle::{ProcessStateError, StartupStage},
    NGError, NGResult,
};
use ng_gateway_models::{
    constants::{
        BUILTIN_DIR, CERT_DIR, CUSTOM_DIR, DATA_DIR, DRIVER_DIR, LOG_DIR, PKI_DIR, PLUGIN_DIR,
    },
    settings::Settings,
    CacheProvider, DbManager, Gateway, PermChecker, WebServer,
};
use ng_gateway_runtime::execution::RuntimeContext;
use process::{AppProcess, Signals};
use std::{env, fs, path::Path, sync::Arc};
use tokio::{
    sync::{Mutex, RwLockReadGuard},
    time::Instant,
};
use tracing::{info, Level};

/// Process-owned service links survive partial initialization and abandoned waiters.
pub struct NGAppContext {
    settings: Settings,
    logger: Logger,
    log_cleanup: Option<CleanupWorker>,
    db_manager: Option<Arc<dyn DbManager>>,
    cache_provider: Option<Arc<dyn CacheProvider>>,
    web_server: Option<Arc<dyn WebServer>>,
    perm_checker: Option<Arc<dyn PermChecker>>,
    gateway: Option<Arc<dyn Gateway>>,
    shutdown_progress: Mutex<shutdown::ShutdownProgress>,
}

impl NGAppContext {
    /// Typed ready-only access; startup/stopping callers never panic or await a writer.
    pub async fn instance() -> NGResult<RwLockReadGuard<'static, Self>> {
        AppProcess::context().await
    }

    /// The actual ingress readiness witness, independent of listener bind completion.
    pub fn is_ready() -> bool {
        AppProcess::ready()
    }

    /// Claim and retain one process owner under its already configured runtime.
    /// Load Settings before runtime creation; only its actual owner can mint the
    /// context. Startup never reloads configuration or substitutes a fresh domain.
    pub async fn init<D, P, W, G, C>(settings: Settings, execution: RuntimeContext) -> NGResult<()>
    where
        D: DbManager,
        P: CacheProvider,
        W: WebServer,
        G: Gateway,
        C: PermChecker,
    {
        execution.ensure_current().map_err(|error| {
            if error.kind() == std::io::ErrorKind::NotConnected {
                ProcessStateError::StartupRuntime
            } else {
                ProcessStateError::AdmissionOwnerMismatch
            }
        })?;
        if execution.allocation_budget().limit() != settings.general.runtime.storage_bytes {
            return Err(ProcessStateError::AdmissionOwnerMismatch.into());
        }
        AppProcess::claim()?;
        let shutdown_progress = shutdown::ShutdownProgress::new(execution.allocation_budget())?;
        apply_runtime_dir(&settings.general.runtime_dir)?;
        ensure_runtime_directories()?;
        let signals = Signals::new()?;
        let owner = AppProcess::install(
            Self {
                settings,
                logger: Logger::new(Some(if cfg!(debug_assertions) {
                    Level::DEBUG
                } else {
                    Level::INFO
                })),
                log_cleanup: None,
                db_manager: None,
                cache_provider: None,
                web_server: None,
                perm_checker: None,
                gateway: None,
                shutdown_progress: Mutex::new(shutdown_progress),
            },
            execution,
        )?;
        owner.activate::<D, P, W, G, C>(signals).await
    }

    /// Wait on the retained supervisor; dropping this wait never removes its handle.
    pub async fn wait_for_exit() -> NGResult<()> {
        AppProcess::wait().await
    }

    async fn initialize<D, P, W, G, C>(&mut self, process: &AppProcess) -> NGResult<()>
    where
        D: DbManager,
        P: CacheProvider,
        W: WebServer,
        G: Gateway,
        C: PermChecker,
    {
        let start = &process.start;
        process.set_stage(StartupStage::Logging);
        start.check()?;
        self.log_cleanup = Some(log::init_log(
            &mut self.logger,
            &self.settings,
            start.cancellation.clone(),
            process.execution(),
        )?);
        start.check()?;
        process.set_stage(StartupStage::Database);
        let database: Arc<dyn DbManager> = D::init(
            &self.settings,
            process.execution().allocation_budget().clone(),
        )
        .await?;
        self.db_manager = Some(database);
        start.check()?;
        process.set_stage(StartupStage::Cache);
        let cache: Arc<dyn CacheProvider> = P::init(&self.settings).await?;
        self.cache_provider = Some(cache);
        start.check()?;
        process.set_stage(StartupStage::Permissions);
        self.perm_checker = Some(C::init());
        start.check()?;
        process.set_stage(StartupStage::GatewayPrepare);
        let gateway: Arc<dyn Gateway> = G::prepare(
            &self.settings,
            self.db_manager()?,
            process.execution().clone(),
        )
        .await?;
        // Store an exact owner before any following suspension, even after cancellation.
        self.gateway = Some(Arc::clone(&gateway));
        start.check()?;
        process.set_stage(StartupStage::GatewayStart);
        gateway.start(start.clone()).await?;
        start.check()?;
        process.set_stage(StartupStage::WebPrepare);
        let server: Arc<dyn WebServer> = W::new(
            &self.settings,
            self.perm_checker()?,
            self.gateway()?,
            start.clone(),
            process.execution().clone(),
        )?;
        self.web_server = Some(Arc::clone(&server));
        start.check()?;
        process.set_stage(StartupStage::WebStart);
        server.start().await?;
        start.check()?;
        let gateway = self.gateway()?;
        if let Some(source) = server.http_ingress_quota_source() {
            gateway.bind_http_ingress_quota(source)?;
        }
        if let Some(source) = server.quota_management_source() {
            gateway.bind_quota_management(source)?;
        }
        if let Some(source) = server.websocket_quota_source() {
            gateway.bind_websocket_quota(source)?;
        }
        if let Some(source) = server.web_ui_quota_source() {
            gateway.bind_web_ui_quota(source)?;
        }
        if let Some(source) = server.web_tls_quota_source() {
            gateway.bind_web_tls_quota(source)?;
        }
        if let Some(source) = server.web_template_quota_source() {
            gateway.bind_web_template_quota(source)?;
        }
        gateway.confirm_quota_startup(start).await;
        start.check()?;
        info!("All process service owners activated under original startup witnesses");
        Ok(())
    }

    /// Required immutable configuration is present even during rollback.
    pub fn settings(&self) -> &Settings {
        &self.settings
    }
    /// Clone the retained database owner without constructing another pool.
    pub fn db_manager(&self) -> NGResult<Arc<dyn DbManager>> {
        self.db_manager
            .as_ref()
            .map(Arc::clone)
            .ok_or(NGError::ServiceUnavailable)
    }
    /// Clone the retained host cache owner.
    pub fn cache_provider(&self) -> NGResult<Arc<dyn CacheProvider>> {
        self.cache_provider
            .as_ref()
            .map(Arc::clone)
            .ok_or(NGError::ServiceUnavailable)
    }
    /// Clone the exact retained HTTP owner, including a partial start.
    pub fn web_server(&self) -> NGResult<Arc<dyn WebServer>> {
        self.web_server
            .as_ref()
            .map(Arc::clone)
            .ok_or(NGError::ServiceUnavailable)
    }
    /// Clone the one permission authority.
    pub fn perm_checker(&self) -> NGResult<Arc<dyn PermChecker>> {
        self.perm_checker
            .as_ref()
            .map(Arc::clone)
            .ok_or(NGError::ServiceUnavailable)
    }
    /// Clone the exact gateway owner, including a partial activation.
    pub fn gateway(&self) -> NGResult<Arc<dyn Gateway>> {
        self.gateway
            .as_ref()
            .map(Arc::clone)
            .ok_or(NGError::ServiceUnavailable)
    }
    /// Change the live logger level through its canonical owner.
    pub fn change_log_level(&self, level: Level) {
        self.logger.set_level(level);
    }
    /// Read the current logger level.
    pub fn log_level(&self) -> Level {
        self.logger.get_level()
    }
    /// Access the process-owned logger runtime.
    pub fn logger(&self) -> &Logger {
        &self.logger
    }

    /// Every component sees the same original stop deadline, including rollback.
    async fn drain(&self, deadline: Instant) -> NGResult<()> {
        self.shutdown_progress
            .lock()
            .await
            .drain(
                deadline,
                async {
                    match &self.web_server {
                        Some(web) => web.stop().await,
                        None => ng_gateway_models::lifecycle::RetirementReport::from(Ok(())),
                    }
                },
                async {
                    if let Some(gateway) = &self.gateway {
                        gateway.stop(deadline).await?;
                    }
                    Ok(())
                },
                async {
                    if let Some(database) = &self.db_manager {
                        database.close().await?;
                    }
                    Ok(())
                },
                async {
                    if let Some(cleanup) = &self.log_cleanup {
                        cleanup.stop().await?;
                    }
                    Ok(())
                },
            )
            .await
    }
}

/// Apply the configured runtime directory by switching the process working directory.
///
/// # Why this exists
/// The gateway intentionally uses relative paths (`./data`, `./drivers`, `./plugins`, `./certs`...)
/// to keep distributions simple and portable. By setting the process working directory at startup,
/// we can relocate the whole runtime tree without rewriting many path fields.
fn apply_runtime_dir(runtime_dir: &str) -> NGResult<()> {
    let dir = runtime_dir.trim();
    if dir.is_empty() || dir == "." {
        return Ok(());
    }

    fs::create_dir_all(dir)
        .map_err(|e| NGError::from(format!("Failed to create runtime_dir {}: {}", dir, e)))?;

    env::set_current_dir(dir).map_err(|e| {
        NGError::from(format!(
            "Failed to set current_dir to runtime_dir {}: {}",
            dir, e
        ))
    })?;

    Ok(())
}

/// Ensure required runtime directories exist
///
/// This function creates essential directories used by the gateway at runtime,
/// including data storage and driver/plugin locations for both builtin and custom artifacts.
/// It is safe to call multiple times and will not fail if directories already exist.
fn ensure_runtime_directories() -> NGResult<()> {
    // Compose directory list
    let dirs = [
        // Logs directory (used by tracing file appenders).
        Path::new(LOG_DIR).to_path_buf(),
        // SQLite data directory is always a relative path under the runtime root.
        // `runtime_dir` is applied by `apply_runtime_dir()` before we reach here.
        Path::new(DATA_DIR).to_path_buf(),
        Path::new(CERT_DIR).to_path_buf(),
        Path::new(PKI_DIR).to_path_buf(),
        Path::new(PKI_DIR).join("own"),
        Path::new(PKI_DIR).join("private"),
        Path::new(DRIVER_DIR).to_path_buf(),
        Path::new(PLUGIN_DIR).to_path_buf(),
        Path::new(DRIVER_DIR).join(BUILTIN_DIR),
        Path::new(DRIVER_DIR).join(CUSTOM_DIR),
        Path::new(PLUGIN_DIR).join(BUILTIN_DIR),
        Path::new(PLUGIN_DIR).join(CUSTOM_DIR),
    ];

    for dir in dirs {
        if let Err(e) = fs::create_dir_all(&dir) {
            return Err(NGError::from(format!(
                "Failed to create directory {}: {}",
                dir.display(),
                e
            )));
        }
    }

    Ok(())
}
