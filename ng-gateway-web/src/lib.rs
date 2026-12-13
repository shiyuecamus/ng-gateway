#![forbid(unsafe_code)]
//! Web server module for the NG Gateway application
use ng_gateway_models::lifecycle::{StartupStage, TaskRole};
use rustls::ServerConfig;
#[macro_use]
mod ingress;
pub(crate) mod api;
mod capability;
mod extractors;
mod history_cursor;
mod middleware;
#[cfg(ng_measurement)]
pub mod observation;
mod rbac;
mod response;
#[cfg(ng_measurement)]
pub mod snapshot_observation;
mod static_ui;
mod streams;
mod tls;

use crate::{
    api::{
        boot::{
            self,
            action::ActionReads,
            app::AppReads,
            app_sub::AppSubReads,
            branding::BrandingWrites,
            import::transport::Service,
            menu::MenuReads,
            plugin::PluginCatalog,
            role::{RoleCodePreflight, RoleReads},
            system::{LoggingAccess, SettingsRead},
            topology::TopologyReads,
            user::UserProfileReads,
            ws::shared_cache::SharedWsBodyCache,
        },
        public::health,
    },
    history_cursor::HistoryCursorCodec,
    ingress::owner::Owner,
    middleware::lifecycle as middleware_lifecycle,
    response::{error::WebError, WebResult},
    streams::Streams,
    tls::{Error as TlsError, TlsOwner},
};
use actix_web::{
    dev::{Server, ServerHandle},
    middleware::{self as actix_web_middleware, Compress, Logger, NormalizePath},
    web::{self, Data},
    App, HttpServer,
};
use async_trait::async_trait;
use ingress::ApiJsonLimits;
use middleware::{cors::middleware, worker_readiness::WorkerReadiness};
use ng_gateway_domain::{
    authentication::AuthenticationAuthority,
    domain::resource_quota::{
        web_http_ingress::{HttpIngressQuotaSource, QuotaManagementSource},
        web_template_transport::WebTemplateQuotaSource,
        web_tls::WebTlsQuotaSource,
        web_ui_preparation::WebUiQuotaSource,
        websocket_admission::WebSocketQuotaSource,
    },
    enums::common::EntityType,
    error::{storage::StorageError, NGError, NGResult},
    lifecycle::{
        installation::RuntimePaths, tasks::ProcessTasks, ApplicationReadiness, DatabaseUse,
        ProcessInspectionSource, RetirementReport, StartupContext, WebAlarm, WebConfiguration,
        WebControl, WebIdentity, WebInfrastructure, WebManagement, WebNorthward, WebSouthward,
        WebStartup,
    },
    ports::{
        action::ActionReader,
        app::{AppQueueReader, AppReferenceReader},
        app_read::AppReader,
        app_sub::AppSubReader,
        branding::{BrandingReader, BrandingWriter},
        capability::Capabilities,
        configuration_conflicts::ConfigurationConflicts,
        control_binding::ControlBindingReader,
        control_history::ControlHistoryReader,
        control_operations::ControlOperations,
        driver_read::DriverReader,
        driver_registration::DriverRegistrationStore,
        driver_template::DriverTemplateReader,
        engineering::Engineering,
        engineering_publication::EngineeringPublication,
        logging::{HostLogging, LogOverrideScope, ScopedLogTargets, ScopedLogging},
        menu::MenuReader,
        metrics::MetricsSource,
        network::{NetworkManagement, NetworkStart, NetworkStarter},
        observation::RuntimeObservationPort,
        plugin_read::{PluginArtifactReader, PluginReader},
        plugin_registration::PluginRegistrationStore,
        quota_alarm::{QuotaAlarmReader, QuotaAlarmWriter},
        quota_journal::QuotaChanges,
        role::{RoleCodeConflicts, RoleReader},
        runtime_quotas::RuntimeQuotas,
        topology::TopologyReader,
        user_profile::UserProfileReader,
    },
    settings::Settings,
    ActionRuntimeCmd, AppRuntimeCmd, AppSubRuntimeCmd, ChannelRuntimeCmd, DeviceRuntimeCmd,
    DriverRuntimeCmd, NorthwardManager, PermChecker, PluginRuntimeCmd, PointRuntimeCmd,
    SouthwardManager, WebServer,
};
use ng_gateway_runtime::{allocation::Shared, cancellation::Cancellation, supervision::TaskTicket};
use static_ui::{error::UiFailure, preparation::UiPreparation, UiService};
use std::{
    error::Error,
    fmt::{Display, Formatter, Result as FmtResult},
    io::{ErrorKind as StdErrorKind, Result as StdResult},
    sync::{Arc, OnceLock},
    time::{Duration, Instant},
};
use tokio::{
    sync::{Mutex, Semaphore},
    time::Instant as TimeInstant,
};
use tracing::{info, instrument, Instrument};

#[derive(Clone)]
struct ScopedLogService {
    control: Arc<dyn ScopedLogging>,
    targets: Arc<dyn ScopedLogTargets>,
    readiness: Shared<dyn ApplicationReadiness>,
}

