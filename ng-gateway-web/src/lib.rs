//! Web server module for the NG Gateway application
#[macro_use]
mod ingress;
pub(crate) mod api;
mod capability;
mod extractors;
mod middleware;
mod rbac;
mod static_ui;
mod streams;
mod tls;
mod validation;

use actix_web::{
    dev::{Server, ServerHandle},
    middleware::{Compress, Logger, NormalizePath},
    web::{self, Data},
    App, HttpServer,
};
use async_trait::async_trait;
use ingress::ApiJsonLimits;
use middleware::cors::middleware;
use ng_gateway_core::network::service::NetworkService;
use ng_gateway_error::{NGError, NGResult};
use ng_gateway_models::{
    domain::resource_quota::{
        web_http_ingress::{HttpIngressQuotaSource, QuotaManagementSource},
        web_template_transport::WebTemplateQuotaSource,
        web_tls::WebTlsQuotaSource,
        web_ui_preparation::WebUiQuotaSource,
        websocket_admission::WebSocketQuotaSource,
    },
    settings::Settings,
    Gateway, PermChecker, WebServer,
};
use ng_gateway_runtime::{allocation::Shared, execution::RuntimeContext};
use static_ui::{error::UiFailure, preparation::UiPreparation, UiService};
use std::{
    error::Error,
    fmt,
    sync::{Arc, OnceLock},
    time::Instant,
};
use tokio::sync::Mutex;
use tracing::{info, instrument, Instrument};
use validation::{manager::ValidationManager, prelude::create_default_manager, EntityValidator};

/// Shared application state
#[derive(Clone)]
pub struct AppState {
    streams: Arc<streams::Streams>,
    permissions: Arc<dyn PermChecker>,
    router_prefix: String,
    validator: Arc<ValidationManager>,
    gateway: Arc<dyn Gateway>,
    native_uploads: Arc<tokio::sync::Semaphore>,
    native_max_image_bytes: u64,
    /// HTTP upload buffers are admitted before consuming multipart payloads.
    engineering_uploads: Arc<tokio::sync::Semaphore>,
    /// A slow multipart stream cannot retain an upload slot indefinitely.
    engineering_upload_timeout_ms: u64,
}

/// NGWebServer handles the web server initialization and management
pub struct NGWebServer {
    settings: Settings,
    startup: ng_gateway_models::lifecycle::StartupContext,
    permissions: Arc<dyn PermChecker>,
    gateway: Arc<dyn Gateway>,
    streams: Arc<streams::Streams>,
    server: Mutex<ServerLifecycle>,
    api: Shared<ingress::owner::Owner>,
    quota_api: Shared<ingress::owner::Owner>,
    ui: Option<UiPreparation>,
    tls: Option<tls::TlsOwner>,
    template_import: OnceLock<Data<api::boot::import::transport::Service>>,
    /// Keep the native socket's real close authority after the HTTP factory retires.
    network: Mutex<Option<Arc<NetworkService>>>,
    /// Every stop waiter shares the first entry's absolute deadline.
    stop_deadline: OnceLock<Instant>,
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
    tls: Option<Arc<tls::Error>>,
    listener: Option<NGError>,
    streams: Option<NGError>,
}

