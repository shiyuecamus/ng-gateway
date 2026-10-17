//! Next-generation NG Gateway Core
//!
//! This is a complete rewrite of the gateway system with focus on:
//! - High performance and scalability
//! - Elegant architecture with clear separation of concerns
//! - Efficient resource utilization
//! - Real-time data processing capabilities
//! - Comprehensive monitoring and diagnostics

use crate::{
    collector::NGCollector,
    commands::{gateway_command_registry, GetStatusHandler},
    configuration::{
        ChannelOperationGates, ConfigurationCoordinator, ConfigurationCoordinatorParams,
    },
    control::ControlCoordinator,
    control_runtime::ControlRuntime,
    engineering::service::EngineeringService,
    northward::{
        bus::NorthwardEventEnvelope, configuration::AppConfigurationOwner, AppActor,
        NGNorthwardManager, NorthwardEventsBus, NorthwardLoader,
    },
    realtime::NGRealtimeMonitorHub,
    southward::{NGSouthwardManager, RuntimeIndex, SouthwardDataBus, SouthwardLoader},
};
use async_trait::async_trait;
use chrono::{DateTime, Utc};
use dashmap::DashMap;
use ng_gateway_common::{
    log::control::{self as log_control, LogOverrideChangeSink, LogOverrideScope},
    metrics::{
        channel::{bounded, InstrumentedReceiver, InstrumentedSender},
        NGMetricsHub,
    },
    NGAppContext,
};
use ng_gateway_error::{init::InitContextError, NGError, NGResult};
use ng_gateway_models::{
    authentication::AuthenticationAuthority,
    core::metrics::{AppActorState, GatewayStatusSnapshot},
    domain::{
        control::ControlOperation,
        control_request::{ControlCaller, ControlOperationDetails, ControlRequest, ControlValue},
        prelude::{
            ChangeAppStatus, ChangeDeviceStatus, LogLevel, NewAction, NewApp, NewAppSub,
            NewChannel, NewDevice, NewPoint, RuntimeSettingKey, UpdateAction, UpdateApp,
            UpdateAppSub, UpdateChannel, UpdateDevice, UpdatePoint,
        },
    },
    entities::prelude::{AppModel, AppSubModel, ChannelModel, DeviceModel},
    enums::{
        common::{OsArch, OsType, Status},
        core::GatewayState,
    },
    settings::Settings,
    web::PrometheusTextPayload,
    ActionRuntimeCmd, AppRuntimeCmd, AppSubRuntimeCmd, ChannelRuntimeCmd, DbManager,
    DeviceRuntimeCmd, DriverRuntimeCmd, Gateway, NorthwardManager, PluginRuntimeCmd,
    PointRuntimeCmd, RealtimeMonitorHub, SouthwardManager,
};
use ng_gateway_repository::{
    configuration_change::ConfigurationChange, AppRepository, AppSubRepository, DriverRepository,
    PluginRepository,
};
use ng_gateway_sdk::{
    control_operation::ControlReceipt,
    northward::{
        model::{
            ClientRpcResponse, Command, WritePoint, WritePointError, WritePointErrorKind,
            WritePointResponse, WritePointResult, POINT_WRITE_RPC_METHOD,
        },
        types::TargetType,
        NorthwardData, NorthwardEvent,
    },
};
use sea_orm::{DatabaseConnection, IntoActiveModel, TransactionTrait};
use serde::Deserialize;
use std::{
    collections::HashMap,
    path::Path,
    sync::Arc,
    time::{Duration, Instant},
};
use tokio::{fs, sync::RwLock, task::JoinSet, time::timeout_at};
use tokio_util::sync::CancellationToken;
use tracing::{error, info, instrument, warn, Instrument};

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct RpcPointWriteParameters {
    point_key: String,
    value: serde_json::Value,
}

// --- Type aliases to reduce type complexity and improve readability ---
type EventsSender = InstrumentedSender<NorthwardEventEnvelope>;
type EventsReceiver = InstrumentedReceiver<NorthwardEventEnvelope>;
type Shared<T> = Arc<RwLock<T>>;
type SharedEventsReceiver = Shared<Option<EventsReceiver>>;

/// Host-side bridge: propagate effective override levels to `cdylib` libraries (driver + plugin).
///
/// # Notes
/// - This is best-effort and MUST be non-blocking.
/// - It closes the semantics loop for "lease expiry" (cleanup loop) without requiring web handlers.
struct CdyLibLogOverrideSink {
    driver_loader: SouthwardLoader,
    index: Arc<RuntimeIndex>,
    plugin_loader: Arc<NorthwardLoader>,
    northward_manager: Arc<NGNorthwardManager>,
}

impl LogOverrideChangeSink for CdyLibLogOverrideSink {
    fn on_effective_level_change(&self, scope: LogOverrideScope, _level: LogLevel) {
        // Driver-side log bridge has a **per-driver-library** max level, not per channel.
        // Therefore the correct propagation strategy is:
        //
        // - For each driver_id, set max_level = max(effective levels of all channels using that driver_id).
        // - Then rely on host-side per-channel filtering (via `channel_id` spans) to decide what is shown.
        //
        // This avoids "last writer wins" bugs when multiple channels share the same driver library.
        let Some(rt) = log_control::global() else {
            return;
        };
        let overrides = rt.overrides();

        match scope {
            LogOverrideScope::Global => {
                // Global changes can raise/lower the fallback for all channels.
                // First align every loaded driver to the new effective global (cheap),
                // then bump individual drivers if any channel wants higher verbosity.
                let global_u8: u8 = overrides.effective_global_level().into();
                let _ = self.driver_loader.set_max_level_all(global_u8);
                let _ = self.plugin_loader.set_max_level_all(global_u8);

                let mut desired: HashMap<i32, u8> = HashMap::new();
                for e in self.index.channels.iter() {
                    let channel_id = *e.key();
                    let driver_id = e.value().config.driver_id();
                    let eff_u8: u8 = overrides.effective_channel_level(channel_id).into();
                    desired
                        .entry(driver_id)
                        .and_modify(|m| *m = (*m).max(eff_u8))
                        .or_insert(eff_u8);
                }
                for (driver_id, lvl) in desired {
                    let _ = self.driver_loader.set_max_level(driver_id, lvl);
                }

                // Plugin libraries have a **per-plugin-library** max level, not per app.
                // Propagate max(plugin's apps effective levels) for each plugin_id.
                let mut desired_plugin: HashMap<i32, u8> = HashMap::new();
                for app_id in self.northward_manager.get_app_ids() {
                    let Some(actor) = self.northward_manager.get_app(app_id) else {
                        continue;
                    };
                    let plugin_id = actor.plugin_id();
                    let eff_u8: u8 = overrides.effective_app_level(app_id).into();
                    desired_plugin
                        .entry(plugin_id)
                        .and_modify(|m| *m = (*m).max(eff_u8))
                        .or_insert(eff_u8);
                }
                for (plugin_id, lvl) in desired_plugin {
                    let _ = self.plugin_loader.set_max_level(plugin_id, lvl);
                }
            }
            LogOverrideScope::Channel(channel_id) => {
                // Recompute only the affected driver_id (cheap and avoids churn).
                let Some(chan) = self.index.channels.get(&channel_id) else {
                    // Channel not active (yet). Best-effort fallback: ensure global level is applied.
                    let global_u8: u8 = overrides.effective_global_level().into();
                    let _ = self.driver_loader.set_max_level_all(global_u8);
                    let _ = self.plugin_loader.set_max_level_all(global_u8);
                    return;
                };
                let driver_id = chan.config.driver_id();

                let mut max_u8: u8 = overrides.effective_global_level().into();
                for e in self.index.channels.iter() {
                    if e.value().config.driver_id() != driver_id {
                        continue;
                    }
                    let ch_id = *e.key();
                    let eff_u8: u8 = overrides.effective_channel_level(ch_id).into();
                    max_u8 = max_u8.max(eff_u8);
                }

                let _ = self.driver_loader.set_max_level(driver_id, max_u8);
            }
            LogOverrideScope::App(app_id) => {
                // Recompute only the affected plugin_id (cheap and avoids churn).
                let Some(actor) = self.northward_manager.get_app(app_id) else {
                    let global_u8: u8 = overrides.effective_global_level().into();
                    let _ = self.plugin_loader.set_max_level_all(global_u8);
                    return;
                };
                let plugin_id = actor.plugin_id();

                let mut max_u8: u8 = overrides.effective_global_level().into();
                for other_app_id in self.northward_manager.get_app_ids() {
                    let Some(a) = self.northward_manager.get_app(other_app_id) else {
                        continue;
                    };
                    if a.plugin_id() != plugin_id {
                        continue;
                    }
                    let eff_u8: u8 = overrides.effective_app_level(other_app_id).into();
                    max_u8 = max_u8.max(eff_u8);
                }

                let _ = self.plugin_loader.set_max_level(plugin_id, max_u8);
            }
        };
    }
}

