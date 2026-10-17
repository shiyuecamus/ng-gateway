//! Northward topology initialization helpers.
//!
//! This module extracts topology/bootstrap responsibilities from `northward/manager.rs` so the
//! manager can focus on hot-path routing and lifecycle orchestration.
//!
//! # Notes
//! - This is a control-plane path (low frequency).
//! - Avoid holding `DashMap` guards across `.await`.

use super::{
    super::lifecycle::StartPolicy,
    actor::{AppActor, AppActorParams, AppIo},
    bus::NorthwardEventsBus,
    configuration::bounded_error,
    manager::NGNorthwardManager,
    observer::NorthwardAppObserverFactory,
    runtime_api::CoreNorthwardRuntimeApi,
    subscription_sync::{compute_sync_plan, SyncPlan},
};
use ng_gateway_error::{NGError, NGResult};
use ng_gateway_models::{
    domain::configuration::ConfigurationState,
    entities::prelude::{AppModel, AppSubModel},
    enums::common::Status,
};
use ng_gateway_repository::app_configuration::AppConfigurationRepository;
use ng_gateway_sdk::northward::{NorthwardInitContext, PluginFactory};
use sea_orm::DatabaseConnection;
use std::sync::Arc;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;
use tracing::{error, info};

impl NGNorthwardManager {
    /// Initialize topology from DB models with global events channel.
    ///
    /// Loads all apps with their subscriptions and starts them.
    /// Each app's events will be forwarded to the global events channel.
    ///
    /// # Arguments
    /// * `topology` - Vector of (app, subscriptions) tuples from database
    /// * `northward_events_bus` - Global bus for forwarding app events to Gateway
    pub async fn initialize_topology(
        &self,
        topology: Vec<(AppModel, Option<AppSubModel>)>,
        northward_events_bus: &Arc<NorthwardEventsBus>,
        db: &DatabaseConnection,
    ) -> NGResult<()> {
        info!(
            "Initializing northward topology with {} apps",
            topology.len()
        );

        let mut started = 0;
        let mut failed = 0;

        for (app, sub) in topology {
            let revision = app
                .validate_configuration()
                .map_err(|error| NGError::ConfigurationError(error.to_string()))?;
            AppConfigurationRepository::mark_activating(db, app.id, revision)
                .await
                .map_err(|error| NGError::ConfigurationError(error.to_string()))?;
            if app.status == Status::Disabled {
                AppConfigurationRepository::mark_applied(
                    db,
                    app.id,
                    revision,
                    ConfigurationState::Disabled,
                )
                .await
                .map_err(|error| NGError::ConfigurationError(error.to_string()))?;
                continue;
            }
            match self
                .create_app_with_policy(
                    &app,
                    sub,
                    Arc::clone(northward_events_bus),
                    CancellationToken::new(),
                    StartPolicy::BackgroundConnection,
                )
                .await
            {
                Ok(()) => {
                    if let Err(error) = AppConfigurationRepository::mark_applied(
                        db,
                        app.id,
                        revision,
                        ConfigurationState::Active,
                    )
                    .await
                    {
                        self.stop_and_remove_app(app.id).await?;
                        return Err(NGError::ConfigurationError(error.to_string()));
                    }
                    started += 1;
                    info!(app_id = app.id, "Northward actor started asynchronously");
                }
                Err(error) => {
                    AppConfigurationRepository::mark_failed(
                        db,
                        app.id,
                        revision,
                        &bounded_error(&error.to_string()),
                    )
                    .await
                    .map_err(|write_error| {
                        NGError::ConfigurationError(format!(
                        "app {} restore failed: {error}; could not persist failure: {write_error}",
                        app.id
                    ))
                    })?;
                    failed += 1;
                    error!(app_id = app.id, %error, "Northward actor initialization failed; incomplete cleanup remains quarantined");
                }
            }
        }

        info!(
            "Northward topology initialized: {} started, {} failed",
            started, failed
        );

        Ok(())
    }

