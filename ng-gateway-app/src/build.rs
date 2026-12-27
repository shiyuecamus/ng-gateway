//! Assemble and retain the actual services in activation and retirement order.

use crate::{
    application::{
        process::AppProcess,
        shutdown::{LoggingDrain, ShutdownProgress},
    },
    bundles,
    run::InstalledRun,
};
use ng_gateway_common::{
    log::{host::Logger, InstalledLogging},
    permission::NGPermChecker,
};
use ng_gateway_core::gateway::{GatewayResources, NGGateway};
use ng_gateway_domain::{
    error::{NGError, NGResult},
    lifecycle::{host_build::HostBuildFingerprint, installation::DatabaseOpen, RetirementReport},
    ports::{logging::HostLogging, metrics::MetricsSource},
    settings::{
        Settings, BUILTIN_DIR, CERT_DIR, CUSTOM_DIR, DATA_DIR, DRIVER_DIR, LOG_DIR, PKI_DIR,
        PLUGIN_DIR,
    },
    WebServer,
};
use ng_gateway_models::lifecycle::StartupStage;
use ng_gateway_repository::installation::SqliteRepository;
use ng_gateway_runtime::{cpu::CpuPool, execution::ProcessMemory};
use ng_gateway_web::NGWebServer;
use std::{fs, sync::Arc};
use tokio::{sync::Mutex, time::Instant};
use tracing::{info, Level};

pub(super) struct ServiceState {
    memory: ProcessMemory,
    settings: Settings,
    logger: Arc<Logger>,
    logging: Option<InstalledLogging>,
    repository: Option<Arc<SqliteRepository>>,
    run: Option<Arc<InstalledRun>>,
    web_server: Option<Arc<NGWebServer>>,
    perm_checker: Option<Arc<NGPermChecker>>,
    gateway: Option<Arc<NGGateway>>,
    shutdown_progress: Mutex<ShutdownProgress>,
}

impl ServiceState {
    pub(super) fn new(settings: Settings, memory: ProcessMemory) -> NGResult<Self> {
        let original = memory.runtime();
        let shutdown = ShutdownProgress::new(original)?;
        let paths = settings.paths().clone();
        let file_limits = settings.logging.file_writer;
        let logger = Arc::new(Logger::new(
            Some(if cfg!(debug_assertions) {
                Level::DEBUG
            } else {
                Level::INFO
            }),
            paths,
            file_limits,
            original,
        ));
        Ok(Self {
            memory,
            settings,
            logger,
            logging: None,
            repository: None,
            run: None,
            web_server: None,
            perm_checker: None,
            gateway: None,
            shutdown_progress: Mutex::new(shutdown),
        })
    }

    pub(super) fn memory(&self) -> &ProcessMemory {
        &self.memory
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
            process.tasks(),
        )
        .await?;
        let control = logging.controller();
        self.logging = Some(logging);
        start.check()?;
        process.set_stage(StartupStage::Database);
        let database = Arc::new(
            SqliteRepository::open(
                &self.settings.db.sqlite,
                self.memory.clone(),
                DatabaseOpen::Run(host_build),
            )
            .await?,
        );
        self.repository = Some(Arc::clone(&database));
        database
            .recover_native_publications(self.settings.paths().root())
            .await?;
        let run = Arc::new(
            InstalledRun::begin(
                &database,
                &self.settings.db.sqlite,
                start.deadline,
                process.run_id(),
            )
            .await?,
        );
        process.install_run(Arc::clone(&run))?;
        self.run = Some(run);
        start.check()?;
        process.set_stage(StartupStage::Permissions);
        let permissions = Arc::new(NGPermChecker::default());
        self.perm_checker = Some(Arc::clone(&permissions));
        start.check()?;
        process.set_stage(StartupStage::GatewayPrepare);
        let cpu = Arc::new(
            CpuPool::start(
                process.execution().handle(),
                process.execution().allocation_budget(),
                self.settings.general.runtime.cpu_threads,
            )
            .await?,
        );
        self.shutdown_progress
            .get_mut()
            .install_cpu(Arc::clone(&cpu));
        let gateway = NGGateway::prepare(
            &self.settings,
            bundles::gateway_persistence(&database, &self.settings.general.commissioning),
            start,
            GatewayResources {
                execution: process.execution().clone(),
                cpu,
                supervised: process.tasks().clone(),
                memory: process.memory(),
                logging: Arc::clone(&control),
            },
        )
        .await?;
        process.install_gateway(&gateway)?;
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

    /// Issue concurrent challenges to each critical owner's actual work loop.
    pub(crate) async fn check_responsive(&self, until: Instant) -> NGResult<()> {
        let web = self
            .web_server
            .as_ref()
            .ok_or(NGError::ServiceUnavailable)?;
        let gateway = self.gateway.as_ref().ok_or(NGError::ServiceUnavailable)?;
        let run = self.run.as_ref().ok_or(NGError::ServiceUnavailable)?;
        tokio::try_join!(
            web.check_responsive(until),
            gateway.check_forwarding(until),
            run.check_responsive(until)
        )?;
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
                        None => RetirementReport::from(Ok(())),
                    }
                },
                async {
                    if let Some(gateway) = &self.gateway {
                        let stopped = gateway.stop(deadline).await;
                        if let (Some(run), Some(drain)) = (&self.run, gateway.delivery_drain()) {
                            run.record_deliveries(drain)?;
                        }
                        stopped?;
                        if let (Some(run), Some(end)) =
                            (&self.run, gateway.forwarding_watermark().await)
                        {
                            run.seal(end, deadline.into_std()).await?;
                        }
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
                    file: self.logger.retire(),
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
    let root = settings.paths();
    let dirs = [
        root.resolve(LOG_DIR),
        root.resolve(DATA_DIR),
        root.resolve(CERT_DIR),
        root.resolve(PKI_DIR),
        root.resolve(PKI_DIR).join("own"),
        root.resolve(PKI_DIR).join("private"),
        root.resolve(DRIVER_DIR).join(BUILTIN_DIR),
        root.resolve(DRIVER_DIR).join(CUSTOM_DIR),
        root.resolve(PLUGIN_DIR).join(BUILTIN_DIR),
        root.resolve(PLUGIN_DIR).join(CUSTOM_DIR),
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