/// Next-generation gateway implementation with high-performance architecture
pub struct NGGateway {
    /// One persisted revocation authority survives native connector replacement.
    revocations: Arc<crate::revocation::Revocations>,
    /// One authority serves all transports and is initialized before native control owners.
    authentication: Arc<crate::auth::AuthenticationService>,
    /// Owns every offline schema job, source catalog and immutable model lease.
    engineering: Arc<EngineeringService>,
    capabilities: Arc<crate::southward::capability::CapabilityOwner>,
    engineering_publication: Arc<crate::engineering::publication::PublicationService>,
    /// Component tasks outlive HTTP workers and bind to this process runtime.
    host_runtime: tokio::runtime::Handle,
    db: DatabaseConnection,
    native_images: Arc<ng_gateway_sdk::plugin_identity::resident::NativeImageRegistry>,
    configuration: Arc<ConfigurationCoordinator>,
    app_configuration: Arc<AppConfigurationOwner>,
    control: Arc<ControlRuntime>,
    /// Global metrics hub (single source of truth) owned by the gateway instance.
    ///
    /// # Notes
    /// This is intentionally **not** a global singleton. The gateway owns it and
    /// passes it explicitly to subsystems that need to register or update metrics.
    metrics_hub: Arc<NGMetricsHub>,
    /// Southward loader
    southward_loader: SouthwardLoader,

    /// Northward plugin loader
    northward_loader: Arc<NorthwardLoader>,

    /// High-performance southward manager
    southward_manager: Arc<NGSouthwardManager>,

    /// High-performance northward manager
    northward_manager: Arc<NGNorthwardManager>,

    /// Realtime monitor hub for device-level data broadcasting
    monitor_hub: Arc<NGRealtimeMonitorHub>,

    /// High-performance collection engine
    collector: Arc<NGCollector>,

    /// Gateway state management
    state: Arc<RwLock<GatewayState>>,
    /// The lock serializes stop; the value preserves any unconfirmed cleanup evidence.
    stop_failure: tokio::sync::Mutex<Option<String>>,
    shutdown_timeout: Duration,

    /// Data batch channel (bounded, single consumer)
    southward_data_bus: Arc<SouthwardDataBus>,
    /// Data batch receiver (bounded, single consumer, taken on forwarding start)

    /// Northward events channel (bounded, single consumer)
    northward_events_bus: Arc<NorthwardEventsBus>,
    /// Northward events receiver (bounded, single consumer, taken on event processor start)
    northward_events_rx: SharedEventsReceiver,

    /// Gateway start time for uptime calculation
    start_time: Option<DateTime<Utc>>,

    /// Forwarding task handle for graceful shutdown
    forwarding_tasks: Arc<RwLock<Vec<tokio::task::JoinHandle<()>>>>,
    /// Northward events task handle for graceful shutdown
    northward_events_tasks: Arc<RwLock<Vec<tokio::task::JoinHandle<()>>>>,
    /// Cancellation token for tasks
    shutdown_token: CancellationToken,
}