impl ScopedLogService {
    async fn require_target(&self, scope: LogOverrideScope) -> WebResult<()> {
        if !self.readiness.is_ready() {
            return Err(StorageError::StorageUnavailable.into());
        }
        let (entity, exists) = match scope {
            LogOverrideScope::App(id) => (EntityType::App, self.targets.app_exists(id).await?),
            LogOverrideScope::Channel(id) => {
                (EntityType::Channel, self.targets.channel_exists(id).await?)
            }
            LogOverrideScope::Global => return Ok(()),
        };
        if !exists {
            return Err(WebError::NotFound(entity.to_string()));
        }
        Ok(())
    }
}

struct BrandingReads {
    repository: Arc<dyn BrandingReader>,
    readiness: Shared<dyn ApplicationReadiness>,
}

impl BrandingReads {
    fn repository(&self) -> Result<&dyn BrandingReader, StorageError> {
        if self.readiness.is_ready() {
            Ok(self.repository.as_ref())
        } else {
            Err(StorageError::StorageUnavailable)
        }
    }
}

/// Ready HTTP workers read driver projections from the installed catalogue.
struct DriverReads {
    reader: Arc<dyn DriverReader>,
    readiness: Shared<dyn ApplicationReadiness>,
}

impl DriverReads {
    fn repository(&self) -> Result<&dyn DriverReader, StorageError> {
        if self.readiness.is_ready() {
            Ok(self.reader.as_ref())
        } else {
            Err(StorageError::StorageUnavailable)
        }
    }
}

/// The one installed template source made available to ready Web workers.
struct DriverTemplateReads {
    reader: Arc<dyn DriverTemplateReader>,
    readiness: Shared<dyn ApplicationReadiness>,
}

impl DriverTemplateReads {
    fn repository(&self) -> Result<&dyn DriverTemplateReader, StorageError> {
        if self.readiness.is_ready() {
            Ok(self.reader.as_ref())
        } else {
            Err(StorageError::StorageUnavailable)
        }
    }
}

/// Management services shared by every HTTP worker.
pub struct ManagementServices {
    paths: RuntimePaths,
    streams: Arc<Streams>,
    permissions: Arc<dyn PermChecker>,
    router_prefix: String,
    driver_commands: Arc<dyn DriverRuntimeCmd>,
    southward: Arc<dyn SouthwardManager>,
    channel_commands: Arc<dyn ChannelRuntimeCmd>,
    device_commands: Arc<dyn DeviceRuntimeCmd>,
    point_commands: Arc<dyn PointRuntimeCmd>,
    action_commands: Arc<dyn ActionRuntimeCmd>,
    control_operations: Arc<dyn ControlOperations>,
    app_commands: Arc<dyn AppRuntimeCmd>,
    plugin_commands: Arc<dyn PluginRuntimeCmd>,
    northward: Arc<dyn NorthwardManager>,
    runtime_quotas: Arc<dyn RuntimeQuotas>,
    authentication: Arc<dyn AuthenticationAuthority>,
    control_bindings: Arc<dyn ControlBindingReader>,
    control_history: Arc<dyn ControlHistoryReader>,
    quota_alarm_reader: Arc<dyn QuotaAlarmReader>,
    quota_alarm_writer: Arc<dyn QuotaAlarmWriter>,
    app_reads: AppReads,
    plugins: PluginCatalog,
    driver_registrations: Arc<dyn DriverRegistrationStore>,
    configuration_conflicts: Arc<dyn ConfigurationConflicts>,
    topology: TopologyReads,
    app_queue_reader: Arc<dyn AppQueueReader>,
    quota_changes: QuotaChanges,
    readiness: Shared<dyn ApplicationReadiness>,
    user_profiles: UserProfileReads,
    capabilities: Arc<dyn Capabilities>,
    engineering: Arc<dyn Engineering>,
    engineering_publication: Arc<dyn EngineeringPublication>,
    metrics: Arc<dyn MetricsSource>,
    runtime_observation: Arc<dyn RuntimeObservationPort>,
    /// Process-wide bounded shared body cache for monitor WS fan-out.
    monitor_body_cache: Arc<SharedWsBodyCache>,
    /// The subscription mutation capability used by its HTTP handlers.
    app_subscriptions: Arc<dyn AppSubRuntimeCmd>,
    /// Log override leases are owned by the original installed controller.
    scoped_logging: ScopedLogService,
    /// Keyed continuation authority for the lifetime of this Web server.
    history_cursor: HistoryCursorCodec,
    native_uploads: Arc<Semaphore>,
    native_max_image_bytes: u64,
    /// HTTP upload buffers are admitted before consuming multipart payloads.
    engineering_uploads: Arc<Semaphore>,
    /// A slow multipart stream cannot retain an upload slot indefinitely.
    engineering_upload_timeout_ms: u64,
}

impl ManagementServices {
    /// Preserve the original ready-only storage admission before an alarm catalogue read.
    fn quota_alarm_reader(&self) -> WebResult<&dyn QuotaAlarmReader> {
        if !self.readiness.is_ready() {
            return Err(StorageError::StorageUnavailable.into());
        }
        Ok(self.quota_alarm_reader.as_ref())
    }

    fn quota_alarm_writer(&self) -> WebResult<&dyn QuotaAlarmWriter> {
        if !self.readiness.is_ready() {
            return Err(StorageError::StorageUnavailable.into());
        }
        Ok(self.quota_alarm_writer.as_ref())
    }

    fn app_queue_reader(&self) -> WebResult<&dyn AppQueueReader> {
        if !self.readiness.is_ready() {
            return Err(StorageError::StorageUnavailable.into());
        }
        Ok(self.app_queue_reader.as_ref())
    }

