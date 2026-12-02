//! Assemble and retain the actual services in activation and retirement order.

use crate::{
    application::{
        process::AppProcess,
        shutdown::{LoggingDrain, ShutdownProgress},
    },
    bundles,
};
use ng_gateway_common::{
    log::{host::Logger, InstalledLogging},
    permission::NGPermChecker,
};
use ng_gateway_core::gateway::NGGateway;
use ng_gateway_domain::{
    error::{lifecycle::StartupStage, NGError, NGResult},
    lifecycle::host_build::HostBuildFingerprint,
    ports::{logging::HostLogging, metrics::MetricsSource},
    settings::{
        Settings, BUILTIN_DIR, CERT_DIR, CUSTOM_DIR, DATA_DIR, DRIVER_DIR, LOG_DIR, PKI_DIR,
        PLUGIN_DIR,
    },
    CacheProvider, WebServer,
};
use ng_gateway_repository::installation::SqliteRepository;
use ng_gateway_runtime::admission::ByteBudget;
use ng_gateway_storage::NGCacheProvider;
use ng_gateway_web::NGWebServer;
use std::{env, fs, path::Path, sync::Arc};
use tokio::{sync::Mutex, time::Instant};
use tracing::{info, Level};

pub(super) struct ServiceState {
    settings: Settings,
    logger: Arc<Logger>,
    logging: Option<InstalledLogging>,
    repository: Option<Arc<SqliteRepository>>,
    cache_provider: Option<Arc<NGCacheProvider>>,
    web_server: Option<Arc<NGWebServer>>,
    perm_checker: Option<Arc<NGPermChecker>>,
    gateway: Option<Arc<NGGateway>>,
    shutdown_progress: Mutex<ShutdownProgress>,
}

impl ServiceState {
    pub(super) fn new(settings: Settings, original: &ByteBudget) -> NGResult<Self> {
        let shutdown = ShutdownProgress::new(original)?;
        Ok(Self {
            settings,
            logger: Arc::new(Logger::new(Some(if cfg!(debug_assertions) {
                Level::DEBUG
            } else {
                Level::INFO
            }))),
            logging: None,
            repository: None,
            cache_provider: None,
            web_server: None,
            perm_checker: None,
            gateway: None,
            shutdown_progress: Mutex::new(shutdown),
        })
    }

    pub(super) fn settings(&self) -> &Settings {
        &self.settings
    }

    pub(super) fn metrics(&self) -> NGResult<Arc<dyn MetricsSource>> {
        self.gateway
            .as_ref()
            .map(|gateway| Arc::clone(gateway) as Arc<dyn MetricsSource>)
            .ok_or(NGError::ServiceUnavailable)
    }

    pub(super) async fn initialize(
        &mut self,
        process: &AppProcess,
        host_build: HostBuildFingerprint,
    ) -> NGResult<()> {
        let start = &process.start;
        process.set_stage(StartupStage::Logging);
        start.check()?;
        let logger = Arc::get_mut(&mut self.logger).ok_or_else(|| {
            NGError::InvalidStateError("Host logger is shared before initialization".into())
        })?;
        let logging = InstalledLogging::install(
            logger,
            &self.settings,
            start.cancellation.clone(),
            process.execution(),
        )?;
        let control = logging.controller();
        self.logging = Some(logging);
        start.check()?;
        process.set_stage(StartupStage::Database);
        let database = Arc::new(
            SqliteRepository::open(
                &self.settings.db.sqlite,
                process.execution().allocation_budget().clone(),
                host_build,
            )
            .await?,
        );
        self.repository = Some(Arc::clone(&database));
        start.check()?;
        process.set_stage(StartupStage::Cache);
        self.cache_provider = Some(NGCacheProvider::init(&self.settings).await?);
        start.check()?;
        process.set_stage(StartupStage::Permissions);
        let permissions = Arc::new(NGPermChecker::default());
        self.perm_checker = Some(Arc::clone(&permissions));
        start.check()?;
        process.set_stage(StartupStage::GatewayPrepare);
        let gateway = NGGateway::prepare(
            &self.settings,
            bundles::gateway_persistence(&database),
            process.execution().clone(),
        )
        .await?;
        self.gateway = Some(Arc::clone(&gateway));
        start.check()?;
        process.set_stage(StartupStage::GatewayStart);
        Arc::clone(&gateway).start(start.clone()).await?;
        start.check()?;
        process.set_stage(StartupStage::WebPrepare);
        let server = NGWebServer::new(
            &self.settings,
            permissions,
            database.branding_writer(),
            Arc::clone(&self.logger) as Arc<dyn HostLogging>,
            bundles::web_startup(process, &database, &gateway, control),
        )?;
        self.web_server = Some(Arc::clone(&server));
        start.check()?;
        process.set_stage(StartupStage::WebStart);
        server.start().await?;
        start.check()?;
        gateway.bind_http_quotas(
            server.http_ingress_quota_source(),
            server.quota_management_source(),
        )?;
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

    /// Every component sees the same original stop deadline, including rollback.
    pub(super) async fn drain(&self, deadline: Instant) -> NGResult<()> {
        self.shutdown_progress
            .lock()
            .await
            .drain(
                deadline,
                async {
                    match &self.web_server {
                        Some(web) => web.stop(deadline.into_std()).await,
                        None => ng_gateway_domain::lifecycle::RetirementReport::from(Ok(())),
                    }
                },
                async {
                    if let Some(gateway) = &self.gateway {
                        gateway.stop(deadline).await?;
                    }
                    Ok(())
                },
                async {
                    if let Some(database) = &self.repository {
                        database.close().await?;
                    }
                    Ok(())
                },
                LoggingDrain {
                    close_ingress: || {
                        if let Some(logging) = &self.logging {
                            logging.close_ingress();
                        }
                    },
                    cleanup: async {
                        match &self.logging {
                            Some(logging) => logging.join_cleanup().await,
                            None => Ok(()),
                        }
                    },
                    driver: async {
                        match &self.logging {
                            Some(logging) => logging.join_driver().await,
                            None => Ok(false),
                        }
                    },
                    plugin: async {
                        match &self.logging {
                            Some(logging) => logging.join_plugin().await,
                            None => Ok(false),
                        }
                    },
                },
            )
            .await
    }
}

/// Prepare the configured directory and create the owned runtime layout.
pub(super) fn prepare_runtime(settings: &Settings) -> NGResult<()> {
    apply_runtime_dir(&settings.general.runtime_dir)?;
    ensure_runtime_directories()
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