#[async_trait]
impl Gateway for NGGateway {
    fn southward_capabilities(
        &self,
    ) -> Arc<dyn ng_gateway_models::domain::capability::SouthwardCapabilities> {
        Arc::clone(&self.capabilities)
            as Arc<dyn ng_gateway_models::domain::capability::SouthwardCapabilities>
    }
    fn engineering_publication(
        &self,
    ) -> Arc<dyn ng_gateway_models::domain::engineering_publication::EngineeringPublication> {
        Arc::clone(&self.engineering_publication)
            as Arc<dyn ng_gateway_models::domain::engineering_publication::EngineeringPublication>
    }
    fn engineering(&self) -> Arc<dyn ng_gateway_models::domain::engineering::Engineering> {
        Arc::clone(&self.engineering)
            as Arc<dyn ng_gateway_models::domain::engineering::Engineering>
    }
    fn authentication(
        &self,
    ) -> Arc<dyn ng_gateway_models::authentication::AuthenticationAuthority> {
        Arc::clone(&self.authentication)
            as Arc<dyn ng_gateway_models::authentication::AuthenticationAuthority>
    }
    #[instrument(name = "gateway-init", skip_all)]
    async fn init(
        settings: &Settings,
        db_manager: Arc<dyn DbManager>,
    ) -> NGResult<Arc<Self>, InitContextError> {
        info!("Initializing NGGateway with enhanced architecture");

        let conn = db_manager.get_connection().map_err(|e| {
            InitContextError::Primitive(format!("Failed to get database connection: {e}"))
        })?;

        let host_runtime = tokio::runtime::Handle::try_current().map_err(|error| {
            InitContextError::Primitive(format!("Host runtime is unavailable: {error}"))
        })?;

        let authentication =
            crate::auth::AuthenticationService::new(conn.clone(), settings, host_runtime.clone())
                .await
                .map_err(|error| InitContextError::Primitive(error.to_string()))?;
        let engineering = EngineeringService::new(
            settings.general.engineering.clone(),
            conn.clone(),
            host_runtime.clone(),
            Arc::clone(&authentication)
                as Arc<dyn ng_gateway_models::authentication::AuthenticationAuthority>,
        )
        .await
        .map_err(|error| {
            InitContextError::Primitive(format!("Failed to initialize engineering owner: {error}"))
        })?;

        let (os_type, os_arch) = (current_os_type(), current_os_arch());

        // Initialize the metrics hub (single source of truth) owned by this gateway instance.
        let metrics_hub = Arc::new(NGMetricsHub::new().map_err(|e| {
            InitContextError::Primitive(format!("Failed to initialize metrics hub: {e}"))
        })?);

        let southward_data_bus = Arc::new(SouthwardDataBus::new());

        // Create bounded northward events channel (single consumer) for event routing
        let (northward_events_tx, northward_events_rx): (EventsSender, EventsReceiver) = bounded(
            &metrics_hub,
            "northward_events",
            settings.general.northward.queue_capacity(),
        )
        .map_err(|e| {
            InitContextError::Primitive(format!(
                "Failed to create instrumented queue northward_events: {e}"
            ))
        })?;
        let northward_events_bus = Arc::new(
            NorthwardEventsBus::new(northward_events_tx, &settings.general.northward)
                .map_err(|error| InitContextError::Primitive(error.to_string()))?,
        );

        let native_images =
            ng_gateway_sdk::plugin_identity::resident::NativeImageRegistry::process(
                (&settings.general.native_libraries).into(),
            )
            .map_err(|error| InitContextError::Primitive(error.to_string()))?;
        // Initialize driver system
        // Recover old intentions before artifact refresh can inspect their physical claims.
        let coordinator = ControlCoordinator::new(conn.clone(), settings.general.control.clone())
            .map_err(|error| InitContextError::Primitive(error.to_string()))?;
        coordinator
            .recover()
            .await
            .map_err(|error| InitContextError::Primitive(error.to_string()))?;
        if let Err(error) = crate::artifacts::BuiltinArtifacts::sync(
            &conn,
            Arc::clone(&native_images),
            coordinator.capacity(),
        )
        .await
        {
            // Unknown controls retain the old definition and stay reachable for reconciliation.
            // Each loader still checks the persisted identity before runtime initialization.
            error!(%error, "Builtin artifact refresh rejected; retained definitions and control evidence remain available");
        }

        let southward_registry = Arc::new(DashMap::new());
        let southward_loader =
            SouthwardLoader::new(Arc::clone(&southward_registry), Arc::clone(&native_images));

        // Load enabled drivers for current platform from DB and register
        let enabled = DriverRepository::find_by_platform(os_type, os_arch, Some(&conn))
            .await
            .map_err(|e| InitContextError::Primitive(format!("Failed to query drivers: {e}")))?;
        for driver in enabled {
            let expected = match ng_gateway_models::domain::driver::DriverArtifactIdentity::try_from(
                &driver,
            ) {
                Ok(identity) => identity,
                Err(error) => {
                    error!(driver_id=driver.id,%error,"Driver registration has no valid artifact identity");
                    continue;
                }
            };
            if let Err(error) = southward_loader
                .load_driver_library(Path::new(&driver.path), driver.id, &expected)
                .await
            {
                error!(driver_id=driver.id,%error,"Driver artifact was not loaded; diagnostic access remains available");
            }
        }

        // Initialize southward manager (owns snapshot GC config).
        // Use Arc to avoid repeated multi-Arc clones for hot-reloadable settings.
        let southward_cfg = Arc::new(settings.general.southward.clone());
        let revocations = crate::revocation::Revocations::new(
            conn.clone(),
            settings.general.revocation.clone(),
            host_runtime.clone(),
        )
        .await
        .map_err(|cause| InitContextError::Primitive(cause.to_string()))?;
        let southward_manager = Arc::new(
            NGSouthwardManager::new(
                southward_registry,
                Arc::clone(&metrics_hub),
                Arc::clone(&southward_cfg),
                Arc::clone(&revocations) as Arc<dyn ng_gateway_sdk::revocation::Authority>,
                Arc::clone(&engineering) as Arc<dyn ng_gateway_sdk::engineering::Originals>,
            )
            .map_err(|error| InitContextError::Primitive(error.to_string()))?,
        );

        let capabilities = crate::southward::capability::CapabilityOwner::new(
            host_runtime.clone(),
            Arc::clone(&southward_manager),
            Arc::clone(&authentication)
                as Arc<dyn ng_gateway_models::authentication::AuthenticationAuthority>,
            settings.general.capabilities.clone(),
        )
        .map_err(|error| {
            InitContextError::Primitive(format!(
                "Failed to initialize observational capabilities: {error}"
            ))
        })?;

        // Prune only observations whose configured identity no longer exists.
        southward_manager.start_snapshot_gc();

        // Initialize northward system
        let northward_registry = Arc::new(DashMap::new());
        let northward_loader = Arc::new(NorthwardLoader::new(
            Arc::clone(&northward_registry),
            Arc::clone(&native_images),
        ));

        // Load enabled northward plugins for current platform from DB
        let plugins = PluginRepository::find_by_platform(os_type, os_arch, Some(&conn))
            .await
            .map_err(|e| {
                InitContextError::Primitive(format!("Failed to query northward plugins: {e}"))
            })?;

        for plugin in plugins {
            if let Err(error) = northward_loader
                .load_library(Path::new(&plugin.path), plugin.id, &plugin)
                .await
            {
                error!(plugin_id=plugin.id,%error,"Northward artifact was not loaded; diagnostic access remains available");
            }
        }

        // Initialize northward manager
        let northward_manager = NGNorthwardManager::new(
            Arc::clone(&northward_registry),
            Arc::clone(&metrics_hub),
            Arc::clone(&southward_manager),
            conn.clone(),
            host_runtime.clone(),
            settings.general.northward.extension_store.clone(),
        )
        .map_err(|error| {
            InitContextError::Primitive(format!("Failed to initialize northward storage: {error}"))
        })?;

        // Load and initialize northward topology with global events channel
        let northward_config = Self::load_northward_config(&conn).await.map_err(|e| {
            InitContextError::Primitive(format!("Failed to load northward configuration: {e}"))
        })?;

        northward_manager
            .initialize_topology(northward_config, &northward_events_bus, &conn)
            .await
            .map_err(|e| {
                InitContextError::Primitive(format!("Failed to initialize northward topology: {e}"))
            })?;

        // Close the semantic loop for cdylib log level control:
        // lease/override changes (including expiry) => `ng_driver_set_max_level` / `ng_plugin_set_max_level`.
        //
        // Best-effort: install once and align all loaded libs to current effective global level.
        if let Some(rt) = log_control::global() {
            let installed = log_control::set_change_sink(Arc::new(CdyLibLogOverrideSink {
                driver_loader: southward_loader.clone(),
                index: southward_manager.runtime_index(),
                plugin_loader: Arc::clone(&northward_loader),
                northward_manager: Arc::clone(&northward_manager),
            }));
            if !installed {
                warn!("Log override change sink already installed; skipping");
            }
            let desired: u8 = rt.overrides().effective_global_level().into();
            let _ = southward_loader.set_max_level_all(desired);
            let _ = northward_loader.set_max_level_all(desired);
        }

        let collector = Arc::new(NGCollector::new(
            settings.general.collector.clone(),
            Arc::clone(&southward_manager),
            Arc::clone(&metrics_hub),
            CancellationToken::new(),
            host_runtime.clone(),
        ));
        let channel_gates = Arc::new(ChannelOperationGates::default());
        let configuration = ConfigurationCoordinator::new(ConfigurationCoordinatorParams {
            db: conn.clone(),
            runtime: Arc::clone(&southward_manager),
            collector: Arc::clone(&collector),
            bus: Arc::clone(&southward_data_bus),
            gates: Arc::clone(&channel_gates),
            settings: Arc::clone(&southward_cfg),
            control_capacity: ng_gateway_models::domain::control::ControlCapacity::from(
                &settings.general.control,
            ),
            host_runtime: host_runtime.clone(),
        });
        let control_authentication = Arc::clone(&authentication);
        engineering
            .bind_capabilities(Arc::clone(&capabilities)
                as Arc<dyn ng_gateway_models::domain::capability::SouthwardCapabilities>)
            .map_err(|error| InitContextError::Primitive(error.to_string()))?;
        let engineering_publication = crate::engineering::publication::PublicationService::new(
            Arc::clone(&engineering),
            Arc::clone(&configuration),
            Arc::clone(&authentication)
                as Arc<dyn ng_gateway_models::authentication::AuthenticationAuthority>,
        );
        let control = ControlRuntime::new(
            control_authentication,
            coordinator,
            conn.clone(),
            Arc::clone(&southward_manager),
            Arc::clone(&northward_manager),
            Arc::clone(&channel_gates),
        );
        let shutdown_token = CancellationToken::new();
        let app_configuration = AppConfigurationOwner::new(
            host_runtime.clone(),
            conn.clone(),
            Arc::clone(&northward_manager),
            Arc::clone(&northward_events_bus),
            shutdown_token.clone(),
            settings.general.northward.app_configuration.clone(),
        )
        .map_err(|error| {
            InitContextError::Primitive(format!("Invalid app configuration admission: {error}"))
        })?;
        let gateway = Arc::new(Self {
            revocations,
            authentication,
            engineering,
            capabilities,
            engineering_publication,
            host_runtime,
            db: conn.clone(),
            native_images,
            configuration,
            app_configuration,
            control,
            metrics_hub: Arc::clone(&metrics_hub),
            northward_manager,
            northward_loader,
            southward_loader,
            southward_manager: Arc::clone(&southward_manager),
            collector,
            state: Arc::new(RwLock::new(GatewayState::Uninitialized)),
            stop_failure: tokio::sync::Mutex::new(None),
            shutdown_timeout: Duration::from_millis(settings.general.shutdown_timeout_ms),
            southward_data_bus: Arc::clone(&southward_data_bus),
            northward_events_bus: Arc::clone(&northward_events_bus),
            northward_events_rx: Arc::new(RwLock::new(Some(northward_events_rx))),
            monitor_hub: Arc::new(NGRealtimeMonitorHub::new()),
            start_time: Some(Utc::now()),
            forwarding_tasks: Arc::new(RwLock::new(Vec::new())),
            northward_events_tasks: Arc::new(RwLock::new(Vec::new())),
            shutdown_token,
        });

        // Initialize the gateway
        *gateway.state.write().await = GatewayState::Initializing;

        // Register gateway commands with weak self
        Self::register_gateway_commands_with(&gateway).await;

        // Start collection engine
        gateway.collector.start().await.map_err(|e| {
            InitContextError::Primitive(format!("Failed to start collection engine: {e}"))
        })?;

        // Set up data forwarding
        gateway.setup_data_forwarding().await.map_err(|e| {
            InitContextError::Primitive(format!("Failed to setup data forwarding: {e}"))
        })?;

        // Start northward event processor
        gateway
            .start_northward_event_processor()
            .await
            .map_err(|e| {
                InitContextError::Primitive(format!(
                    "Failed to start northward event processor: {e}"
                ))
            })?;

        gateway.configuration.restore().await.map_err(|error| {
            InitContextError::Primitive(format!(
                "Failed to restore desired channel configurations: {error}"
            ))
        })?;

        *gateway.state.write().await = GatewayState::Running;

        info!("Gateway initialization completed");
        Ok(gateway)
    }