    fn driver_registrations(&self) -> Result<&dyn DriverRegistrationStore, StorageError> {
        if self.readiness.is_ready() {
            Ok(self.driver_registrations.as_ref())
        } else {
            Err(StorageError::StorageUnavailable)
        }
    }

    fn configuration_conflicts(&self) -> Result<&dyn ConfigurationConflicts, StorageError> {
        if self.readiness.is_ready() {
            Ok(self.configuration_conflicts.as_ref())
        } else {
            Err(StorageError::StorageUnavailable)
        }
    }

    fn read_quota_changes(&self) -> WebResult<&QuotaChanges> {
        if !self.readiness.is_ready() {
            return Err(StorageError::StorageUnavailable.into());
        }
        Ok(&self.quota_changes)
    }
}

/// NGWebServer handles the web server initialization and management
pub struct NGWebServer {
    tasks: ProcessTasks,
    inspection: Shared<dyn ProcessInspectionSource>,
    workers: WorkerReadiness,
    settings: Settings,
    startup: StartupContext,
    readiness: Shared<dyn ApplicationReadiness>,
    permissions: Arc<dyn PermChecker>,
    authentication: Arc<dyn AuthenticationAuthority>,
    driver_commands: Arc<dyn DriverRuntimeCmd>,
    southward: Arc<dyn SouthwardManager>,
    channel_commands: Arc<dyn ChannelRuntimeCmd>,
    device_commands: Arc<dyn DeviceRuntimeCmd>,
    point_commands: Arc<dyn PointRuntimeCmd>,
    action_commands: Arc<dyn ActionRuntimeCmd>,
    engineering: Arc<dyn Engineering>,
    engineering_publication: Arc<dyn EngineeringPublication>,
    control_operations: Arc<dyn ControlOperations>,
    app_commands: Arc<dyn AppRuntimeCmd>,
    plugin_commands: Arc<dyn PluginRuntimeCmd>,
    app_subscriptions: Arc<dyn AppSubRuntimeCmd>,
    northward: Arc<dyn NorthwardManager>,
    capabilities: Arc<dyn Capabilities>,
    metrics: Arc<dyn MetricsSource>,
    runtime_observation: Arc<dyn RuntimeObservationPort>,
    monitor_body_cache: Arc<SharedWsBodyCache>,
    runtime_quotas: Arc<dyn RuntimeQuotas>,
    branding: Arc<dyn BrandingWriter>,
    branding_reader: Arc<dyn BrandingReader>,
    menu_reader: Arc<dyn MenuReader>,
    app_sub_reader: Arc<dyn AppSubReader>,
    action_reader: Arc<dyn ActionReader>,
    configuration_conflicts: Arc<dyn ConfigurationConflicts>,
    topology_reader: Arc<dyn TopologyReader>,
    role_reader: Arc<dyn RoleReader>,
    user_profile_reader: Arc<dyn UserProfileReader>,
    role_code_conflicts: Arc<dyn RoleCodeConflicts>,
    control_bindings: Arc<dyn ControlBindingReader>,
    control_history: Arc<dyn ControlHistoryReader>,
    quota_alarm_reader: Arc<dyn QuotaAlarmReader>,
    quota_alarm_writer: Arc<dyn QuotaAlarmWriter>,
    app_reader: Arc<dyn AppReader>,
    app_reference_reader: Arc<dyn AppReferenceReader>,
    plugin_reader: Arc<dyn PluginReader>,
    plugin_artifacts: Arc<dyn PluginArtifactReader>,
    plugin_registrations: Arc<dyn PluginRegistrationStore>,
    driver_template_reader: Arc<dyn DriverTemplateReader>,
    driver_reader: Arc<dyn DriverReader>,
    driver_registrations: Arc<dyn DriverRegistrationStore>,
    app_queue_reader: Arc<dyn AppQueueReader>,
    quota_changes: QuotaChanges,
    host_logging: Arc<dyn HostLogging>,
    scoped_logging: ScopedLogService,
    streams: Arc<Streams>,
    server: Mutex<ServerLifecycle>,
    api: Shared<Owner>,
    quota_api: Shared<Owner>,
    ui: Option<UiPreparation>,
    tls: Option<TlsOwner>,
    template_import: OnceLock<Data<Service>>,
    network_starter: Arc<dyn NetworkStarter>,
    /// Keep the native socket's real close authority after the HTTP factory retires.
    network: Mutex<Option<Arc<dyn NetworkManagement>>>,
}

enum ServerLifecycle {
    Prepared,
    Starting,
    Running(ServerOwner),
    StartFailed,
    Stopped {
        failure: Option<Arc<WebShutdownFailure>>,
    },
}

#[derive(Debug)]
struct WebShutdownFailure {
    ui: Option<Arc<UiFailure>>,
    tls: Option<Arc<TlsError>>,
    listener: Option<NGError>,
    streams: Option<NGError>,
}