impl fmt::Display for WebShutdownFailure {
    fn fmt(&self, output: &mut fmt::Formatter<'_>) -> fmt::Result {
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
    task: Option<tokio::task::JoinHandle<NGResult<()>>>,
    cancellation: ng_gateway_runtime::cancellation::Cancellation,
    failure: Option<Arc<NGError>>,
}

impl NGWebServer {
    /// Create and configure the HTTP server
    async fn create_server(
        &self,
        ui: Option<Data<UiService>>,
        tls_config: Option<Arc<rustls::ServerConfig>>,
    ) -> NGResult<Server> {
        let settings = &self.settings;
        let startup = &self.startup;
        startup.check()?;
        let json_limits = ApiJsonLimits::try_from(settings)?;
        self.api.bind_management_policy(json_limits.management)?;
        self.quota_api
            .bind_management_policy(json_limits.management)?;
        let template_import = Data::new(api::boot::import::transport::Service::new(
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
        api::init_rbac_rules(&settings.web.router_prefix, Arc::clone(&self.permissions))
            .await
            .map_err(|e| NGError::from(format!("Failed to initialize RBAC rules: {e}")))?;

        // Collect and register additional validators from API modules
        let mut validation_manager = create_default_manager();
        let additional_api_validators: Vec<Arc<dyn EntityValidator>> =
            api::collect_additional_validators();
        for validator in additional_api_validators {
            validation_manager.register(validator);
        }

        let addr = format!("{}:{}", settings.web.host, settings.web.port);
        let router_prefix = settings.web.router_prefix.clone();
        let worker_count = settings.web.get_worker_count();
        let cors_config = settings.web.cors.clone();

        let ui_enabled = ui.is_some();

        let state = AppState {
            streams: Arc::clone(&self.streams),
            permissions: Arc::clone(&self.permissions),
            router_prefix: router_prefix.clone(),
            native_uploads: Arc::new(tokio::sync::Semaphore::new(
                settings.general.native_libraries.max_concurrent_loads,
            )),
            native_max_image_bytes: settings.general.native_libraries.max_image_bytes,
            engineering_uploads: Arc::new(tokio::sync::Semaphore::new(
                settings.general.engineering.max_jobs,
            )),
            engineering_upload_timeout_ms: settings.general.engineering.request_timeout_ms,
            validator: Arc::new(validation_manager),
            gateway: Arc::clone(&self.gateway),
        };

        // The same Web native registry retains cold-file/provider initialization through real join.
        // Ordinary NetworkService initialization failures still use the existing degraded mode.
        let original = self.api.allocation_budget().clone();
        let network_settings = settings.clone();
        let initialized = ingress::owner::Owner::startup_native(
            &self.api,
            startup.clone(),
            move |witness, runtime| {
                witness
                    .check()
                    .map_err(|_| std::io::ErrorKind::Interrupted)?;
                Ok(runtime.block_on(NetworkService::new(
                    original,
                    &witness,
                    &network_settings.general.network_probe,
                    network_settings.general.network_status,
                    &network_settings.general.network_service,
                    network_settings.general.network_bus,
                )))
            },
        )
        .await;
        startup.check()?;
        let initialized = initialized.map_err(NGError::from)?;
        let network_service: Option<Data<Arc<NetworkService>>> = match initialized {
            Ok(svc) => {
                // The cold initializer has really joined. Reuse its registry sequentially,
                // including when the configured native capacity is exactly one.
                let warmed = match ingress::owner::Owner::startup_input(&self.api, startup.clone())
                {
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
                let svc = Arc::new(svc);
                *self.network.lock().await = Some(Arc::clone(&svc));
                Some(Data::new(svc))
            }
            Err(e) => {
                tracing::warn!("Network service initialization failed (degraded mode): {e}");
                None
            }
        };

        startup.check()?;
        let api = self.api.clone();
        let quota_api = self.quota_api.clone();
        let original = api.allocation_budget().clone();
        let mut server = HttpServer::new(move || {
            let mut app = App::new()
                .app_data(Data::new(Arc::new(state.clone())))
                .app_data(template_import.clone())
                .app_data(api.clone());

            if let Some(ref ns) = network_service {
                app = app.app_data(ns.clone());
            }

            if let Some(service) = &ui {
                app = app.app_data(service.clone());
            }

            let mut app = app
                .wrap(middleware(&cors_config))
                .wrap(Logger::default())
                .wrap(NormalizePath::trim())
                .wrap(actix_web::middleware::from_fn(
                    middleware::lifecycle::require_ready,
                ))
                .configure(api::configure_public_routes)
                .service(api::boot::quota_management_scope(
                    &router_prefix,
                    quota_api.clone(),
                    json_limits.management,
                ))
                .service(
                    web::scope(&router_prefix)
                        .app_data(json_limits.management)
                        .wrap(actix_web::middleware::from_fn(ingress::bind_output))
                        .wrap(Compress::default())
                        .wrap(actix_web::middleware::from_fn(ingress::capture_arrival))
                        .configure(move |cfg| api::boot::configure_routes(cfg, json_limits)),
                );

            if ui_enabled {
                app = app.configure(static_ui::configure_ui_routes);
            }

            app
        })
        .on_connect(move |_, extensions| {
            extensions.insert(original.clone());
        })
        .workers(worker_count)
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
        Ok(server.run())
    }
}

#[async_trait]
impl WebServer for NGWebServer {
    fn new(
        settings: &Settings,
        perm_checker: Arc<dyn PermChecker>,
        gateway: Arc<dyn Gateway>,
        startup: ng_gateway_models::lifecycle::StartupContext,
        execution: RuntimeContext,
    ) -> NGResult<Arc<Self>> {
        startup.check()?;
        settings.web.validate_json_limits()?;
        execution.ensure_current().map_err(|error| {
            NGError::ConfigurationError(format!(
                "HTTP preparation requires its original runtime: {error}"
            ))
        })?;
        let quota_api =
            ingress::owner::Owner::new_quota_management(&execution, startup.cancellation.clone())
                .map_err(|error| {
                NGError::ConfigurationError(format!(
                    "Resource quota management admission preparation failed: {error}"
                ))
            })?;
        let api = ingress::owner::Owner::new(
            execution,
            startup.cancellation.clone(),
            settings.web.max_pending_requests,
            settings.web.get_worker_count(),
        )
        .map_err(|error| {
            NGError::ConfigurationError(format!("HTTP admission preparation failed: {error}"))
        })?;
        let streams = streams::Streams::new(
            settings.web.authentication.clone(),
            std::time::Duration::from_millis(settings.general.shutdown_timeout_ms),
        )?;
        let ui = if settings.web.ui.enabled {
            Some(UiPreparation::new(settings, &startup)?)
        } else {
            None
        };
        let tls = tls::TlsOwner::new(&settings.web.tls, &startup)
            .map_err(|error| NGError::StdError(Box::new(error)))?;
        Ok(Arc::new(Self {
            settings: settings.clone(),
            startup,
            permissions: perm_checker,
            gateway,
            streams,
            server: Mutex::new(ServerLifecycle::Prepared),
            api,
            quota_api,
            ui,
            tls,
            template_import: OnceLock::new(),
            network: Mutex::new(None),
            stop_deadline: OnceLock::new(),
        }))
    }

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
        let server = match self.create_server(ui, tls_config).await {
            Ok(server) => server,
            Err(error) => {
                *owner_state = ServerLifecycle::StartFailed;
                return Err(error);
            }
        };
        // The exact HTTP task is retained before any following suspension.
        *owner_state =
            ServerLifecycle::Running(ServerOwner::new(server, self.startup.cancellation.clone()));
        Ok(())
    }

    fn http_ingress_quota_source(&self) -> Option<Shared<dyn HttpIngressQuotaSource>> {
        Some(Shared::map(self.api.clone(), |owner| {
            owner as &dyn HttpIngressQuotaSource
        }))
    }

    fn quota_management_source(&self) -> Option<Shared<dyn QuotaManagementSource>> {
        Some(Shared::map(self.quota_api.clone(), |owner| {
            owner as &dyn QuotaManagementSource
        }))
    }

    fn websocket_quota_source(&self) -> Option<Arc<dyn WebSocketQuotaSource>> {
        let source = Arc::clone(&self.streams);
        Some(source)
    }

    fn web_ui_quota_source(&self) -> Option<Arc<dyn WebUiQuotaSource>> {
        self.ui.as_ref().map(UiPreparation::quota_source)
    }

    fn web_tls_quota_source(&self) -> Option<Arc<dyn WebTlsQuotaSource>> {
        self.tls.as_ref().map(tls::TlsOwner::quota_source)
    }

    fn web_template_quota_source(&self) -> Option<Arc<dyn WebTemplateQuotaSource>> {
        self.template_import
            .get()
            .map(|service| service.clone().into_inner() as Arc<dyn WebTemplateQuotaSource>)
    }

    #[instrument(name = "web-server-stop", skip_all)]
    async fn stop(&self) -> ng_gateway_models::lifecycle::RetirementReport {
        info!("Stopping web server");
        let deadline = *self.stop_deadline.get_or_init(|| {
            Instant::now()
                + std::time::Duration::from_millis(self.settings.general.shutdown_timeout_ms)
        });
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
            _ if !self.api.is_retired() || !self.quota_api.is_retired() => {
                ng_gateway_models::lifecycle::DatabaseUse::Unconfirmed
            }
            ServerLifecycle::Stopped { failure: None } => {
                ng_gateway_models::lifecycle::DatabaseUse::Retired
            }
            ServerLifecycle::Stopped {
                failure: Some(failure),
            } if failure.listener.is_none() && failure.streams.is_none() => {
                ng_gateway_models::lifecycle::DatabaseUse::Retired
            }
            _ => ng_gateway_models::lifecycle::DatabaseUse::Unconfirmed,
        };
        // Pure UI preparation has no SQL capability. Preserve its original failure
        // while confirming the real HTTP/request and stream owners independently.
        ng_gateway_models::lifecycle::RetirementReport {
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
        tls: Option<&tls::TlsOwner>,
        streams: &streams::Streams,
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
    fn new(server: Server, cancellation: ng_gateway_runtime::cancellation::Cancellation) -> Self {
        let handle = server.handle();
        let original = cancellation.clone();
        let exit = cancellation.clone().cancel_on_drop();
        let task = tokio::spawn(
            async move {
                let _exit = exit;
                match server.await {
                    Ok(()) if original.is_cancelled() => Ok(()),
                    Ok(()) => Err(NGError::InvalidStateError(
                        "HTTP server exited before original process cancellation".into(),
                    )),
                    Err(error) => Err(NGError::IoError(error)),
                }
            }
            .in_current_span(),
        );
        Self {
            handle,
            task: Some(task),
            cancellation,
            failure: None,
        }
    }

    /// Keep the actual task and typed failure through cancelled or repeated drains.
    async fn drain(&mut self) -> NGResult<()> {
        if self.task.is_some() {
            self.cancellation.cancel();
            self.handle.stop(true).await;
            if let Some(task) = self.task.as_mut() {
                let result = task.await;
                self.task = None;
                match result {
                    Ok(Ok(())) => {}
                    Ok(Err(error)) => self.failure = Some(Arc::new(error)),
                    Err(error) => self.failure = Some(Arc::new(NGError::JoinError(error))),
                }
            }
        }
        if let Some(failure) = &self.failure {
            return Err(NGError::StdError(Box::new(Arc::clone(failure))));
        }
        Ok(())
    }
}