    fn control_status(&self) -> ng_gateway_models::domain::control_request::ControlServiceStatus {
        let mut status = self.control.coordinator.status();
        if !self.authentication.control_ready() {
            status.available = false;
            status.fault.get_or_insert_with(|| "An enabled administrator must finish credential setup before new controls can be admitted".into());
        }
        status
    }

    async fn submit_control(
        &self,
        request: ControlRequest,
        caller: ControlCaller,
    ) -> NGResult<ControlOperation> {
        self.control.submit(request, caller, None).await
    }

    async fn control_operation(&self, id: uuid::Uuid) -> NGResult<Option<ControlOperationDetails>> {
        self.control.details(id).await
    }

    async fn cancel_control_operation(
        &self,
        id: uuid::Uuid,
        request: ng_gateway_models::domain::control_request::CancelControlRequest,
        principal: ng_gateway_models::authentication::AuthenticatedPrincipal,
    ) -> NGResult<ControlOperation> {
        self.control.cancel_operation(id, request, principal).await
    }

    async fn find_control_operation(
        &self,
        principal: String,
        key: String,
    ) -> NGResult<Option<ControlOperationDetails>> {
        let Some(operation) = self.control.coordinator.find(&principal, &key).await? else {
            return Ok(None);
        };
        self.control.details(operation.operation_id).await
    }

    async fn reconcile_control(
        &self,
        id: uuid::Uuid,
        principal: String,
        expected_fingerprint: String,
        reason: String,
        evidence: serde_json::Value,
    ) -> NGResult<ControlOperation> {
        self.control
            .coordinator
            .reconcile(id, principal, expected_fingerprint, reason, evidence)
            .await
    }

    #[inline]
    #[instrument(name = "gateway-stop", skip_all)]
    async fn stop(&self) -> NGResult<()> {
        let mut failure = self.stop_failure.lock().await;
        if *self.state.read().await == GatewayState::Stopped {
            return Ok(());
        }
        *self.state.write().await = GatewayState::Stopping;
        self.shutdown_token.cancel();
        let deadline = tokio::time::Instant::now() + self.shutdown_timeout;
        if let Err(error) = timeout_at(deadline, self.capabilities.shutdown())
            .await
            .map_err(|_| {
                NGError::ShutdownError(
                    "capability shutdown deadline exceeded; owner retained".into(),
                )
            })
            .and_then(|result| result)
        {
            error!(%error,"Observational capability shutdown remains unconfirmed");
            failure.get_or_insert_with(|| error.to_string());
        }
        if let Err(error) = timeout_at(deadline, self.engineering.shutdown())
            .await
            .map_err(|_| {
                NGError::ShutdownError(
                    "engineering shutdown deadline exceeded; owner retained".into(),
                )
            })
            .and_then(|result| result)
        {
            error!(%error, "Engineering shutdown remains unconfirmed");
            failure.get_or_insert_with(|| error.to_string());
        }
        if let Err(error) = timeout_at(deadline, self.authentication.stop())
            .await
            .map_err(|_| NGError::ShutdownError("authentication shutdown deadline exceeded".into()))
            .and_then(|result| result.map_err(NGError::from))
        {
            error!(%error, "Authentication shutdown remains unconfirmed");
            failure.get_or_insert_with(|| error.to_string());
        }

        if let Err(error) = timeout_at(deadline, self.control.coordinator.shutdown())
            .await
            .map_err(|_| {
                NGError::ShutdownError("Control shutdown deadline exceeded; owner retained".into())
            })
            .and_then(|result| result)
        {
            error!(%error, "Control shutdown remains unconfirmed");
            failure.get_or_insert_with(|| error.to_string());
        }
        if let Err(error) = timeout_at(deadline, self.configuration.shutdown())
            .await
            .map_err(|_| NGError::ShutdownError("configuration shutdown deadline exceeded".into()))
            .and_then(|result| result)
        {
            error!(%error, "Configuration shutdown remains unconfirmed");
            failure.get_or_insert_with(|| error.to_string());
        }
        if let Err(error) = timeout_at(deadline, self.app_configuration.shutdown())
            .await
            .map_err(|_| {
                NGError::ShutdownError("app configuration shutdown deadline exceeded".into())
            })
            .and_then(|result| result)
        {
            error!(%error, "App configuration shutdown remains unconfirmed");
            failure.get_or_insert_with(|| error.to_string());
        }
        for tasks in [&self.forwarding_tasks, &self.northward_events_tasks] {
            if let Err(error) = join_shutdown_tasks(tasks, deadline).await {
                error!(%error, "Gateway task shutdown remains unconfirmed");
                failure.get_or_insert_with(|| error.to_string());
            }
        }
        if let Err(error) = timeout_at(deadline, self.collector.stop())
            .await
            .map_err(|_| NGError::ShutdownError("collector shutdown deadline exceeded".into()))
            .and_then(|result| result)
        {
            error!(%error, "Collector shutdown remains unconfirmed");
            failure.get_or_insert_with(|| error.to_string());
        }
        if let Err(error) = timeout_at(deadline, self.southward_manager.shutdown())
            .await
            .map_err(|_| NGError::ShutdownError("southward shutdown deadline exceeded".into()))
            .and_then(|result| result)
        {
            error!(%error, "Southward shutdown remains unconfirmed");
            failure.get_or_insert_with(|| error.to_string());
        }
        if let Err(error) = timeout_at(deadline, self.revocations.shutdown())
            .await
            .map_err(|_| {
                NGError::ShutdownError(
                    "revocation shutdown deadline exceeded; owner retained".into(),
                )
            })
            .and_then(|result| result.map_err(|cause| NGError::ShutdownError(cause.to_string())))
        {
            failure.get_or_insert_with(|| error.to_string());
            error!(%error, "Revocation shutdown remains unconfirmed");
        }
        if let Err(error) = timeout_at(deadline, self.northward_manager.shutdown())
            .await
            .map_err(|_| NGError::ShutdownError("northward shutdown deadline exceeded".into()))
            .and_then(|result| result)
        {
            error!(%error, "Northward shutdown remains unconfirmed");
            failure.get_or_insert_with(|| error.to_string());
        }
        if let Some(reason) = failure.as_ref() {
            *self.state.write().await = GatewayState::Error {
                message: reason.clone(),
                recoverable: false,
            };
            return Err(NGError::ShutdownError(reason.clone()));
        }
        *self.state.write().await = GatewayState::Stopped;
        info!("Gateway shutdown confirmed");
        Ok(())
    }

