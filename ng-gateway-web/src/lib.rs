//! Web server module for the NG Gateway application
mod api;
mod middleware;
mod rbac;
mod static_ui;
mod streams;
mod validation;

use actix_web::{
    dev::{Server, ServerHandle},
    middleware::{Compress, Logger, NormalizePath},
    web::{self, Data},
    App, HttpServer,
};
use async_trait::async_trait;
use middleware::cors::middleware;
use ng_gateway_core::NetworkService;
use ng_gateway_error::{init::InitContextError, NGError, NGResult};
use ng_gateway_models::{
    settings::{SSLType, Settings, WebUiMode},
    Gateway, PermChecker, WebServer,
};
use ng_gateway_utils::tls::configure_rustls_server_config;
use static_ui::{UiAssets, UiRuntimeConfig};
use std::sync::Arc;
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
    /// Mirrors the service's original-source bound at the transport boundary.
    engineering_max_input_bytes: usize,
    /// A slow multipart stream cannot retain an upload slot indefinitely.
    engineering_upload_timeout_ms: u64,
}

/// NGWebServer handles the web server initialization and management
#[derive(Clone)]
pub struct NGWebServer {
    streams: Arc<streams::Streams>,
    /// Server handle for graceful shutdown
    server: Arc<Mutex<ServerOwner>>,
}

/// Retaining the join handle makes repeated or cancelled shutdown waits observable.
struct ServerOwner {
    handle: ServerHandle,
    task: Option<tokio::task::JoinHandle<std::io::Result<()>>>,
    failure: Option<String>,
}