    /// Create an AppActor from DB model (aligned with southbound pattern).
    ///
    /// This function performs plugin initialization and actor creation:
    /// 1. Create plugin instance
    /// 2. Convert configuration
    /// 3. Create events channel for business events
    /// 4. Initialize plugin (spawns internal connection supervisor)
    /// 5. Create AppActor with initialized plugin
    ///
    /// **Key Design**:
    /// - Plugin's `init()` is async and spawns connection supervisor internally
    /// - Plugin manages its own connection lifecycle (connect, retry, reconnect)
    /// - AppActor subscribes to connection state via `subscribe_connection_state()`
    /// - Fully aligned with southbound Driver pattern
    ///
    /// This does NOT start the actor - call `actor.start()` separately to:
    /// - Spawn data worker task
    /// - Subscribe to plugin connection state
    /// - Spawn connection monitor task
    ///
    /// # Arguments
    /// * `app` - App model from database
    /// * `shutdown_token` - Cancellation token for graceful shutdown
    pub async fn create_app_actor(
        &self,
        app: &AppModel,
        shutdown_token: CancellationToken,
    ) -> NGResult<Arc<AppActor>> {
        // Get plugin factory.
        //
        // We deliberately clone the `Arc` out of the registry instead of
        // holding the `dashmap::Ref` guard across the `await` boundary
        // below — the guard is `!Send` and would also keep the shard
        // locked for the duration of plugin creation, blocking unrelated
        // factory lookups.
        let factory: Arc<dyn PluginFactory + Send + Sync> = self
            .plugin_registry
            .get(&app.plugin_id)
            .map(|r| Arc::clone(r.value().factory()))
            .ok_or(NGError::Error(format!(
                "Plugin {} not found in registry",
                app.plugin_id
            )))?;

        // Convert config
        let config = factory
            .convert_plugin_config(app.config.clone())
            .map_err(|e| NGError::Error(format!("Failed to convert plugin config: {}", e)))?;

        // Create events channel for business events (RPC, Command, Attribute)
        let (events_tx, events_rx) = mpsc::channel(1024);

        // Create extension store client for this app (actor-backed, host-owned DB).
        // All persistence is centralized in the host actor.
        let extension_store = self.extension_store_hub.client(app.id);

        // Build per-app I/O first so the supervision Observer can flush buffers on Connected.
        let io = AppIo::new(&self.metrics_hub, app.id, app.plugin_id, app.queue_policy)?;
        let observer_factory = Arc::new(NorthwardAppObserverFactory::new(
            app.id,
            &io,
            app.queue_policy,
        ));

        // Create initialization context with all dependencies
        let init_ctx = NorthwardInitContext {
            extension_store,
            app_id: app.id,
            app_name: app.name.clone(),
            config: Arc::clone(&config),
            events_tx,
            // Core runtime metadata API for high-throughput encoding paths.
            // Backed by southward runtime indexes (no DB access on hot path).
            runtime: Arc::new(CoreNorthwardRuntimeApi::new(
                Arc::clone(&self.southward_manager),
                Arc::clone(&self.router),
                app.id,
            )),
            retry_policy: app.retry_policy,
            observer_factory,
        };

        // Create the plugin instance.
        //
        // # Async runtime semantics
        //
        // `PluginFactory::create_plugin` is now `async` and runs entirely
        // on the plugin's own `NG_RUNTIME`. The `cdylib`-side
        // `RuntimeAwarePluginFactory` wrapper:
        //
        // - spawns the inner construction future onto the plugin runtime
        //   via `Handle::spawn(...)` (so plugin authors see plugin tokio
        //   TLS — `tokio::spawn`, `tokio::time`, `tokio::fs`,
        //   `tokio::task::spawn_blocking` all work as usual), and
        // - guards the resulting `JoinHandle` with `AbortOnDropHandle`,
        //   so dropping this `await` (e.g. on host-side timeout) aborts
        //   the inner construction at its next `.await` point.
        //
        // CPU-bound bootstrap work (notably OPC UA Server's RSA-2048 keygen
        // inside `OpcuaServerConnector::from_init`) is off-loaded by the
        // connector itself onto the plugin's blocking pool via
        // `tokio::task::spawn_blocking`, so this `await` never blocks a
        // host worker even on a fresh app.
        let plugin = factory
            .create_plugin(init_ctx)
            .await
            .map_err(|e| NGError::Error(format!("Plugin creation failed: {}", e)))?;

        info!(
            "Plugin created for app {} (plugin_id: {})",
            app.id, app.plugin_id
        );

        // Create AppActor with initialized plugin
        Ok(Arc::new(AppActor::new(AppActorParams {
            host_runtime: self.host_runtime.clone(),
            app_id: app.id,
            app_name: app.name.clone(),
            plugin_id: app.plugin_id,
            plugin,
            events_rx,
            config,
            queue_policy: app.queue_policy,
            shutdown_token,
            io,
        })?))
    }

    /// Prepare app runtime: create actor + update router + compute sync plan.
    pub(super) async fn prepare_app_runtime(
        &self,
        app: &AppModel,
        sub: Option<AppSubModel>,
        shutdown_token: CancellationToken,
    ) -> NGResult<(Arc<AppActor>, Option<SyncPlan>)> {
        // Create actor
        let actor = self.create_app_actor(app, shutdown_token).await?;

        let mut pending_plan: Option<SyncPlan> = None;

        // Update router and compute sync plan (if subscription exists)
        if let Some(sub) = sub {
            let previous = self.router.get_subscription_info(app.id);
            self.router.update(app.id, sub);
            if let Some(current) = self.router.get_subscription_info(app.id) {
                pending_plan = compute_sync_plan(
                    &self.subscription_tracker,
                    app.id,
                    previous.as_ref(),
                    &current,
                );
            }
        }

        Ok((actor, pending_plan))
    }
}