impl Display for WebShutdownFailure {
    fn fmt(&self, output: &mut Formatter<'_>) -> FmtResult {
        let mut separated = false;
        if let Some(error) = &self.ui {
            write!(output, "UI preparation drain failed: {error}")?;
            separated = true;
        }
        if let Some(error) = &self.tls {
            if separated {
                output.write_str("; ")?;
            }
            write!(output, "TLS identity drain failed: {error}")?;
            separated = true;
        }
        if let Some(error) = &self.listener {
            if separated {
                output.write_str("; ")?;
            }
            write!(output, "HTTP listener drain failed: {error}")?;
            separated = true;
        }
        if let Some(error) = &self.streams {
            if separated {
                output.write_str("; ")?;
            }
            write!(output, "WebSocket drain failed: {error}")?;
            separated = true;
        }
        if !separated {
            output.write_str("Web shutdown failed")?;
        }
        Ok(())
    }
}

impl Error for WebShutdownFailure {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        self.ui
            .as_ref()
            .map(|error| error.as_ref() as &dyn Error)
            .or_else(|| self.tls.as_ref().map(|error| error.as_ref() as &dyn Error))
            .or_else(|| self.listener.as_ref().map(|error| error as &dyn Error))
            .or_else(|| self.streams.as_ref().map(|error| error as &dyn Error))
    }
}

/// Retaining the join handle makes repeated or cancelled shutdown waits observable.
struct ServerOwner {
    handle: ServerHandle,
    task: Option<TaskTicket<NGError>>,
    cancellation: Cancellation,
    failure: Option<Arc<NGError>>,
}

impl NGWebServer {
    /// Confirm that each actual HTTP worker can run a challenge on its own executor.
    pub async fn check_responsive(&self, until: TimeInstant) -> StdResult<()> {
        self.workers.check(self.settings.web.workers, until).await
    }