    fn export_prometheus_metrics(&self) -> NGResult<PrometheusTextPayload> {
        self.metrics_hub.gather_prometheus_text()
    }

    #[inline]
    async fn get_snapshot(&self) -> GatewayStatusSnapshot {
        // Call the inherent snapshot builder (UFCS avoids trait recursion).
        NGGateway::get_snapshot(self).await
    }

    #[inline]
    fn southward_manager(&self) -> Arc<dyn SouthwardManager> {
        Arc::clone(&self.southward_manager) as Arc<dyn SouthwardManager>
    }

    #[inline]
    fn northward_manager(&self) -> Arc<dyn NorthwardManager> {
        Arc::clone(&self.northward_manager) as Arc<dyn NorthwardManager>
    }

    #[inline]
    fn realtime_monitor_hub(&self) -> Arc<dyn RealtimeMonitorHub> {
        Arc::clone(&self.monitor_hub) as Arc<dyn RealtimeMonitorHub>
    }

    async fn apply_collector_runtime_tuning(
        &self,
        changed: &[RuntimeSettingKey],
        max_concurrent_collections: usize,
    ) -> NGResult<()> {
        if changed.contains(&RuntimeSettingKey::GeneralCollectorMaxConcurrentCollections) {
            self.collector
                .set_max_concurrent_collections(max_concurrent_collections.max(1))?;
        }

        Ok(())
    }

    async fn apply_northward_runtime_tuning(
        &self,
        changed: &[RuntimeSettingKey],
        queue_capacity: usize,
    ) -> NGResult<()> {
        if changed.contains(&RuntimeSettingKey::GeneralNorthwardQueueCapacity) {
            self.rebuild_northward_events_queue(queue_capacity.max(1))
                .await?;
        }
        Ok(())
    }
}

#[async_trait]
impl ChannelRuntimeCmd for NGGateway {
    #[inline]
    async fn create_channel(&self, channel: NewChannel) -> NGResult<()> {
        self.configuration.create_channel(channel).await
    }

    #[inline]
    async fn update_channel(&self, channel: UpdateChannel) -> NGResult<()> {
        self.configuration
            .apply(ConfigurationChange::UpdateChannel(Box::new(channel)))
            .await
    }

    #[inline]
    async fn delete_channel(&self, channel_id: i32) -> NGResult<()> {
        self.configuration.delete_channel(channel_id).await
    }

    #[inline]
    async fn change_channel_status(&self, channel: ChannelModel, status: Status) -> NGResult<()> {
        self.configuration
            .change_channel_status(channel.id, status)
            .await
    }

    async fn activate_channel(&self, channel_id: i32, expected_revision: u64) -> NGResult<()> {
        self.configuration
            .reactivate(channel_id, expected_revision)
            .await
    }
}

#[async_trait]
impl DeviceRuntimeCmd for NGGateway {
    #[inline]
    async fn create_devices(&self, devices: Vec<NewDevice>) -> NGResult<()> {
        if devices.is_empty() {
            return Ok(());
        }
        self.configuration
            .apply(ConfigurationChange::CreateDevices(devices))
            .await
    }

    #[inline]
    async fn update_devices(&self, devices: Vec<UpdateDevice>) -> NGResult<()> {
        if devices.is_empty() {
            return Ok(());
        }
        self.configuration
            .apply(ConfigurationChange::UpdateDevices(devices))
            .await
    }

    #[inline]
    async fn delete_devices(&self, ids: Vec<i32>) -> NGResult<()> {
        if ids.is_empty() {
            return Ok(());
        }
        self.configuration
            .apply(ConfigurationChange::DeleteDevices(ids))
            .await
    }

    #[inline]
    async fn change_device_status(&self, device: DeviceModel, status: Status) -> NGResult<()> {
        self.configuration
            .apply(ConfigurationChange::SetDeviceStatus(ChangeDeviceStatus {
                id: device.id,
                status,
            }))
            .await
    }
}

#[async_trait]
impl PointRuntimeCmd for NGGateway {
    #[inline]
    async fn create_points(&self, points: Vec<NewPoint>) -> NGResult<()> {
        if points.is_empty() {
            return Ok(());
        }
        self.configuration
            .apply(ConfigurationChange::CreatePoints(points))
            .await
    }

    #[inline]
    async fn update_points(&self, points: Vec<UpdatePoint>) -> NGResult<()> {
        if points.is_empty() {
            return Ok(());
        }
        self.configuration
            .apply(ConfigurationChange::UpdatePoints(points))
            .await
    }

    #[inline]
    async fn delete_points(&self, ids: Vec<i32>) -> NGResult<()> {
        if ids.is_empty() {
            return Ok(());
        }
        self.configuration
            .apply(ConfigurationChange::DeletePoints(ids))
            .await
    }
}

#[async_trait]
impl ActionRuntimeCmd for NGGateway {
    #[inline]
    async fn create_actions(&self, actions: Vec<NewAction>) -> NGResult<()> {
        if actions.is_empty() {
            return Ok(());
        }
        self.configuration
            .apply(ConfigurationChange::CreateActions(actions))
            .await
    }

    #[inline]
    async fn update_actions(&self, actions: Vec<UpdateAction>) -> NGResult<()> {
        if actions.is_empty() {
            return Ok(());
        }
        self.configuration
            .apply(ConfigurationChange::UpdateActions(actions))
            .await
    }

    #[inline]
    async fn delete_actions(&self, ids: Vec<i32>) -> NGResult<()> {
        if ids.is_empty() {
            return Ok(());
        }
        self.configuration
            .apply(ConfigurationChange::DeleteActions(ids))
            .await
    }
}

#[async_trait]
impl DriverRuntimeCmd for NGGateway {
    async fn probe_driver(
        &self,
        file_path: &Path,
    ) -> NGResult<ng_gateway_sdk::southward::probe::DriverProbeInfo> {
        ng_gateway_sdk::southward::probe::probe_driver_library(
            Arc::clone(&self.native_images),
            file_path,
        )
        .await
        .map_err(|error| NGError::DriverError(error.to_string()))
    }

    async fn install_driver(&self, driver_id: i32) -> NGResult<()> {
        let driver = DriverRepository::find_by_id(&self.db, driver_id)
            .await?
            .ok_or_else(|| {
                NGError::ConfigurationError("Driver registration does not exist".into())
            })?;
        let expected = ng_gateway_models::domain::driver::DriverArtifactIdentity::try_from(&driver)
            .map_err(|error| NGError::ConfigurationError(error.to_string()))?;
        self.southward_loader
            .load_driver_library(Path::new(&driver.path), driver_id, &expected)
            .await
            .map_err(|error| NGError::DriverError(error.to_string()))?;
        Ok(())
    }

    async fn uninstall_driver(&self, driver_id: i32) -> NGResult<()> {
        let driver = DriverRepository::find_by_id(&self.db, driver_id)
            .await?
            .ok_or_else(|| {
                NGError::ConfigurationError("Driver registration does not exist".into())
            })?;
        let transaction = self.db.begin().await?;
        DriverRepository::delete(driver_id, &transaction)
            .await
            .map_err(NGError::from)?;
        transaction.commit().await?;
        // The process image/sink owner outlives every external native trait object.
        self.southward_loader.unregister(driver_id).await;
        fs::remove_file(&driver.path).await.map_err(|error| NGError::IoError(std::io::Error::new(error.kind(),
            format!("Driver registration {driver_id} was removed, but its original artifact could not be removed: {error}"))))?;
        Ok(())
    }
}

#[async_trait]
impl PluginRuntimeCmd for NGGateway {
    async fn probe_plugin(
        &self,
        file_path: &Path,
    ) -> NGResult<ng_gateway_sdk::northward::probe::NorthwardProbeInfo> {
        ng_gateway_sdk::northward::probe::probe_north_library(
            Arc::clone(&self.native_images),
            file_path,
        )
        .await
        .map_err(|error| NGError::DriverError(error.to_string()))
    }