impl NGWebServer {
    /// Create and configure the HTTP server
    async fn create_server(
        settings: &Settings,
        perm_checker: Arc<dyn PermChecker>,
        gateway: Arc<dyn Gateway>,
        streams: Arc<streams::Streams>,
    ) -> NGResult<Server> {
        // Initialize RBAC rules before starting the server
        api::init_rbac_rules(&settings.web.router_prefix, Arc::clone(&perm_checker))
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

        // Prepare UI runtime config + assets upfront (outside actix `HttpServer::new` closure).
        // This avoids blocking work in the per-worker factory and keeps request handling lock-free.
        let ui_cfg = UiRuntimeConfig {
            ui: settings.web.ui.clone(),
        };
        let ui_enabled = ui_cfg.ui.enabled;
        let ui_embedded_zip_enabled =
            ui_enabled && matches!(ui_cfg.ui.mode, WebUiMode::EmbeddedZip);

        let ui_assets: Option<UiAssets> = if ui_embedded_zip_enabled {
            Some(UiAssets::load_from_embedded_zip().await?)
        } else {
            None
        };

        // Wrap UI config/assets into `Data` once and only clone the inner `Arc` per worker.
        // This avoids deep clones of `UiRuntimeConfig` and keeps the worker factory cheap.
        let ui_cfg_data = Data::new(ui_cfg);
        let ui_assets_data: Option<Data<UiAssets>> = ui_assets.map(Data::new);

        let state = AppState {
            streams,
            permissions: perm_checker,
            router_prefix: router_prefix.clone(),
            native_uploads: Arc::new(tokio::sync::Semaphore::new(
                settings.general.native_libraries.max_concurrent_loads,
            )),
            native_max_image_bytes: settings.general.native_libraries.max_image_bytes,
            engineering_uploads: Arc::new(tokio::sync::Semaphore::new(
                settings.general.engineering.max_jobs,
            )),
            engineering_max_input_bytes: settings.general.engineering.max_input_bytes,
            engineering_upload_timeout_ms: settings.general.engineering.request_timeout_ms,
            validator: Arc::new(validation_manager),
            gateway,
        };

        // Initialize NetworkService (best-effort: log warning and continue if it fails).
        let network_service: Option<Data<Arc<NetworkService>>> = match NetworkService::new().await {
            Ok(svc) => Some(Data::new(Arc::new(svc))),
            Err(e) => {
                tracing::warn!("Network service initialization failed (degraded mode): {e}");
                None
            }
        };

        let mut server = HttpServer::new(move || {
            let mut app = App::new().app_data(Data::new(Arc::new(state.clone())));

            if let Some(ref ns) = network_service {
                app = app.app_data(ns.clone());
            }

            if ui_enabled {
                app = app.app_data(ui_cfg_data.clone());
                if let Some(ref assets) = ui_assets_data {
                    app = app.app_data(assets.clone());
                }
            }

            let mut app = app
                .wrap(middleware(&cors_config))
                .wrap(Logger::default())
                .wrap(Compress::default())
                .wrap(NormalizePath::trim())
                .configure(api::configure_public_routes)
                .service(web::scope(&router_prefix).configure(api::configure_routes));

            if ui_enabled {
                app = app.configure(static_ui::configure_ui_routes);
            }

            app
        })
        .workers(worker_count);

        // Configure SSL if enabled
        if settings.web.ssl.enabled {
            let https_addr = format!("{}:{}", settings.web.host, settings.web.ssl.port);
            let ca_cert_path = settings.general.ca_cert_path_resolved();
            let ca_key_path = settings.general.ca_key_path_resolved();
            server = server
                .bind_rustls_0_23(
                    &https_addr,
                    configure_rustls_server_config(
                        &settings.web.ssl.cert,
                        &settings.web.ssl.key,
                        matches!(settings.web.ssl.r#type, SSLType::Auto),
                        Some(&ca_cert_path),
                        Some(&ca_key_path),
                    )?,
                )
                .map_err(|e| {
                    NGError::from(format!("Failed to bind SSL server to {https_addr}: {e}"))
                })?;
        }

        // Bind HTTP server
        server = server
            .bind(&addr)
            .map_err(|e| NGError::from(format!("Failed to bind HTTP server to {addr}: {e}")))?;

        Ok(server.run())
    }
}

#[async_trait]
impl WebServer for NGWebServer {
    #[inline]
    #[instrument(name = "init-web-server", skip_all)]
    /// Initialize and start the web server
    async fn init(
        settings: &Settings,
        perm_checker: Arc<dyn PermChecker>,
        gateway: Arc<dyn Gateway>,
    ) -> NGResult<Arc<Self>, InitContextError> {
        let streams = streams::Streams::new(settings.web.authentication.clone())
            .map_err(|error| InitContextError::Primitive(error.to_string()))?;
        let server = Self::create_server(settings, perm_checker, gateway, Arc::clone(&streams))
            .await
            .map_err(|e| {
                InitContextError::Primitive(format!("Failed to create web server: {e}"))
            })?;
        let server_handle = server.handle();

        let task = tokio::spawn(server.in_current_span());
        let web_server = NGWebServer {
            streams,
            server: Arc::new(Mutex::new(ServerOwner {
                handle: server_handle,
                task: Some(task),
                failure: None,
            })),
        };

        Ok(Arc::new(web_server))
    }

    #[inline]
    #[instrument(name = "web-server-stop", skip_all)]
    /// Gracefully stop the web server
    async fn stop(&self) -> NGResult<()> {
        info!("🛑 Stopping web server...");
        let streams_result = self.streams.stop().await;
        let mut owner = self.server.lock().await;
        if owner.task.is_some() {
            owner.handle.stop(true).await;
            if let Some(task) = owner.task.as_mut() {
                let result = task.await;
                owner.task = None;
                match result {
                    Ok(Ok(())) => {}
                    Ok(Err(error)) => owner.failure = Some(error.to_string()),
                    Err(error) => owner.failure = Some(error.to_string()),
                }
            }
        }
        if let Some(failure) = owner.failure.as_ref() {
            return Err(NGError::ShutdownError(failure.clone()));
        }
        streams_result?;
        info!("✅ Web server stopped successfully");

        Ok(())
    }
}