    /// Create and configure the HTTP server
    async fn create_server(
        &self,
        ui: Option<Data<UiService>>,
        tls_config: Option<Arc<ServerConfig>>,
        workers: WorkerReadiness,
    ) -> NGResult<(Server, usize)> {
        let settings = &self.settings;
        let startup = &self.startup;
        startup.check()?;
        let json_limits = ApiJsonLimits::try_from(settings)?;
        self.api.bind_management_policy(json_limits.management)?;
        self.quota_api
            .bind_management_policy(json_limits.management)?;
        let template_import = Data::new(Service::new(
            settings.web.template_import,
            self.api.allocation_budget(),
        )?);
        self.template_import
            .set(template_import.clone())
            .map_err(|_| {
                NGError::InvalidStateError(
                    "The original template service is already installed".into(),
                )
            })?;
        // Initialize RBAC rules before starting the server
        api::init_rbac_rules(&settings.web.router_prefix, self.permissions.as_ref())
            .await
            .map_err(|e| NGError::from(format!("Failed to initialize RBAC rules: {e}")))?;

        let addr = format!("{}:{}", settings.web.host, settings.web.port);
        let router_prefix = settings.web.router_prefix.clone();
        let worker_count = settings.web.workers;
        let cors_config = settings.web.cors.clone();

        let ui_enabled = ui.is_some();

        let state = Data::new(ManagementServices {
            paths: self.settings.paths().clone(),
            streams: Arc::clone(&self.streams),
            permissions: Arc::clone(&self.permissions),
            router_prefix: router_prefix.clone(),
            native_uploads: Arc::new(Semaphore::new(
                settings.general.native_libraries.max_concurrent_loads,
            )),
            native_max_image_bytes: settings.general.native_libraries.max_image_bytes,
            engineering_uploads: Arc::new(Semaphore::new(settings.general.engineering.max_jobs)),
            engineering_upload_timeout_ms: settings.general.engineering.request_timeout_ms,
            driver_commands: Arc::clone(&self.driver_commands),
            southward: Arc::clone(&self.southward),
            channel_commands: Arc::clone(&self.channel_commands),
            device_commands: Arc::clone(&self.device_commands),
            point_commands: Arc::clone(&self.point_commands),
            action_commands: Arc::clone(&self.action_commands),
            control_operations: Arc::clone(&self.control_operations),
            app_commands: Arc::clone(&self.app_commands),
            plugin_commands: Arc::clone(&self.plugin_commands),
            northward: Arc::clone(&self.northward),
            runtime_quotas: Arc::clone(&self.runtime_quotas),
            authentication: Arc::clone(&self.authentication),
            control_bindings: Arc::clone(&self.control_bindings),
            control_history: Arc::clone(&self.control_history),
            quota_alarm_reader: Arc::clone(&self.quota_alarm_reader),
            quota_alarm_writer: Arc::clone(&self.quota_alarm_writer),
            plugins: PluginCatalog::new(
                Arc::clone(&self.plugin_reader),
                Arc::clone(&self.plugin_artifacts),
                Arc::clone(&self.plugin_registrations),
                self.readiness.clone(),
            ),
            driver_registrations: Arc::clone(&self.driver_registrations),
            configuration_conflicts: Arc::clone(&self.configuration_conflicts),
            topology: TopologyReads::new(Arc::clone(&self.topology_reader), self.readiness.clone()),
            app_reads: AppReads::new(
                Arc::clone(&self.app_reader),
                Arc::clone(&self.app_reference_reader),
                self.readiness.clone(),
            ),
            app_queue_reader: Arc::clone(&self.app_queue_reader),
            quota_changes: self.quota_changes.clone(),
            readiness: self.readiness.clone(),
            user_profiles: UserProfileReads::new(
                Arc::clone(&self.user_profile_reader),
                self.readiness.clone(),
            ),
            capabilities: Arc::clone(&self.capabilities),
            engineering: Arc::clone(&self.engineering),
            engineering_publication: Arc::clone(&self.engineering_publication),
            metrics: Arc::clone(&self.metrics),
            runtime_observation: Arc::clone(&self.runtime_observation),
            monitor_body_cache: Arc::clone(&self.monitor_body_cache),
            app_subscriptions: Arc::clone(&self.app_subscriptions),
            scoped_logging: self.scoped_logging.clone(),
            history_cursor: HistoryCursorCodec::generate()?,
        });

        // The same Web native registry retains cold-file/provider initialization through real join.
        // Ordinary NetworkService initialization failures still use the existing degraded mode.
        let network_starter = Arc::clone(&self.network_starter);
        let probe = settings.general.network_probe.clone();
        let status = settings.general.network_status;
        let services = settings.general.network_service.clone();
        let bus = settings.general.network_bus;
        let initialized = Owner::startup_native(&self.api, startup.clone(), move |witness, _| {
            witness.check().map_err(|_| StdErrorKind::Interrupted)?;
            Ok(network_starter.start_network(NetworkStart {
                startup: &witness,
                probe: &probe,
                status,
                services: &services,
                bus,
            }))
        })
        .await;
        startup.check()?;
        let initialized = initialized.map_err(NGError::from)?;
        let network_service: Option<Data<dyn NetworkManagement>> = match initialized {
            Ok(svc) => {
                // The cold initializer has really joined. Reuse its registry sequentially,
                // including when the configured native capacity is exactly one.
                let warmed = match Owner::startup_input(&self.api, startup.clone()) {
                    Ok(input) => svc.capabilities(input).await,
                    Err(error) => Err(NGError::from(error)),
                };
                match warmed {
                    Ok(caps) => {
                        tracing::info!(
                            platform = ?caps.platform,
                            nm_available = caps.network_manager_available,
                            can_wifi = caps.can_scan_wifi,
                            can_ap = caps.can_manage_ap,
                            "Platform capabilities detected"
                        );
                        #[cfg(target_os = "linux")]
                        match svc.ap_status(&caps.context()).await {
                            Ok(status) => tracing::info!(
                                active = status.active,
                                "AP startup state observed through the original native owner"
                            ),
                            Err(error) => {
                                tracing::warn!(%error, "Original startup AP state observation failed")
                            }
                        }
                    }
                    Err(error) => {
                        tracing::warn!(%error, "Failed to detect platform capabilities on startup")
                    }
                }
                startup.check()?;
                *self.network.lock().await = Some(Arc::clone(&svc));
                Some(Data::from(svc))
            }
            Err(e) => {
                tracing::warn!("Network service initialization failed (degraded mode): {e}");
                None
            }
        };

        startup.check()?;
        let api = self.api.clone();
        let quota_api = self.quota_api.clone();
        let readiness = self.readiness.clone();
        let driver_reads = Data::new(DriverReads {
            reader: Arc::clone(&self.driver_reader),
            readiness: readiness.clone(),
        });
        let driver_templates = Data::new(DriverTemplateReads {
            reader: Arc::clone(&self.driver_template_reader),
            readiness: readiness.clone(),
        });
        let settings_read = Data::new(SettingsRead::new(settings, readiness.clone()));
        let branding = Data::new(BrandingWrites::new(
            Arc::clone(&self.branding),
            readiness.clone(),
        ));
        let branding_reads = Data::new(BrandingReads {
            repository: Arc::clone(&self.branding_reader),
            readiness: readiness.clone(),
        });
        let menu_reads = Data::new(MenuReads::new(
            Arc::clone(&self.menu_reader),
            readiness.clone(),
        ));
        let action_reads = Data::new(ActionReads::new(
            Arc::clone(&self.action_reader),
            readiness.clone(),
        ));
        let app_sub_reads = Data::new(AppSubReads::new(
            Arc::clone(&self.app_sub_reader),
            readiness.clone(),
        ));
        let role_reads = Data::new(RoleReads::new(
            Arc::clone(&self.role_reader),
            readiness.clone(),
        ));
        let role_codes = Data::new(RoleCodePreflight::new(
            Arc::clone(&self.role_code_conflicts),
            readiness.clone(),
        ));
        let logging = Data::new(LoggingAccess::new(
            Arc::clone(&self.host_logging),
            readiness.clone(),
        ));
        let original = api.allocation_budget().clone();
        let inspection = self.inspection.clone();
        let mut server = HttpServer::new(move || {
            let mut app = App::new()
                .app_data(state.clone())
                .app_data(template_import.clone())
                .app_data(driver_reads.clone())
                .app_data(driver_templates.clone())
                .app_data(readiness.clone())
                .app_data(inspection.clone())
                .app_data(branding_reads.clone())
                .app_data(menu_reads.clone())
                .app_data(action_reads.clone())
                .app_data(app_sub_reads.clone())
                .app_data(role_reads.clone())
                .app_data(role_codes.clone())
                .app_data(api.clone());

            if let Some(ref ns) = network_service {
                app = app.app_data(ns.clone());
            }

            if let Some(service) = &ui {
                app = app.app_data(service.clone());
            }

            let settings_read = settings_read.clone();
            let branding = branding.clone();
            let logging = logging.clone();
            let app = app
                .wrap(middleware(&cors_config))
                .wrap(Logger::default())
                .wrap(NormalizePath::trim())
                .wrap(workers.clone())
                .configure(health::configure);
            let mut products = web::scope("")
                .wrap(actix_web_middleware::from_fn(
                    middleware_lifecycle::require_ready,
                ))
                .configure(api::configure_public_routes)
                .service(boot::quota_management_scope(
                    &router_prefix,
                    quota_api.clone(),
                    json_limits.management,
                    settings_read.clone(),
                ))
                .service(
                    web::scope(&router_prefix)
                        .app_data(json_limits.management)
                        .wrap(actix_web_middleware::from_fn(ingress::bind_output))
                        .wrap(Compress::default())
                        .wrap(actix_web_middleware::from_fn(ingress::capture_arrival))
                        .configure(move |cfg| {
                            boot::configure_routes(
                                cfg,
                                json_limits,
                                settings_read,
                                branding,
                                logging,
                            )
                        }),
                );

            if ui_enabled {
                products = products.configure(static_ui::configure_ui_routes);
            }
            app.service(products)
        })
        .on_connect(move |_, extensions| {
            extensions.insert(original.clone());
        })
        .workers(worker_count)
        .worker_max_blocking_threads(settings.web.worker_max_blocking_threads)
        .disable_signals();

        startup.check()?;
        if let (Some(port), Some(config)) = (settings.web.tls.port(), tls_config) {
            let https_addr = format!("{}:{port}", settings.web.host);
            server = server
                .bind_rustls_0_23(&https_addr, config.as_ref().clone())
                .map_err(|error| NGError::from(format!("Failed to bind HTTPS server: {error}")))?;
        }

        startup.check()?;
        // Bind HTTP server
        server = server
            .bind(&addr)
            .map_err(|e| NGError::from(format!("Failed to bind HTTP server to {addr}: {e}")))?;

        startup.check()?;
        let services = server
            .addrs()
            .len()
            .checked_mul(worker_count)
            .filter(|count| *count > 0)
            .ok_or_else(|| {
                NGError::ConfigurationError("invalid HTTP listener/worker count".into())
            })?;
        Ok((server.run(), services))
    }
}