    async fn install_plugin(&self, plugin_id: i32, file_path: &Path) -> NGResult<()> {
        let expected = PluginRepository::find_by_id(plugin_id)
            .await?
            .ok_or_else(|| {
                NGError::ConfigurationError("Northward registration does not exist".into())
            })?;
        self.northward_loader
            .load_library(file_path, plugin_id, &expected)
            .await
            .map_err(|error| NGError::DriverError(error.to_string()))?;
        Ok(())
    }

    #[inline]
    async fn uninstall_plugin(&self, plugin_id: i32, _file_path: &Path) -> NGResult<()> {
        // Check if plugin is referenced by any apps
        if AppRepository::exists_by_plugin_id(plugin_id).await? {
            return Err(NGError::Error(
                "Associated northward apps exist, uninstallation not supported".to_string(),
            ));
        }

        // Unregister registry entry if exists
        self.northward_loader.unregister(plugin_id).await;
        // Remove file best-effort
        let _ = fs::remove_file(_file_path).await;
        Ok(())
    }
}

#[async_trait]
impl AppRuntimeCmd for NGGateway {
    #[inline]
    async fn create_app(&self, app: NewApp) -> NGResult<()> {
        let ctx = NGAppContext::instance().await;
        let settings = ctx.settings()?;
        self.app_configuration
            .create(app, settings.general.northward.start_timeout_ms())
            .await
    }

    #[inline]
    async fn update_app(&self, app: UpdateApp) -> NGResult<()> {
        let ctx = NGAppContext::instance().await;
        let settings = ctx.settings()?;
        self.app_configuration
            .update(app, settings.general.northward.start_timeout_ms())
            .await
    }

    #[inline]
    async fn delete_app(&self, app_id: i32, expected_revision: String) -> NGResult<()> {
        self.app_configuration
            .delete(app_id, expected_revision)
            .await
    }

    #[inline]
    async fn change_app_status(&self, change: ChangeAppStatus) -> NGResult<()> {
        let ctx = NGAppContext::instance().await;
        let settings = ctx.settings()?;
        self.app_configuration
            .change_status(change, settings.general.northward.start_timeout_ms())
            .await
    }
}

#[async_trait]
impl AppSubRuntimeCmd for NGGateway {
    #[inline]
    async fn create_sub(&self, sub: NewAppSub) -> NGResult<()> {
        let created =
            AppSubRepository::create::<DatabaseConnection>(sub.into_active_model(), None).await?;

        self.northward_manager
            .update_subscription(created.app_id, created)
            .await?;

        Ok(())
    }

    #[inline]
    async fn update_sub(&self, sub: UpdateAppSub) -> NGResult<()> {
        let updated =
            AppSubRepository::update::<DatabaseConnection>(sub.into_active_model(), None).await?;

        self.northward_manager
            .update_subscription(updated.app_id, updated)
            .await?;

        Ok(())
    }

    #[inline]
    async fn delete_sub(&self, id: i32) -> NGResult<()> {
        let sub = AppSubRepository::find_by_id(id)
            .await?
            .ok_or(NGError::Error(
                "Northward subscription not found".to_string(),
            ))?;

        AppSubRepository::delete::<DatabaseConnection>(id, None).await?;
        self.northward_manager.remove_subscription(sub.app_id);
        Ok(())
    }
}

impl NGGateway {
    /// Get a reference to the gateway-owned metrics hub.
    ///
    /// # Notes
    /// - This is the **single source of truth** for Prometheus metrics in this process.
    /// - This intentionally avoids a global singleton; the gateway owns the hub.
    #[inline]
    pub fn metrics_hub(&self) -> &NGMetricsHub {
        &self.metrics_hub
    }

    async fn load_northward_config(
        conn: &DatabaseConnection,
    ) -> NGResult<Vec<(AppModel, Option<AppSubModel>)>> {
        Ok(AppRepository::find_with_sub(conn).await?)
    }

    async fn register_gateway_commands_with(this: &Arc<Self>) {
        let registry = gateway_command_registry();
        registry.insert(
            "get_status".to_string(),
            GetStatusHandler::new(Arc::clone(this)),
        );
    }

    fn spawn_data_forwarder_task(
        host_runtime: &tokio::runtime::Handle,
        northward_manager: Arc<NGNorthwardManager>,
        southward_manager: Arc<NGSouthwardManager>,
        monitor_hub: Arc<NGRealtimeMonitorHub>,
        bus: Arc<SouthwardDataBus>,
        token: CancellationToken,
    ) -> tokio::task::JoinHandle<()> {
        host_runtime.spawn(
            async move {
                // A failed destination admission stays dirty even without another
                // source observation. Notify carries no values or lifecycle events.
                let retry_ms = southward_manager
                    .runtime
                    .snapshot_gc
                    .cfg
                    .ingress_retry_interval_ms();
                let mut retry = tokio::time::interval(Duration::from_millis(retry_ms));
                retry.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
                loop {
                    let periodic = tokio::select! {
                        _ = token.cancelled() => break,
                        _ = bus.notified() => false,
                        _ = retry.tick() => true,
                    };
                    if bus.take_lifecycle_dirty() || periodic {
                        northward_manager.reconcile_device_lifecycle().await;
                    }
                    for dispatch in southward_manager.take_pending_snapshot_dispatches() {
                        let device_id = dispatch.data.device_id();
                        monitor_hub.broadcast(&dispatch.data);
                        if !northward_manager.route_snapshot(dispatch).await {
                            southward_manager.retry_snapshot_dispatch(device_id);
                        }
                    }
                }
            }
            .in_current_span(),
        )
    }

    #[inline]
    fn spawn_northward_event_processor_task(
        host_runtime: &tokio::runtime::Handle,
        northward_manager: Arc<NGNorthwardManager>,
        control: Arc<ControlRuntime>,
        token: CancellationToken,
        events_bus: Arc<NorthwardEventsBus>,
        mut events_rx: EventsReceiver,
    ) -> tokio::task::JoinHandle<()> {
        host_runtime.spawn(
            async move {
                info!("Unified northward event processor started");
                let mut handlers = JoinSet::new();
                loop {
                    tokio::select! {
                        biased;
                        _ = token.cancelled() => break,
                        result = handlers.join_next(), if !handlers.is_empty() => {
                            if let Some(Err(error)) = result {
                                error!(%error, "Northward command handler terminated unexpectedly");
                            }
                        }
                        maybe_event = events_rx.recv() => {
                            let Some(envelope) = maybe_event else { break; };
                            let permit = tokio::select! {
                                biased;
                                _ = token.cancelled() => break,
                                permit = events_bus.acquire_execution() => match permit {
                                    Ok(permit) => permit,
                                    Err(error) => { error!(%error, "Northward execution budget unavailable"); break; }
                                },
                            };
                            let northward_manager = Arc::clone(&northward_manager);
                            let control = Arc::clone(&control);
                            handlers.spawn(async move {
                                let execution_permit = permit;
                                Self::handle_northward_event(envelope, &northward_manager, &control).await;
                                drop(execution_permit);
                            }.in_current_span());
                        }
                    }
                }
                drop(events_rx);
                // Joining the owned set also releases every admission reservation.
                handlers.shutdown().await;

                info!("✅ Northward event processor stopped");
            }
            .in_current_span(),
        )
    }

    /// Start the sole authoritative-state forwarder.
    async fn setup_data_forwarding(&self) -> NGResult<()> {
        let mut tasks = self.forwarding_tasks.write().await;
        if !tasks.is_empty() {
            return Err(NGError::InvalidStateError(
                "Data forwarding already started".to_string(),
            ));
        }
        tasks.push(Self::spawn_data_forwarder_task(
            &self.host_runtime,
            Arc::clone(&self.northward_manager),
            Arc::clone(&self.southward_manager),
            Arc::clone(&self.monitor_hub),
            Arc::clone(&self.southward_data_bus),
            self.shutdown_token.clone(),
        ));
        Ok(())
    }