impl NGWebServer {
    /// Share the original HTTP owner with the application quota observer.
    pub fn http_ingress_quota_source(&self) -> Option<Shared<dyn HttpIngressQuotaSource>> {
        Some(Shared::map(self.api.clone(), |owner| {
            owner as &dyn HttpIngressQuotaSource
        }))
    }

    /// Share independently owned quota-management admission.
    pub fn quota_management_source(&self) -> Option<Shared<dyn QuotaManagementSource>> {
        Some(Shared::map(self.quota_api.clone(), |owner| {
            owner as &dyn QuotaManagementSource
        }))
    }
}

impl NGWebServer {
    /// Prepare HTTP with the original typed application services.
    pub fn new(
        settings: &Settings,
        perm_checker: Arc<dyn PermChecker>,
        branding: Arc<dyn BrandingWriter>,
        host_logging: Arc<dyn HostLogging>,
        context: WebStartup,
    ) -> NGResult<Arc<Self>> {
        let WebStartup {
            infrastructure:
                WebInfrastructure {
                    memory,
                    tasks,
                    readiness,
                    inspection,
                    startup,
                    execution,
                    network_starter,
                    quota_changes,
                },
            identity:
                WebIdentity {
                    authentication,
                    role_reader,
                    user_profile_reader,
                    role_code_conflicts,
                },
            southward:
                WebSouthward {
                    driver_commands,
                    southward,
                    driver_template_reader,
                    driver_reader,
                    driver_registrations,
                },
            configuration:
                WebConfiguration {
                    channel_commands,
                    device_commands,
                    point_commands,
                    action_commands,
                    engineering,
                    engineering_publication,
                    action_reader,
                    configuration_conflicts,
                    topology_reader,
                },
            control:
                WebControl {
                    control_operations,
                    control_binding_reader,
                    control_history_reader,
                },
            alarm:
                WebAlarm {
                    quota_alarm_reader,
                    quota_alarm_writer,
                },
            northward:
                WebNorthward {
                    app_commands,
                    plugin_commands,
                    app_subscriptions,
                    northward,
                    app_sub_reader,
                    app_reader,
                    app_reference_reader,
                    plugin_reader,
                    plugin_artifacts,
                    plugin_registrations,
                    app_queue_reader,
                },
            management:
                WebManagement {
                    capabilities,
                    metrics,
                    runtime_observation,
                    runtime_quotas,
                    scoped_logging,
                    scoped_log_targets,
                    branding_reader,
                    menu_reader,
                },
        } = context;
        startup.check()?;
        settings.web.validate_json_limits()?;
        execution.ensure_current().map_err(|error| {
            NGError::ConfigurationError(format!(
                "HTTP preparation requires its original runtime: {error}"
            ))
        })?;
        let quota_api =
            Owner::new_quota_management(&execution, startup.cancellation.clone(), &memory)
                .map_err(|error| {
                    NGError::ConfigurationError(format!(
                        "Resource quota management admission preparation failed: {error}"
                    ))
                })?;
        let api = Owner::new(
            execution,
            startup.cancellation.clone(),
            settings.web.max_pending_requests,
            settings.web.workers,
        )
        .map_err(|error| {
            NGError::ConfigurationError(format!("HTTP admission preparation failed: {error}"))
        })?;
        let streams = Streams::new(
            settings.web.authentication.clone(),
            Duration::from_millis(settings.general.shutdown_timeout_ms),
        )?;
        let monitor_body_cache = Arc::new(
            SharedWsBodyCache::new(api.allocation_budget(), 16 * 1024 * 1024).map_err(|error| {
                NGError::ConfigurationError(format!("Monitor cache admission failed: {error}"))
            })?,
        );
        let ui = if settings.web.ui.enabled {
            Some(UiPreparation::new(settings, &startup, &memory)?)
        } else {
            None
        };
        let tls = TlsOwner::new(&settings.web.tls, &startup, &memory)
            .map_err(|error| NGError::StdError(Box::new(error)))?;
        let scoped_logging = ScopedLogService {
            control: scoped_logging,
            targets: scoped_log_targets,
            readiness: readiness.clone(),
        };
        Ok(Arc::new(Self {
            tasks,
            inspection,
            workers: WorkerReadiness::new(api.allocation_budget(), settings.web.workers)?,
            settings: settings.clone(),
            startup,
            readiness,
            permissions: perm_checker,
            authentication,
            driver_commands,
            southward,
            channel_commands,
            device_commands,
            point_commands,
            action_commands,
            engineering,
            engineering_publication,
            control_operations,
            app_commands,
            plugin_commands,
            app_subscriptions,
            northward,
            capabilities,
            metrics,
            runtime_observation,
            monitor_body_cache,
            runtime_quotas,
            branding,
            branding_reader,
            menu_reader,
            app_sub_reader,
            action_reader,
            configuration_conflicts,
            topology_reader,
            role_reader,
            user_profile_reader,
            role_code_conflicts,
            control_bindings: control_binding_reader,
            control_history: control_history_reader,
            quota_alarm_reader,
            quota_alarm_writer,
            app_reader,
            app_reference_reader,
            plugin_reader,
            plugin_artifacts,
            plugin_registrations,
            driver_template_reader,
            driver_reader,
            driver_registrations,
            app_queue_reader,
            quota_changes,
            host_logging,
            scoped_logging,
            streams,
            server: Mutex::new(ServerLifecycle::Prepared),
            api,
            quota_api,
            ui,
            tls,
            template_import: OnceLock::new(),
            network_starter,
            network: Mutex::new(None),
        }))
    }
}