    /// Rebuild the northward events queue (apps/plugins -> gateway event processor) with a new capacity.
    ///
    /// This is used by runtime tuning for `general.northward.queue_capacity`.
    pub async fn rebuild_northward_events_queue(&self, capacity: usize) -> NGResult<()> {
        let capacity = capacity.max(1);
        let (tx, rx) = bounded(&self.metrics_hub, "northward_events", capacity)?;
        self.northward_events_bus.swap_sender(tx);

        // If the event processor is not started yet, replace the receiver so the first start uses
        // the new queue. Otherwise, spawn a new processor for the new receiver.
        let mut guard = self.northward_events_rx.write().await;
        if guard.is_some() {
            *guard = Some(rx);
            return Ok(());
        }
        drop(guard);

        let handle = Self::spawn_northward_event_processor_task(
            &self.host_runtime,
            Arc::clone(&self.northward_manager),
            Arc::clone(&self.control),
            self.shutdown_token.clone(),
            Arc::clone(&self.northward_events_bus),
            rx,
        );
        self.northward_events_tasks.write().await.push(handle);
        Ok(())
    }

    /// Start unified northward event processor
    ///
    /// This creates a single task that processes ALL northward events
    /// from all apps through the shared global event channel.
    ///
    /// Benefits:
    /// - Automatically supports runtime app addition/removal
    /// - Simple and efficient single-channel design
    /// - Symmetric with southward data forwarding
    async fn start_northward_event_processor(&self) -> NGResult<()> {
        // Take the global events receiver (can only be done once)
        let mut events_rx_guard = self.northward_events_rx.write().await;
        let events_rx = events_rx_guard.take().ok_or(NGError::InvalidStateError(
            "Northward events processor already started".to_string(),
        ))?;
        drop(events_rx_guard);

        let handle = Self::spawn_northward_event_processor_task(
            &self.host_runtime,
            Arc::clone(&self.northward_manager),
            Arc::clone(&self.control),
            self.shutdown_token.clone(),
            Arc::clone(&self.northward_events_bus),
            events_rx,
        );

        self.northward_events_tasks.write().await.push(handle);

        Ok(())
    }

    /// Handle a single northward event (unified logic, aligned with new event design)
    ///
    /// This method processes business events from northward plugins.
    /// Connection lifecycle events are now handled via `watch::Receiver<Arc<ConnectionState>>`
    /// in AppActor's connection monitor task.
    ///
    /// # Event Types (Business Events Only)
    /// - `CommandReceived`: Platform sends command to device (route to southbound)
    /// - `WritePoint`: Platform/plugin requests a point write (validate + per-channel serialize + dispatch + async reply)
    /// - `RpcResponseReceived`: Platform responds to RPC request (route to originator)
    ///
    /// # Arguments
    /// * `app_id` - The ID of the app that sent the event
    /// * `event` - The business event to process
    /// * `northward_manager` - Reference to northward manager for sending responses
    /// * `southward_manager` - Reference to southward manager for command execution
    async fn handle_northward_event(
        envelope: NorthwardEventEnvelope,
        northward_manager: &Arc<NGNorthwardManager>,
        control: &Arc<ControlRuntime>,
    ) {
        let (app_id, producer, event, received_at, admission) = envelope.into_parts();
        let Some(source) = producer.upgrade() else {
            return;
        };
        if !northward_manager
            .get_app(app_id)
            .is_some_and(|current| Arc::ptr_eq(&source, &current))
            || source.state() != AppActorState::Running
        {
            warn!(
                app_id,
                "Discarding event from an inactive northward instance"
            );
            return;
        }
        match event {
            NorthwardEvent::CommandReceived(cmd) => {
                let received_at = cmd.received_at.min(received_at);
                info!(
                    app_id = app_id,
                    command_id = %cmd.correlation_id,
                    command_key = %cmd.key,
                    target_type = ?cmd.target_type,
                    "Processing command from northward app"
                );

                // Process command based on target type
                let response = match cmd.target_type {
                    TargetType::Gateway => Self::handle_gateway_commands(cmd).await,
                    TargetType::SubDevice => {
                        Self::handle_subdevice_commands(cmd, control, &source, received_at).await
                    }
                };

                // Send response back to the app
                Self::reply_to_source(&source, NorthwardData::RpcResponse(response)).await;
            }

            NorthwardEvent::WritePoint(req) => {
                let received_at = req.received_at.min(received_at);
                Self::handle_write_point(req, &source, control, received_at).await;
            }

            NorthwardEvent::RpcResponseReceived(response) => {
                info!(
                    app_id = app_id,
                    request_id = %response.request_id,
                    success = response.result.is_some(),
                    "RPC response received from northward app"
                );
                // TODO: Implement RPC response handling
                // This could be used for request-response patterns
                // where the gateway sends RPC to the platform and waits for response
            }
        }
        admission.release();
    }

    /// A plugin receives durable protocol state, never an echo of its requested value.
    async fn handle_write_point(
        req: WritePoint,
        source: &Arc<AppActor>,
        control: &Arc<ControlRuntime>,
        received_at: Instant,
    ) {
        let caller = ControlCaller {
            user: None,
            principal: format!("app:{}", source.app_id()),
            scope: "control".into(),
            idempotency_key: req.idempotency_key.clone(),
            timeout_ms: req.timeout_ms,
            expected_configuration_revision: None,
            expected_target: Default::default(),
            received_at,
        };
        let result = async {
            let deadline = received_at + control.coordinator.timeout(req.timeout_ms)?;
            let operation = control
                .submit(
                    ControlRequest::PointWrite {
                        point_id: req.point_id,
                        value: ControlValue::Typed(req.value),
                    },
                    caller,
                    Some(Arc::clone(source)),
                )
                .await?;
            control
                .coordinator
                .wait(operation.operation_id, deadline)
                .await?;
            control
                .details(operation.operation_id)
                .await?
                .ok_or_else(|| NGError::InvalidStateError("Control evidence is missing".into()))
        }
        .await;
        let response = match result {
            Ok(details) => {
                let operation = &details.operation;
                let last = details.events.last();
                WritePointResponse {
                    request_id: req.request_id,
                    point_id: req.point_id,
                    device_id: operation.device_id,
                    device_name: Arc::from(
                        operation
                            .target_snapshot
                            .get("deviceName")
                            .and_then(serde_json::Value::as_str)
                            .unwrap_or(""),
                    ),
                    point_key: Arc::from(
                        operation
                            .target_snapshot
                            .get("pointKey")
                            .and_then(serde_json::Value::as_str)
                            .unwrap_or(""),
                    ),
                    result: WritePointResult::Operation {
                        receipt: ControlReceipt {
                            operation_id: operation.operation_id,
                            state: operation.state,
                            phase: operation.phase,
                            reason: last.map(|event| event.reason.clone()).unwrap_or_default(),
                            evidence: last.and_then(|event| event.evidence.clone()),
                        },
                    },
                    completed_at: Utc::now(),
                }
            }
            Err(error) => WritePointResponse::rejected(
                req.request_id,
                req.point_id,
                0,
                Arc::from(""),
                Arc::from(""),
                WritePointError::new(
                    match &error {
                        NGError::ResourceExhausted(_) => WritePointErrorKind::ResourceExhausted,
                        NGError::ConfigurationError(_) | NGError::ConfigurationConflict(_) => {
                            WritePointErrorKind::InvalidRequest
                        }
                        NGError::Timeout(_) => WritePointErrorKind::QueueTimeout,
                        _ => WritePointErrorKind::DriverError,
                    },
                    error.to_string(),
                ),
                Utc::now(),
            ),
        };
        Self::reply_to_source(source, NorthwardData::WritePointResponse(response)).await;
    }