#[async_trait]
impl WebServer for NGWebServer {
    #[instrument(name = "start-web-server", skip_all)]
    async fn start(&self) -> NGResult<()> {
        let mut owner_state = self.server.lock().await;
        if !matches!(*owner_state, ServerLifecycle::Prepared) {
            return Err(NGError::InvalidStateError(
                "Web server is not prepared for its first activation".into(),
            ));
        }
        self.startup.check()?;
        *owner_state = ServerLifecycle::Starting;
        let ui = match &self.ui {
            Some(owner) => match owner.prepare().await {
                Ok(service) => Some(service),
                Err(error) => {
                    *owner_state = ServerLifecycle::StartFailed;
                    return Err(NGError::StdError(Box::new(error)));
                }
            },
            None => None,
        };
        let tls_config = match &self.tls {
            Some(tls) => match tls.prepare().await {
                Ok(config) => Some(config),
                Err(error) => {
                    *owner_state = ServerLifecycle::StartFailed;
                    return Err(NGError::StdError(Box::new(error)));
                }
            },
            None => None,
        };
        let workers = self.workers.clone();
        let (server, services) = match self.create_server(ui, tls_config, workers.clone()).await {
            Ok(server) => server,
            Err(error) => {
                *owner_state = ServerLifecycle::StartFailed;
                return Err(error);
            }
        };
        let owner = match ServerOwner::new(server, self.startup.cancellation.clone(), &self.tasks) {
            Ok(owner) => owner,
            Err(error) => {
                *owner_state = ServerLifecycle::StartFailed;
                return Err(error);
            }
        };
        *owner_state = ServerLifecycle::Running(owner);
        drop(owner_state);
        workers.wait(services, &self.startup).await
    }

    fn websocket_quota_source(&self) -> Option<Arc<dyn WebSocketQuotaSource>> {
        let source = Arc::clone(&self.streams);
        Some(source)
    }

    fn web_ui_quota_source(&self) -> Option<Arc<dyn WebUiQuotaSource>> {
        self.ui.as_ref().map(UiPreparation::quota_source)
    }

    fn web_tls_quota_source(&self) -> Option<Arc<dyn WebTlsQuotaSource>> {
        self.tls.as_ref().map(TlsOwner::quota_source)
    }

    fn web_template_quota_source(&self) -> Option<Arc<dyn WebTemplateQuotaSource>> {
        self.template_import
            .get()
            .map(|service| service.clone().into_inner() as Arc<dyn WebTemplateQuotaSource>)
    }