    /// Replies remain bound to the producing instance even if its app ID is reused.
    async fn reply_to_source(source: &AppActor, response: NorthwardData) {
        match source.send_data(Arc::new(response)).await {
            Ok(true) => {}
            Ok(false) => warn!(
                app_id = source.app_id(),
                "Control response admission rejected by the originating app"
            ),
            Err(error) => {
                warn!(app_id=source.app_id(), %error, "Control response could not reach its originating app instance")
            }
        }
    }

    async fn handle_gateway_commands(cmd: Command) -> ClientRpcResponse {
        let registry = gateway_command_registry();
        // IMPORTANT: never hold DashMap guards across `.await`.
        let handler = registry
            .get(cmd.key.as_str())
            .map(|entry| Arc::clone(entry.value()));
        if let Some(handler) = handler {
            match handler.handle(&cmd).await {
                Ok(value) => ClientRpcResponse::success(
                    cmd.correlation_id,
                    cmd.target_type,
                    0,
                    cmd.device_name,
                    value,
                ),
                Err(e) => ClientRpcResponse::error(
                    cmd.correlation_id,
                    cmd.target_type,
                    0,
                    cmd.device_name,
                    format!("{e}"),
                ),
            }
        } else {
            ClientRpcResponse::error(
                cmd.correlation_id,
                cmd.target_type,
                0,
                cmd.device_name,
                "Command not found".to_string(),
            )
        }
    }

    async fn handle_subdevice_commands(
        mut cmd: Command,
        control: &Arc<ControlRuntime>,
        source: &Arc<AppActor>,
        received_at: Instant,
    ) -> ClientRpcResponse {
        let Some(idempotency_key) = cmd.idempotency_key else {
            return ClientRpcResponse::error(cmd.correlation_id,cmd.target_type,cmd.device_id.unwrap_or_default(),cmd.device_name,
                "A stable business idempotencyKey is required for device controls; correlation identifiers are not execution identities".into());
        };
        let caller = ControlCaller {
            user: None,
            principal: format!("app:{}", source.app_id()),
            scope: "control".into(),
            idempotency_key,
            timeout_ms: cmd.timeout_ms,
            expected_configuration_revision: None,
            expected_target: Default::default(),
            received_at,
        };
        let request = if cmd.key == POINT_WRITE_RPC_METHOD {
            let Some(device_name) = cmd.device_name.clone() else {
                return ClientRpcResponse::error(
                    cmd.correlation_id,
                    cmd.target_type,
                    cmd.device_id.unwrap_or_default(),
                    cmd.device_name,
                    "Point RPC requires a sub-device name".into(),
                );
            };
            let point: RpcPointWriteParameters =
                match serde_json::from_value(cmd.params.take().unwrap_or_default()) {
                    Ok(point) => point,
                    Err(error) => {
                        return ClientRpcResponse::error(
                            cmd.correlation_id,
                            cmd.target_type,
                            cmd.device_id.unwrap_or_default(),
                            cmd.device_name,
                            format!("Point RPC requires exact pointKey and value: {error}"),
                        );
                    }
                };
            if point.point_key.trim().is_empty()
                || point.point_key.chars().any(char::is_control)
                || !matches!(
                    point.value,
                    serde_json::Value::Bool(_)
                        | serde_json::Value::Number(_)
                        | serde_json::Value::String(_)
                )
            {
                return ClientRpcResponse::error(
                    cmd.correlation_id,
                    cmd.target_type,
                    cmd.device_id.unwrap_or_default(),
                    cmd.device_name,
                    "Point RPC target or value is invalid".into(),
                );
            }
            ControlRequest::DevicePointWrite {
                device_id: cmd.device_id,
                device_name,
                point_key: point.point_key,
                value: ControlValue::Json(point.value),
            }
        } else {
            ControlRequest::DeviceAction {
                device_id: cmd.device_id,
                device_name: cmd.device_name.clone(),
                command: cmd.key,
                params: cmd.params,
            }
        };
        match control
            .submit(request, caller, Some(Arc::clone(source)))
            .await
        {
            Ok(operation) => ClientRpcResponse::success(
                cmd.correlation_id,
                cmd.target_type,
                operation.device_id,
                cmd.device_name,
                serde_json::json!({
                    "operationId": operation.operation_id,
                    "state": operation.state,
                }),
            ),
            Err(error) => ClientRpcResponse::error(
                cmd.correlation_id,
                cmd.target_type,
                cmd.device_id.unwrap_or_default(),
                cmd.device_name,
                error.to_string(),
            ),
        }
    }

    #[inline]
    /// Get comprehensive gateway status
    pub async fn get_snapshot(&self) -> GatewayStatusSnapshot {
        let state = self.state.read().await.clone();
        let uptime = self
            .start_time
            .map(|t| Utc::now() - t)
            .unwrap_or(chrono::Duration::zero());

        self.metrics_hub.build_gateway_snapshot(
            state,
            env!("CARGO_PKG_VERSION").to_string(),
            uptime,
        )
    }

    #[inline]
    /// Get current gateway state
    pub async fn get_state(&self) -> GatewayState {
        self.state.read().await.clone()
    }

    #[inline]
    /// Check if gateway is running
    pub async fn is_running(&self) -> bool {
        matches!(*self.state.read().await, GatewayState::Running)
    }

    #[inline]
    /// Get channel manager reference
    pub fn get_southward_manager(&self) -> &Arc<NGSouthwardManager> {
        &self.southward_manager
    }

    #[inline]
    /// Get northward manager reference
    pub fn get_northward_manager(&self) -> &Arc<NGNorthwardManager> {
        &self.northward_manager
    }

    #[inline]
    /// Get collection engine reference
    pub fn get_collector(&self) -> &NGCollector {
        &self.collector
    }

    /// Pause the gateway (stop collection but keep connections)
    pub async fn pause(&self) -> NGResult<()> {
        info!("Pausing gateway");

        *self.state.write().await = GatewayState::Pausing;

        // Stop collection engine but keep managers running
        if let Err(error) = self.collector.pause().await {
            *self.state.write().await = GatewayState::Error {
                message: error.to_string(),
                recoverable: false,
            };
            return Err(error);
        }
        *self.state.write().await = GatewayState::Paused;

        info!("Gateway paused successfully");
        Ok(())
    }

    /// Resume the gateway from paused state
    pub async fn resume(&self) -> NGResult<()> {
        info!("Resuming gateway");

        let current_state = self.state.read().await.clone();
        if !matches!(current_state, GatewayState::Paused) {
            return Err(NGError::InvalidStateError(format!(
                "Cannot resume gateway from state: {:?}",
                current_state
            )));
        }

        // Restart collection engine
        self.collector.start().await?;
        *self.state.write().await = GatewayState::Running;

        info!("Gateway resumed successfully");
        Ok(())
    }
}

#[inline]
fn current_os_type() -> OsType {
    if cfg!(target_os = "windows") {
        OsType::Windows
    } else if cfg!(target_os = "macos") {
        OsType::Mac
    } else if cfg!(target_os = "linux") {
        OsType::Linux
    } else {
        OsType::Unknown
    }
}

#[inline]
fn current_os_arch() -> OsArch {
    if cfg!(target_arch = "x86_64") {
        OsArch::X86_64
    } else if cfg!(target_arch = "aarch64") {
        OsArch::Arm64
    } else if cfg!(target_arch = "arm") {
        OsArch::Arm
    } else {
        OsArch::Unknown
    }
}

async fn join_shutdown_tasks(
    tasks: &RwLock<Vec<tokio::task::JoinHandle<()>>>,
    deadline: tokio::time::Instant,
) -> NGResult<()> {
    let mut tasks = tasks.write().await;
    while let Some(task) = tasks.last_mut() {
        let result = timeout_at(deadline, task).await.map_err(|_| {
            NGError::ShutdownError("gateway task deadline exceeded; owner retained".into())
        })?;
        tasks.pop();
        result.map_err(|error| {
            NGError::ShutdownError(format!("gateway task did not exit safely: {error}"))
        })?;
    }
    Ok(())
}