    #[instrument(name = "web-server-stop", skip_all)]
    async fn stop(&self, deadline: Instant) -> RetirementReport {
        info!("Stopping web server");
        self.streams.cancel.cancel();
        self.api.begin_stop();
        self.quota_api.begin_stop();
        if let Some(service) = self.template_import.get() {
            service.retire_admission();
        }
        // Revoke preparation before waiting for start's server mutex.
        if let Some(ui) = &self.ui {
            ui.cancel_stop();
        }
        if let Some(tls) = &self.tls {
            tls.cancel_stop();
        }
        let mut lifecycle = self.server.lock().await;
        let (service_result, api_result, quota_result) = tokio::join!(
            lifecycle.drain(self.ui.as_ref(), self.tls.as_ref(), &self.streams),
            self.api.stop(),
            self.quota_api.stop(),
        );
        let api_result = match (api_result, quota_result) {
            (Ok(()), Ok(())) => Ok(()),
            (Err(error), Ok(())) => Err(NGError::StdError(Box::new(error))),
            (Ok(()), Err(error)) => Err(NGError::ShutdownError(format!(
                "Resource quota management work drain failed: {error}"
            ))),
            (Err(api), Err(quota)) => Err(NGError::ShutdownError(format!(
                "HTTP work drain failed: {api}; resource quota management work drain failed: {quota}"
            ))),
        };
        // Request/native joins precede native socket retirement so accepted compensation can finish.
        let network_result = match self.network.lock().await.as_ref() {
            Some(network) => network.retire(deadline).await,
            None => Ok(()),
        };
        let result = match (service_result, api_result) {
            (Ok(()), Ok(())) => Ok(()),
            (Err(error), Ok(())) => Err(error),
            (Ok(()), Err(error)) => Err(error),
            (Err(service), Err(api)) => Err(NGError::ShutdownError(format!(
                "{service}; admitted HTTP work drain failed: {api}"
            ))),
        };
        let result = match (result, network_result) {
            (Ok(()), Ok(())) => Ok(()),
            (Err(error), Ok(())) | (Ok(()), Err(error)) => Err(error),
            (Err(service), Err(network)) => Err(NGError::ShutdownError(format!(
                "{service}; native network transport retirement failed: {network}"
            ))),
        };
        let database_use = match &*lifecycle {
            _ if !self.api.is_retired() || !self.quota_api.is_retired() => DatabaseUse::Unconfirmed,
            ServerLifecycle::Stopped { failure: None } => DatabaseUse::Retired,
            ServerLifecycle::Stopped {
                failure: Some(failure),
            } if failure.listener.is_none() && failure.streams.is_none() => DatabaseUse::Retired,
            _ => DatabaseUse::Unconfirmed,
        };
        // Pure UI preparation has no SQL capability. Preserve its original failure
        // while confirming the real HTTP/request and stream owners independently.
        RetirementReport {
            result,
            database_use,
        }
    }
}

impl ServerLifecycle {
    /// All three owners retain their real work through a cancelled drain waiter.
    async fn drain(
        &mut self,
        ui: Option<&UiPreparation>,
        tls: Option<&TlsOwner>,
        streams: &Streams,
    ) -> NGResult<()> {
        if let Self::Stopped { failure } = self {
            return match failure {
                Some(failure) => Err(NGError::StdError(Box::new(Arc::clone(failure)))),
                None => Ok(()),
            };
        }
        let transport = async {
            if let Self::Running(owner) = &*self {
                owner.handle.pause().await;
            }
            let streams_result = streams.stop().await;
            let listener_result = match self {
                Self::Running(owner) => owner.drain().await,
                _ => Ok(()),
            };
            (listener_result, streams_result)
        };
        let prepare = async {
            match ui {
                Some(ui) => ui.stop().await,
                None => Ok(()),
            }
        };
        // Pause accepts while keeping the existing transport alive for the bounded stream drain.
        let identity = async {
            match tls {
                Some(tls) => tls.stop().await,
                None => Ok(()),
            }
        };
        let ((listener_result, streams_result), ui_result, tls_result) =
            tokio::join!(biased; transport, prepare, identity);
        let failure = match (
            ui_result.err(),
            tls_result.err(),
            listener_result.err(),
            streams_result.err(),
        ) {
            (None, None, None, None) => None,
            (ui, tls, listener, streams) => Some(Arc::new(WebShutdownFailure {
                ui,
                tls,
                listener,
                streams,
            })),
        };
        *self = Self::Stopped {
            failure: failure.as_ref().map(Arc::clone),
        };
        match failure {
            Some(failure) => Err(NGError::StdError(Box::new(failure))),
            None => {
                info!("Web server stopped successfully");
                Ok(())
            }
        }
    }
}

impl ServerOwner {
    /// Observe actual I/O termination and revoke the original process on every exit.
    fn new(server: Server, cancellation: Cancellation, tasks: &ProcessTasks) -> NGResult<Self> {
        let handle = server.handle();
        let task = tasks.resident(TaskRole::HttpServer, StartupStage::WebStart, move || {
            async move { server.await.map_err(NGError::IoError) }.in_current_span()
        })?;
        Ok(Self {
            handle,
            task: Some(task),
            cancellation,
            failure: None,
        })
    }

    /// Keep the actual task and typed failure through cancelled or repeated drains.
    async fn drain(&mut self) -> NGResult<()> {
        if let Some(task) = &self.task {
            task.expect_stop();
            self.cancellation.cancel();
            self.handle.stop(true).await;
            if let Err(error) = task.wait().await {
                self.failure = Some(Arc::new(NGError::StdError(Box::new(error))));
            }
            self.task = None;
        }
        if let Some(failure) = &self.failure {
            return Err(NGError::StdError(Box::new(Arc::clone(failure))));
        }
        Ok(())
    }
}
