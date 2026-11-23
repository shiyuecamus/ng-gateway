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
        actor::AppActor,
        bus::{processor::QueueCutover, NorthwardEventEnvelope, NorthwardEventsBus},
        configuration::AppConfigurationOwner,
        loader::NorthwardLoader,
        manager::NGNorthwardManager,
    },
    realtime::NGRealtimeMonitorHub,
    southward::{
        bus::SouthwardDataBus, index::RuntimeIndex, loader::SouthwardLoader, NGSouthwardManager,
    },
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
};
use ng_gateway_error::{init::InitContextError, NGError, NGResult};
use ng_gateway_models::web::input::RequestInput;
use ng_gateway_models::{
    authentication::AuthenticationAuthority,
    core::metrics::{AppActorState, GatewayStatusSnapshot},
    domain::{
        action::{NewAction, UpdateAction},
        app::{ChangeAppStatus, NewApp, UpdateApp},
        app_sub::{NewAppSub, UpdateAppSub},
        channel::{ChangeChannelStatus, NewChannel, UpdateChannel},
        control::ControlOperation,
        control_request::{ControlCaller, ControlOperationDetails, ControlRequest, ControlValue},
        device::{ChangeDeviceStatus, NewDevice, UpdateDevice},
        point::{NewPoint, UpdatePoint},
        resource_quota::{
            app_configuration::{AppConfigurationQuotaPatch, AppConfigurationQuotaSnapshot},
            auth_admission::{AuthAdmissionQuotaPatch, AuthAdmissionQuotaSnapshot},
            authorization_policy::{
                AuthorizationPolicyQuotaPatch, AuthorizationPolicyQuotaSnapshot,
            },
            capability_admission::{
                CapabilityAdmissionQuotaPatch, CapabilityAdmissionQuotaSnapshot,
            },
            control_admission::{ControlAdmissionQuotaPatch, ControlAdmissionQuotaSnapshot},
            engineering_admission::{
                EngineeringAdmissionQuotaPatch, EngineeringAdmissionQuotaSnapshot,
            },
            engineering_assets::EngineeringAssetQuotaPatch,
            engineering_browse::EngineeringBrowseQuotaPatch,
            engineering_comparison::EngineeringComparisonQuotaPatch,
            engineering_mapping::EngineeringMappingQuotaPatch,
            engineering_publication::{
                EngineeringPublicationQuotaPatch, EngineeringPublicationQuotaSnapshot,
                EngineeringPublicationUsage,
            },
            engineering_source::EngineeringSourceQuotaPatch,
            engineering_validator::{
                EngineeringValidatorQuotaPatch, EngineeringValidatorQuotaSnapshot,
            },
            ethernet_capture::{EthernetCaptureQuotaPatch, EthernetCaptureQuotaSnapshot},
            login_admission::{LoginAdmissionQuotaPatch, LoginAdmissionQuotaSnapshot},
            native_libraries::{NativeLibraryQuotaPatch, NativeLibraryQuotaSnapshot},
            northward_app_queue::{AppQueueQuotaChangeRequest, NorthwardAppQueueSnapshot},
            northward_events::NorthwardEventsQuotaPatch,
            northward_queue::{
                NorthwardEventQueueLimit, NorthwardEventQueueQuotaPatch,
                NorthwardEventQueueQuotaSnapshot,
            },
            session_admission::{
                ActiveSessionQuotaSample, SessionAdmissionQuotaPatch, SessionAdmissionQuotaSnapshot,
            },
            southward_configuration::{
                SouthwardConfigurationQuotaPatch, SouthwardConfigurationQuotaSnapshot,
            },
            southward_materials::{SouthwardMaterialQuotaPatch, SouthwardMaterialQuotaSnapshot},
            southward_retained_state::{
                ChannelRetainedStateQuotaSnapshot, SouthwardRetainedStateQuotaPatch,
                SouthwardRetainedStateQuotaSnapshot,
            },
            web_http_ingress::{
                HttpIngressQuotaPatch, HttpIngressQuotaSnapshot, HttpIngressQuotaSource,
                QuotaManagementSnapshot, QuotaManagementSource,
            },
            web_template_transport::{
                WebTemplateQuotaSource, WebTemplateTransportQuotaPatch,
                WebTemplateTransportQuotaSnapshot,
            },
            web_template_workbook::{
                WebTemplateWorkbookQuotaPatch, WebTemplateWorkbookQuotaSnapshot,
            },
            web_tls::{
                WebTlsPemQuotaPatch, WebTlsQuotaSnapshot, WebTlsQuotaSource, WebTlsWorkQuotaPatch,
            },
            web_ui_preparation::{
                WebUiPreparationQuotaPatch, WebUiPreparationQuotaSnapshot, WebUiQuotaSource,
            },
            web_ui_response::{WebUiResponseQuotaPatch, WebUiResponseQuotaSnapshot},
            websocket_admission::{
                WebSocketAdmissionQuotaPatch, WebSocketAdmissionQuotaSnapshot, WebSocketQuotaSource,
            },
            websocket_traffic::{WebSocketTrafficQuotaPatch, WebSocketTrafficQuotaSnapshot},
            ExtensionStoreQuotaPatch, GlobalQuotaResource, NorthwardEventsQuotaSnapshot,
            ProcessRssObservation, QuotaAmount, QuotaApplyContext, QuotaPolicyWitness,
            QuotaPublicationGrant, QuotaUsage,
        },
        system_settings::{LogLevel, RuntimeSettingKey},
    },
    entities::{app::Model as AppModel, app_sub::Model as AppSubModel},
    enums::{
        common::{OsArch, OsType},
        core::GatewayState,
    },
    lifecycle::StartupContext,
    settings::{
        ControlAdmissionQuotaLimits, NorthwardEventQuotaLimits, Settings,
        SouthwardRetainedStateLimits,
    },
    web::PrometheusTextPayload,
    ActionRuntimeCmd, AppRuntimeCmd, AppSubRuntimeCmd, ChannelRuntimeCmd, DbManager,
    DeviceRuntimeCmd, DriverRuntimeCmd, Gateway, NorthwardManager, PluginRuntimeCmd,
    PointRuntimeCmd, RealtimeMonitorHub, SouthwardManager,
};
use ng_gateway_repository::{
    app::AppRepository, configuration_change::ConfigurationChange, driver::DriverRepository,
    plugin::PluginRepository,
};
use ng_gateway_runtime::{
    admission::{ByteLease, DataLease},
    allocation::{self, BackingOwner},
};
use ng_gateway_sdk::{
    control_operation::ControlReceipt,
    error::{DriverError, NorthwardError},
    northward::{
        model::{
            ClientRpcResponse, Command, QueuePolicy, WritePoint, WritePointError,
            WritePointResponse, WritePointResponseTarget, POINT_WRITE_RPC_METHOD,
        },
        types::TargetType,
        NorthwardData, NorthwardEvent,
    },
    southward::types::Status,
};
use sea_orm::{DatabaseConnection, TransactionTrait};
use serde::Deserialize;
use std::{
    collections::HashMap,
    path::Path,
    sync::{Arc, OnceLock},
    time::{Duration, Instant},
};
use tokio::{
    fs,
    sync::{oneshot, RwLock},
    time::timeout_at,
};
use tokio_util::sync::CancellationToken;
use tracing::{error, info, instrument, warn, Instrument};
use uuid::Uuid;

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
    capabilities: Arc<crate::capability::CapabilityOwner>,
    engineering_publication: Arc<crate::engineering::publication::PublicationService>,
    /// Component tasks outlive HTTP workers and bind to this process runtime.
    host_runtime: tokio::runtime::Handle,
    db: DatabaseConnection,
    /// Original startup source for scoped policy drift observations.
    quota_settings: Settings,
    native_images: Arc<ng_gateway_sdk::plugin_identity::resident::NativeImageRegistry>,
    configuration: Arc<ConfigurationCoordinator>,
    app_configuration: Arc<AppConfigurationOwner>,
    control: Arc<ControlRuntime>,
    /// The process startup retains the exact Web quota owner after listener activation.
    http_ingress: OnceLock<allocation::Shared<dyn HttpIngressQuotaSource>>,
    websocket_admission: OnceLock<Arc<dyn WebSocketQuotaSource>>,
    web_ui_preparation: OnceLock<Arc<dyn WebUiQuotaSource>>,
    web_tls: OnceLock<Arc<dyn WebTlsQuotaSource>>,
    web_template: OnceLock<Arc<dyn WebTemplateQuotaSource>>,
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
    retirement: tokio::sync::Mutex<GatewayRetirement>,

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
    fn capabilities(&self) -> Arc<dyn ng_gateway_models::domain::capability::Capabilities> {
        Arc::clone(&self.capabilities)
            as Arc<dyn ng_gateway_models::domain::capability::Capabilities>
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
    #[instrument(name = "gateway-prepare", skip_all)]
    async fn prepare(
        settings: &Settings,
        db_manager: Arc<dyn DbManager>,
        execution: ng_gateway_runtime::execution::RuntimeContext,
    ) -> NGResult<Arc<Self>, InitContextError> {
        info!("Initializing NGGateway with enhanced architecture");

        execution
            .ensure_current()
            .map_err(|cause| InitContextError::Component {
                stage: "gateway preparation original runtime domain",
                cause: Box::new(cause),
            })?;
        let host_runtime = execution.handle().clone();
        let original_runtime = execution.allocation_budget().clone();

        let conn = db_manager
            .get_connection()
            .map_err(|cause| InitContextError::Component {
                stage: "gateway preparation",
                cause: Box::new(cause),
            })?;

        let authentication = crate::auth::AuthenticationService::new(
            conn.clone(),
            settings,
            host_runtime.clone(),
            original_runtime.clone(),
        )
        .await
        .map_err(|cause| InitContextError::Component {
            stage: "gateway preparation",
            cause: Box::new(cause),
        })?;
        let engineering = EngineeringService::new(
            settings.general.engineering.clone(),
            conn.clone(),
            host_runtime.clone(),
            Arc::clone(&authentication)
                as Arc<dyn ng_gateway_models::authentication::AuthenticationAuthority>,
            original_runtime.clone(),
        )
        .await
        .map_err(|cause| InitContextError::Component {
            stage: "gateway preparation",
            cause: Box::new(cause),
        })?;

        let (os_type, os_arch) = (current_os_type(), current_os_arch());

        // Initialize the metrics hub (single source of truth) owned by this gateway instance.
        let metrics_hub =
            Arc::new(
                NGMetricsHub::new().map_err(|cause| InitContextError::Component {
                    stage: "gateway preparation",
                    cause: Box::new(cause),
                })?,
            );

        let southward_data_bus = Arc::new(SouthwardDataBus::new());

        // Create bounded northward events channel (single consumer) for event routing
        let (northward_events_tx, northward_events_rx): (EventsSender, EventsReceiver) = bounded(
            &metrics_hub,
            "northward_events",
            settings.general.northward.queue_capacity(),
        )
        .map_err(|cause| InitContextError::Component {
            stage: "gateway preparation",
            cause: Box::new(cause),
        })?;
        let northward_events_bus = Arc::new(
            NorthwardEventsBus::new(northward_events_tx, &settings.general.northward).map_err(
                |cause| InitContextError::Component {
                    stage: "gateway preparation",
                    cause: Box::new(cause),
                },
            )?,
        );

        let native_images =
            ng_gateway_sdk::plugin_identity::resident::NativeImageRegistry::process(
                (&settings.general.native_libraries).into(),
                &original_runtime,
                execution.worker_threads().get(),
            )
            .map_err(|cause| InitContextError::Component {
                stage: "gateway preparation",
                cause: Box::new(cause),
            })?;
        // Initialize driver system
        // Recover old intentions before artifact refresh can inspect their physical claims.
        let coordinator = ControlCoordinator::new(
            conn.clone(),
            settings.general.control.clone(),
            original_runtime.clone(),
        )
        .map_err(|cause| InitContextError::Component {
            stage: "gateway preparation",
            cause: Box::new(cause),
        })?;
        // One startup receipt covers recovery and builtin synchronization. Returned
        // recovery errors retain it; successful synchronization logs before it retires.
        let artifact_receiving =
            ng_gateway_runtime::allocation::Shared::try_new(&original_runtime, || {
                ng_gateway_runtime::admission::DataLease::from(
                    ng_gateway_runtime::admission::ByteLease::new(original_runtime.clone()),
                )
            })
            .map_err(|_| InitContextError::Component {
                stage: "builtin fingerprint data admission",
                cause: Box::new(NGError::DataAdmission),
            })?;
        coordinator
            .recover(&artifact_receiving)
            .await
            .map_err(|cause| InitContextError::Component {
                stage: "gateway preparation",
                cause: Box::new(BackingOwner::new(cause, artifact_receiving.clone())),
            })?;
        if let Err(error) = crate::artifacts::BuiltinArtifacts::sync(
            &conn,
            Arc::clone(&native_images),
            coordinator.capacity(),
            &artifact_receiving,
        )
        .await
        {
            // Unknown controls retain the old definition and stay reachable for reconciliation.
            // Each loader still checks the persisted identity before runtime initialization.
            error!(%error, "Builtin artifact refresh rejected; retained definitions and control evidence remain available");
        }

        drop(artifact_receiving);

        let southward_registry = Arc::new(DashMap::new());
        let southward_loader =
            SouthwardLoader::new(Arc::clone(&southward_registry), Arc::clone(&native_images));

        // Load enabled drivers for current platform from DB and register
        let enabled = DriverRepository::find_by_platform(os_type, os_arch, Some(&conn))
            .await
            .map_err(|cause| InitContextError::Component {
                stage: "gateway preparation",
                cause: Box::new(cause),
            })?;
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
        .map_err(|cause| InitContextError::Component {
            stage: "gateway preparation",
            cause: Box::new(cause),
        })?;
        let southward_manager = Arc::new(
            NGSouthwardManager::new(
                southward_registry,
                Arc::clone(&metrics_hub),
                Arc::clone(&southward_cfg),
                Arc::clone(&revocations) as Arc<dyn ng_gateway_sdk::revocation::Authority>,
                Arc::clone(&engineering) as Arc<dyn ng_gateway_sdk::engineering::Originals>,
                original_runtime.clone(),
            )
            .map_err(|cause| InitContextError::Component {
                stage: "gateway preparation",
                cause: Box::new(cause),
            })?,
        );

        // Initialize northward system
        let northward_registry = Arc::new(DashMap::new());
        let northward_loader = Arc::new(NorthwardLoader::new(
            Arc::clone(&northward_registry),
            Arc::clone(&native_images),
        ));

        // Load enabled northward plugins for current platform from DB
        let plugins = PluginRepository::find_by_platform(os_type, os_arch, Some(&conn))
            .await
            .map_err(|cause| InitContextError::Component {
                stage: "gateway preparation",
                cause: Box::new(cause),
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
            settings.general.northward.extension_store,
        )
        .map_err(|cause| InitContextError::Component {
            stage: "gateway preparation",
            cause: Box::new(cause),
        })?;

        let capabilities = crate::capability::CapabilityOwner::new(
            host_runtime.clone(),
            Arc::clone(&southward_manager),
            Arc::clone(&northward_manager),
            Arc::clone(&authentication)
                as Arc<dyn ng_gateway_models::authentication::AuthenticationAuthority>,
            settings.general.capabilities,
            Duration::from_millis(settings.web.json_body_timeout_ms),
        )
        .map_err(|cause| InitContextError::Component {
            stage: "gateway preparation",
            cause: Box::new(cause),
        })?;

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
            engineering: Some(Arc::clone(&engineering)),
            publication_limits: (&settings.general.engineering).into(),
            control_capacity: ng_gateway_models::domain::control::ControlCapacity::from(
                &settings.general.control,
            ),
            host_runtime: host_runtime.clone(),
            original: original_runtime.clone(),
        })
        .map_err(|cause| InitContextError::Component {
            stage: "configuration coordinator preparation",
            cause: Box::new(cause),
        })?;
        let control_authentication = Arc::clone(&authentication);
        engineering
            .bind_capabilities(Arc::clone(&capabilities)
                as Arc<dyn ng_gateway_models::domain::capability::Capabilities>)
            .map_err(|cause| InitContextError::Component {
                stage: "gateway preparation",
                cause: Box::new(cause),
            })?;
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
            settings.general.northward.clone(),
        )
        .map_err(|cause| InitContextError::Component {
            stage: "gateway preparation",
            cause: Box::new(cause),
        })?;
        let gateway = Arc::new(Self {
            revocations,
            authentication,
            engineering,
            capabilities,
            engineering_publication,
            host_runtime,
            db: conn.clone(),
            quota_settings: settings.clone(),
            native_images,
            configuration,
            app_configuration,
            control,
            http_ingress: OnceLock::new(),
            websocket_admission: OnceLock::new(),
            web_ui_preparation: OnceLock::new(),
            web_tls: OnceLock::new(),
            web_template: OnceLock::new(),
            metrics_hub: Arc::clone(&metrics_hub),
            northward_manager,
            northward_loader,
            southward_loader,
            southward_manager: Arc::clone(&southward_manager),
            collector,
            state: Arc::new(RwLock::new(GatewayState::Uninitialized)),
            retirement: tokio::sync::Mutex::new(GatewayRetirement::default()),
            southward_data_bus: Arc::clone(&southward_data_bus),
            northward_events_bus: Arc::clone(&northward_events_bus),
            northward_events_rx: Arc::new(RwLock::new(Some(northward_events_rx))),
            monitor_hub: Arc::new(NGRealtimeMonitorHub::new()),
            start_time: Some(Utc::now()),
            forwarding_tasks: Arc::new(RwLock::new(Vec::new())),
            northward_events_tasks: Arc::new(RwLock::new(Vec::new())),
            shutdown_token,
        });

        info!("Gateway owners prepared without background activation");
        Ok(gateway)
    }

    #[instrument(name = "gateway-start", skip_all)]
    async fn start(self: Arc<Self>, context: StartupContext) -> NGResult<()> {
        {
            let mut state = self.state.write().await;
            context.check()?;
            if *state != GatewayState::Uninitialized {
                return Err(NGError::InvalidStateError(
                    "Gateway is not prepared for its first activation".into(),
                ));
            }
            *state = GatewayState::Initializing;
        }
        // Common already holds this exact Arc before any background owner starts.
        context.check()?;
        self.southward_manager.start_snapshot_gc();
        let northward_config = Self::load_northward_config(&self.db).await?;
        context.check()?;
        self.northward_manager
            .initialize_topology(
                northward_config,
                &self.northward_events_bus,
                &self.db,
                &self.quota_settings,
                &context,
            )
            .await?;
        context.check()?;
        // Close the semantic loop for cdylib log level control:
        // lease/override changes (including expiry) => `ng_driver_set_max_level` / `ng_plugin_set_max_level`.
        //
        // Best-effort: install once and align all loaded libs to current effective global level.
        if let Some(rt) = log_control::global() {
            let installed = log_control::set_change_sink(Arc::new(CdyLibLogOverrideSink {
                driver_loader: self.southward_loader.clone(),
                index: self.southward_manager.runtime_index(),
                plugin_loader: Arc::clone(&self.northward_loader),
                northward_manager: Arc::clone(&self.northward_manager),
            }));
            if !installed {
                warn!("Log override change sink already installed; skipping");
            }
            let desired: u8 = rt.overrides().effective_global_level().into();
            let _ = self.southward_loader.set_max_level_all(desired);
            let _ = self.northward_loader.set_max_level_all(desired);
        }

        Self::register_gateway_commands_with(&self).await;
        context.check()?;
        self.collector.start().await?;
        context.check()?;
        self.setup_data_forwarding().await?;
        context.check()?;
        self.start_northward_event_processor().await?;
        context.check()?;
        self.configuration.restore().await?;
        let mut state = self.state.write().await;
        context.check()?;
        *state = GatewayState::Running;
        info!("Gateway activation completed under original startup witnesses");
        Ok(())
    }

    async fn confirm_quota_startup(&self, context: &StartupContext) {
        if let Err(error) = context.check() {
            warn!(%error, "Quota boot receipt needs recovery");
            return;
        }
        let scope = match ng_gateway_repository::resource_quota::unresolved_resource(&self.db).await
        {
            Ok(Some(scope)) => scope,
            Ok(None) => return,
            Err(error) => {
                warn!(%error, "The unresolved quota boot receipt could not be identified");
                return;
            }
        };
        let budget = &self.control.coordinator.original;
        let result =
            match scope {
                GlobalQuotaResource::ExtensionStore => {
                    crate::quota_recovery::reconcile::<ExtensionStoreQuotaPatch>(
                        &self.db,
                        &self.quota_settings,
                        budget,
                        context,
                        |policy| {
                            let sample = self.northward_manager.extension_store_quota()?;
                            Ok((sample.accepting && sample.has_policy(policy)).then_some(
                                QuotaPolicyWitness {
                                    owner_id: sample.owner_id,
                                    policy_revision: sample.policy_revision,
                                },
                            ))
                        },
                    )
                    .await
                }
                GlobalQuotaResource::NorthwardEvents => {
                    crate::quota_recovery::reconcile::<NorthwardEventsQuotaPatch>(
                        &self.db,
                        &self.quota_settings,
                        budget,
                        context,
                        |policy| {
                            let sample = self.northward_events_bus.quota_snapshot();
                            Ok((sample.accepting && sample.has_policy(policy)).then_some(
                                QuotaPolicyWitness {
                                    owner_id: sample.owner_id,
                                    policy_revision: sample.policy_revision,
                                },
                            ))
                        },
                    )
                    .await
                }
                GlobalQuotaResource::NorthwardEventQueue => {
                    crate::quota_recovery::reconcile::<NorthwardEventQueueQuotaPatch>(
                        &self.db,
                        &self.quota_settings,
                        budget,
                        context,
                        |policy| {
                            let sample = self.northward_events_bus.queue_quota_snapshot();
                            Ok(
                                (sample.accepting && sample.limit.0 == policy.0 as u64).then_some(
                                    QuotaPolicyWitness {
                                        owner_id: sample.owner_id,
                                        policy_revision: sample.policy_revision,
                                    },
                                ),
                            )
                        },
                    )
                    .await
                }
                GlobalQuotaResource::NorthwardAppConfiguration => {
                    crate::quota_recovery::reconcile::<AppConfigurationQuotaPatch>(
                        &self.db,
                        &self.quota_settings,
                        budget,
                        context,
                        |policy| {
                            let sample = self.app_configuration.quota_snapshot();
                            Ok((sample.accepting && sample.has_policy(policy)).then_some(
                                QuotaPolicyWitness {
                                    owner_id: sample.owner_id,
                                    policy_revision: sample.policy_revision,
                                },
                            ))
                        },
                    )
                    .await
                }
                GlobalQuotaResource::SouthwardRetainedState => {
                    crate::quota_recovery::reconcile::<SouthwardRetainedStateQuotaPatch>(
                        &self.db,
                        &self.quota_settings,
                        budget,
                        context,
                        |policy| {
                            let sample = self.southward_retained_state_quota();
                            Ok((sample.accepting && sample.has_policy(policy)).then_some(
                                QuotaPolicyWitness {
                                    owner_id: sample.owner_id,
                                    policy_revision: sample.policy_revision,
                                },
                            ))
                        },
                    )
                    .await
                }
                GlobalQuotaResource::SouthwardConfiguration => {
                    crate::quota_recovery::reconcile::<SouthwardConfigurationQuotaPatch>(
                        &self.db,
                        &self.quota_settings,
                        budget,
                        context,
                        |policy| {
                            let sample = self.southward_configuration_quota()?;
                            Ok((sample.accepting && sample.has_policy(policy)).then_some(
                                QuotaPolicyWitness {
                                    owner_id: sample.owner_id,
                                    policy_revision: sample.policy_revision,
                                },
                            ))
                        },
                    )
                    .await
                }
                GlobalQuotaResource::SouthwardMaterials => {
                    crate::quota_recovery::reconcile::<SouthwardMaterialQuotaPatch>(
                        &self.db,
                        &self.quota_settings,
                        budget,
                        context,
                        |policy| {
                            let sample = self.southward_materials_quota();
                            Ok((sample.accepting && sample.has_policy(policy)).then_some(
                                QuotaPolicyWitness {
                                    owner_id: sample.owner_id,
                                    policy_revision: sample.policy_revision,
                                },
                            ))
                        },
                    )
                    .await
                }
                GlobalQuotaResource::EthernetCapture => {
                    crate::quota_recovery::reconcile::<EthernetCaptureQuotaPatch>(
                        &self.db,
                        &self.quota_settings,
                        budget,
                        context,
                        |policy| {
                            let sample = self.ethernet_capture_quota()?;
                            Ok((sample.accepting && sample.has_policy(policy)).then_some(
                                QuotaPolicyWitness {
                                    owner_id: sample.owner_id,
                                    policy_revision: sample.policy_revision,
                                },
                            ))
                        },
                    )
                    .await
                }
                GlobalQuotaResource::ControlAdmission => {
                    crate::quota_recovery::reconcile::<ControlAdmissionQuotaPatch>(
                        &self.db,
                        &self.quota_settings,
                        budget,
                        context,
                        |policy| {
                            let sample = self.control_admission_quota();
                            Ok((sample.accepting && sample.has_policy(policy)).then_some(
                                QuotaPolicyWitness {
                                    owner_id: sample.owner_id,
                                    policy_revision: sample.policy_revision,
                                },
                            ))
                        },
                    )
                    .await
                }
                GlobalQuotaResource::NativeLibraries => {
                    crate::quota_recovery::reconcile::<NativeLibraryQuotaPatch>(
                        &self.db,
                        &self.quota_settings,
                        budget,
                        context,
                        |policy| {
                            let sample = self.native_library_quota()?;
                            Ok((sample.accepting && sample.has_policy(policy)).then_some(
                                QuotaPolicyWitness {
                                    owner_id: sample.owner_id,
                                    policy_revision: sample.policy_revision,
                                },
                            ))
                        },
                    )
                    .await
                }
                GlobalQuotaResource::EngineeringAdmission => {
                    crate::quota_recovery::reconcile::<EngineeringAdmissionQuotaPatch>(
                        &self.db,
                        &self.quota_settings,
                        budget,
                        context,
                        |policy| {
                            let sample = self.engineering_admission_quota()?;
                            Ok((sample.accepting && sample.has_policy(policy)).then_some(
                                QuotaPolicyWitness {
                                    owner_id: sample.owner_id,
                                    policy_revision: sample.policy_revision,
                                },
                            ))
                        },
                    )
                    .await
                }
                GlobalQuotaResource::EngineeringAssets => {
                    crate::quota_recovery::reconcile::<EngineeringAssetQuotaPatch>(
                        &self.db,
                        &self.quota_settings,
                        budget,
                        context,
                        |policy| {
                            let sample = self.engineering_admission_quota()?;
                            Ok(
                                (sample.asset_store_available && sample.has_asset_policy(policy))
                                    .then_some(QuotaPolicyWitness {
                                        owner_id: sample.owner_id,
                                        policy_revision: sample.policy_revision,
                                    }),
                            )
                        },
                    )
                    .await
                }
                GlobalQuotaResource::EngineeringBrowse => {
                    crate::quota_recovery::reconcile::<EngineeringBrowseQuotaPatch>(
                        &self.db,
                        &self.quota_settings,
                        budget,
                        context,
                        |policy| {
                            let sample = self.engineering_admission_quota()?;
                            Ok(
                                (sample.accepting && sample.has_browse_policy(policy)).then_some(
                                    QuotaPolicyWitness {
                                        owner_id: sample.owner_id,
                                        policy_revision: sample.policy_revision,
                                    },
                                ),
                            )
                        },
                    )
                    .await
                }
                GlobalQuotaResource::EngineeringComparison => {
                    crate::quota_recovery::reconcile::<EngineeringComparisonQuotaPatch>(
                        &self.db,
                        &self.quota_settings,
                        budget,
                        context,
                        |policy| {
                            let sample = self.engineering_admission_quota()?;
                            Ok((sample.accepting && sample.has_comparison_policy(policy))
                                .then_some(QuotaPolicyWitness {
                                    owner_id: sample.owner_id,
                                    policy_revision: sample.policy_revision,
                                }))
                        },
                    )
                    .await
                }
                GlobalQuotaResource::EngineeringMapping => {
                    crate::quota_recovery::reconcile::<EngineeringMappingQuotaPatch>(
                        &self.db,
                        &self.quota_settings,
                        budget,
                        context,
                        |policy| {
                            let sample = self.engineering_admission_quota()?;
                            Ok(
                                (sample.accepting && sample.has_mapping_policy(policy)).then_some(
                                    QuotaPolicyWitness {
                                        owner_id: sample.owner_id,
                                        policy_revision: sample.policy_revision,
                                    },
                                ),
                            )
                        },
                    )
                    .await
                }
                GlobalQuotaResource::EngineeringPublication => {
                    crate::quota_recovery::reconcile::<EngineeringPublicationQuotaPatch>(
                        &self.db,
                        &self.quota_settings,
                        budget,
                        context,
                        |policy| {
                            let sample = self.engineering_publication_quota();
                            Ok((sample.accepting && sample.has_policy(policy)).then_some(
                                QuotaPolicyWitness {
                                    owner_id: sample.owner_id,
                                    policy_revision: sample.policy_revision,
                                },
                            ))
                        },
                    )
                    .await
                }
                GlobalQuotaResource::EngineeringSource => {
                    crate::quota_recovery::reconcile::<EngineeringSourceQuotaPatch>(
                        &self.db,
                        &self.quota_settings,
                        budget,
                        context,
                        |policy| {
                            let sample = self.engineering_admission_quota()?;
                            Ok(
                                (sample.accepting && sample.has_source_policy(policy)).then_some(
                                    QuotaPolicyWitness {
                                        owner_id: sample.owner_id,
                                        policy_revision: sample.policy_revision,
                                    },
                                ),
                            )
                        },
                    )
                    .await
                }
                GlobalQuotaResource::EngineeringValidator => {
                    crate::quota_recovery::reconcile::<EngineeringValidatorQuotaPatch>(
                        &self.db,
                        &self.quota_settings,
                        budget,
                        context,
                        |policy| {
                            let sample = self.engineering_validator_quota();
                            Ok((sample.accepting && sample.has_policy(policy)).then_some(
                                QuotaPolicyWitness {
                                    owner_id: sample.owner_id,
                                    policy_revision: sample.policy_revision,
                                },
                            ))
                        },
                    )
                    .await
                }
                GlobalQuotaResource::AuthAdmission => {
                    crate::quota_recovery::reconcile::<AuthAdmissionQuotaPatch>(
                        &self.db,
                        &self.quota_settings,
                        budget,
                        context,
                        |policy| {
                            let sample = self.auth_admission_quota();
                            Ok((sample.accepting && sample.has_policy(policy)).then_some(
                                QuotaPolicyWitness {
                                    owner_id: sample.owner_id,
                                    policy_revision: sample.policy_revision,
                                },
                            ))
                        },
                    )
                    .await
                }
                GlobalQuotaResource::LoginAdmission => {
                    crate::quota_recovery::reconcile::<LoginAdmissionQuotaPatch>(
                        &self.db,
                        &self.quota_settings,
                        budget,
                        context,
                        |policy| {
                            Ok(self
                                .login_admission_quota()
                                .filter(|sample| sample.accepting && sample.has_policy(policy))
                                .map(|sample| QuotaPolicyWitness {
                                    owner_id: sample.owner_id,
                                    policy_revision: sample.policy_revision,
                                }))
                        },
                    )
                    .await
                }
                GlobalQuotaResource::SessionAdmission => {
                    crate::quota_recovery::reconcile::<SessionAdmissionQuotaPatch>(
                        &self.db,
                        &self.quota_settings,
                        budget,
                        context,
                        |policy| {
                            let sample = self.session_admission_quota();
                            Ok((sample.accepting && sample.has_policy(policy)).then_some(
                                QuotaPolicyWitness {
                                    owner_id: sample.owner_id,
                                    policy_revision: sample.policy_revision,
                                },
                            ))
                        },
                    )
                    .await
                }
                GlobalQuotaResource::AuthorizationPolicy => {
                    crate::quota_recovery::reconcile::<AuthorizationPolicyQuotaPatch>(
                        &self.db,
                        &self.quota_settings,
                        budget,
                        context,
                        |policy| {
                            Ok(self
                                .authorization_policy_quota()
                                .filter(|sample| sample.accepting && sample.has_policy(policy))
                                .map(|sample| QuotaPolicyWitness {
                                    owner_id: sample.owner_id,
                                    policy_revision: sample.policy_revision,
                                }))
                        },
                    )
                    .await
                }
                GlobalQuotaResource::HttpIngress => {
                    crate::quota_recovery::reconcile::<HttpIngressQuotaPatch>(
                        &self.db,
                        &self.quota_settings,
                        budget,
                        context,
                        |policy| {
                            Ok(self
                                .http_ingress_quota()
                                .filter(|sample| sample.accepting && sample.has_policy(policy))
                                .map(|sample| QuotaPolicyWitness {
                                    owner_id: sample.owner_id,
                                    policy_revision: sample.policy_revision,
                                }))
                        },
                    )
                    .await
                }
                GlobalQuotaResource::WebSocketAdmission => {
                    crate::quota_recovery::reconcile::<WebSocketAdmissionQuotaPatch>(
                        &self.db,
                        &self.quota_settings,
                        budget,
                        context,
                        |policy| {
                            Ok(self
                                .websocket_admission_quota()
                                .filter(|sample| sample.accepting && sample.has_policy(policy))
                                .map(|sample| QuotaPolicyWitness {
                                    owner_id: sample.owner_id,
                                    policy_revision: sample.policy_revision,
                                }))
                        },
                    )
                    .await
                }
                GlobalQuotaResource::WebSocketTraffic => {
                    crate::quota_recovery::reconcile::<WebSocketTrafficQuotaPatch>(
                        &self.db,
                        &self.quota_settings,
                        budget,
                        context,
                        |policy| {
                            Ok(self
                                .websocket_traffic_quota()
                                .filter(|sample| sample.accepting && sample.has_policy(policy))
                                .map(|sample| QuotaPolicyWitness {
                                    owner_id: sample.owner_id,
                                    policy_revision: sample.policy_revision,
                                }))
                        },
                    )
                    .await
                }
                GlobalQuotaResource::WebUiPreparation => {
                    crate::quota_recovery::reconcile::<WebUiPreparationQuotaPatch>(
                        &self.db,
                        &self.quota_settings,
                        budget,
                        context,
                        |policy| {
                            Ok(self
                                .web_ui_preparation_quota()
                                .filter(|sample| sample.accepting && sample.has_policy(policy))
                                .map(|sample| QuotaPolicyWitness {
                                    owner_id: sample.owner_id,
                                    policy_revision: sample.policy_revision,
                                }))
                        },
                    )
                    .await
                }
                GlobalQuotaResource::WebUiResponse => {
                    crate::quota_recovery::reconcile::<WebUiResponseQuotaPatch>(
                        &self.db,
                        &self.quota_settings,
                        budget,
                        context,
                        |policy| {
                            Ok(self
                                .web_ui_response_quota()
                                .filter(|sample| sample.accepting && sample.has_policy(policy))
                                .map(|sample| QuotaPolicyWitness {
                                    owner_id: sample.owner_id,
                                    policy_revision: sample.policy_revision,
                                }))
                        },
                    )
                    .await
                }
                GlobalQuotaResource::WebTlsPem => {
                    crate::quota_recovery::reconcile::<WebTlsPemQuotaPatch>(
                        &self.db,
                        &self.quota_settings,
                        budget,
                        context,
                        |policy| {
                            Ok(self
                                .web_tls_quota()
                                .filter(|sample| sample.pem.accepting && sample.has_policy(policy))
                                .map(|sample| QuotaPolicyWitness {
                                    owner_id: sample.pem.owner_id,
                                    policy_revision: sample.pem.policy_revision,
                                }))
                        },
                    )
                    .await
                }
                GlobalQuotaResource::WebTlsWork => {
                    crate::quota_recovery::reconcile::<WebTlsWorkQuotaPatch>(
                        &self.db,
                        &self.quota_settings,
                        budget,
                        context,
                        |policy| {
                            Ok(self
                                .web_tls_quota()
                                .filter(|sample| sample.work.accepting && sample.has_policy(policy))
                                .map(|sample| QuotaPolicyWitness {
                                    owner_id: sample.work.owner_id,
                                    policy_revision: sample.work.policy_revision,
                                }))
                        },
                    )
                    .await
                }
                GlobalQuotaResource::WebTemplateTransport => {
                    crate::quota_recovery::reconcile::<WebTemplateTransportQuotaPatch>(
                        &self.db,
                        &self.quota_settings,
                        budget,
                        context,
                        |policy| {
                            Ok(self
                                .web_template_transport_quota()
                                .filter(|sample| sample.accepting && sample.has_policy(policy))
                                .map(|sample| QuotaPolicyWitness {
                                    owner_id: sample.owner_id,
                                    policy_revision: sample.policy_revision,
                                }))
                        },
                    )
                    .await
                }
                GlobalQuotaResource::CapabilityAdmission => {
                    crate::quota_recovery::reconcile::<CapabilityAdmissionQuotaPatch>(
                        &self.db,
                        &self.quota_settings,
                        budget,
                        context,
                        |policy| {
                            let sample = self.capability_admission_quota();
                            Ok((sample.accepting && sample.has_policy(policy)).then_some(
                                QuotaPolicyWitness {
                                    owner_id: sample.owner_id,
                                    policy_revision: sample.policy_revision,
                                },
                            ))
                        },
                    )
                    .await
                }
                GlobalQuotaResource::WebTemplateWorkbook => {
                    crate::quota_recovery::reconcile::<WebTemplateWorkbookQuotaPatch>(
                        &self.db,
                        &self.quota_settings,
                        budget,
                        context,
                        |policy| {
                            Ok(self
                                .web_template_workbook_quota()
                                .filter(|sample| sample.accepting && sample.has_policy(policy))
                                .map(|sample| QuotaPolicyWitness {
                                    owner_id: sample.owner_id,
                                    policy_revision: sample.policy_revision,
                                }))
                        },
                    )
                    .await
                }
            };
        if let Err(error) = result {
            warn!(resource=scope.as_str(), %error, "Quota boot receipt needs recovery");
        }
    }

    fn control_status(
        &self,
        input: RequestInput<()>,
    ) -> RequestInput<NGResult<ng_gateway_models::domain::control_request::ControlServiceStatus>>
    {
        let result = self
            .control
            .coordinator
            .status(input.storage_credit())
            .and_then(|mut status| {
                status.apply_credential_readiness(
                    self.authentication.control_ready(),
                    input.storage_credit(),
                )?;
                Ok(status)
            });
        input.map(|()| result)
    }

    async fn submit_control(
        &self,
        input: RequestInput<(ControlRequest, ControlCaller)>,
    ) -> RequestInput<NGResult<ControlOperation>> {
        self.control.submit(input).await
    }

    async fn control_operation(
        &self,
        input: RequestInput<uuid::Uuid>,
    ) -> RequestInput<NGResult<Option<ControlOperationDetails>>> {
        let context = input.context();
        input
            .then(|id| async move { self.control.details(id, context.storage_credit()).await })
            .await
    }

    async fn cancel_control_operation(
        &self,
        id: uuid::Uuid,
        request: RequestInput<ng_gateway_models::domain::control_request::CancelControlRequest>,
        principal: ng_gateway_models::authentication::AuthenticatedPrincipal,
    ) -> RequestInput<NGResult<ControlOperation>> {
        self.control.cancel_operation(id, request, principal).await
    }

    async fn find_control_operation(
        &self,
        input: RequestInput<(String, String)>,
    ) -> RequestInput<NGResult<Option<ControlOperationDetails>>> {
        let context = input.context();
        input
            .then(|(principal, key)| async move {
                let Some(id) = self
                    .control
                    .coordinator
                    .find(&principal, &key, context.storage_credit())
                    .await?
                else {
                    return Ok(None);
                };
                self.control.details(id, context.storage_credit()).await
            })
            .await
    }

    async fn reconcile_control(
        &self,
        id: uuid::Uuid,
        request: RequestInput<ng_gateway_models::domain::control_request::ReconcileControlRequest>,
        principal: ng_gateway_models::authentication::AuthenticatedPrincipal,
    ) -> RequestInput<NGResult<ControlOperation>> {
        self.control.reconcile(id, request, principal).await
    }

    async fn create_control_authority(
        &self,
        request: RequestInput<ng_gateway_models::domain::control_request::CreateControlAuthority>,
        principal: ng_gateway_models::authentication::AuthenticatedPrincipal,
    ) -> RequestInput<NGResult<ng_gateway_models::domain::control::ControlAuthority>> {
        self.control.create_authority(request, principal).await
    }

    async fn verify_control_authority(
        &self,
        id: ng_gateway_sdk::control_binding::PhysicalAuthorityId,
        request: RequestInput<ng_gateway_models::domain::control_request::VerifyControlAuthority>,
        principal: ng_gateway_models::authentication::AuthenticatedPrincipal,
    ) -> RequestInput<NGResult<ng_gateway_models::domain::control::ControlAuthority>> {
        self.control
            .verify_authority(id, request, principal, false)
            .await
    }

    async fn invalidate_control_authority(
        &self,
        id: ng_gateway_sdk::control_binding::PhysicalAuthorityId,
        request: RequestInput<ng_gateway_models::domain::control_request::VerifyControlAuthority>,
        principal: ng_gateway_models::authentication::AuthenticatedPrincipal,
    ) -> RequestInput<NGResult<ng_gateway_models::domain::control::ControlAuthority>> {
        self.control
            .verify_authority(id, request, principal, true)
            .await
    }

    async fn propose_control_route(
        &self,
        id: i32,
        request: RequestInput<ng_gateway_models::domain::control_request::ProposeControlRoute>,
        principal: ng_gateway_models::authentication::AuthenticatedPrincipal,
    ) -> RequestInput<NGResult<ng_gateway_models::domain::control::ControlRouteBinding>> {
        self.control.propose_route(id, request, principal).await
    }

    async fn verify_control_route(
        &self,
        id: i32,
        request: RequestInput<ng_gateway_models::domain::control_request::VerifyControlAuthority>,
        principal: ng_gateway_models::authentication::AuthenticatedPrincipal,
    ) -> RequestInput<NGResult<ng_gateway_models::domain::control::ControlRouteBinding>> {
        self.control.verify_route(id, request, principal).await
    }

    #[inline]
    #[instrument(name = "gateway-stop", skip_all)]
    async fn stop(&self, requested: tokio::time::Instant) -> NGResult<()> {
        let mut retirement = self.retirement.lock().await;
        if *self.state.read().await == GatewayState::Stopped {
            return Ok(());
        }
        let deadline = *retirement.deadline.get_or_insert(requested);
        *self.state.write().await = GatewayState::Stopping;
        self.shutdown_token.cancel();
        // Continue observing actual owners on repeated waits, while old failure
        // evidence and the original deadline remain unchanged.
        retire_gateway_stage(
            &mut retirement.failures[0],
            ng_gateway_error::lifecycle::ShutdownComponent::GatewayCapabilities,
            deadline,
            self.capabilities.shutdown(),
        )
        .await;
        retire_gateway_stage(
            &mut retirement.failures[1],
            ng_gateway_error::lifecycle::ShutdownComponent::GatewayEngineering,
            deadline,
            self.engineering.shutdown(),
        )
        .await;
        retire_gateway_stage(
            &mut retirement.failures[2],
            ng_gateway_error::lifecycle::ShutdownComponent::GatewayAuthentication,
            deadline,
            async { self.authentication.stop().await.map_err(NGError::from) },
        )
        .await;
        retire_gateway_stage(
            &mut retirement.failures[3],
            ng_gateway_error::lifecycle::ShutdownComponent::GatewayControl,
            deadline,
            self.control.coordinator.shutdown(),
        )
        .await;
        retire_gateway_stage(
            &mut retirement.failures[4],
            ng_gateway_error::lifecycle::ShutdownComponent::GatewayConfiguration,
            deadline,
            self.configuration.shutdown(),
        )
        .await;
        retire_gateway_stage(
            &mut retirement.failures[5],
            ng_gateway_error::lifecycle::ShutdownComponent::GatewayApps,
            deadline,
            self.app_configuration.shutdown(),
        )
        .await;
        retire_gateway_stage(
            &mut retirement.failures[6],
            ng_gateway_error::lifecycle::ShutdownComponent::GatewayForwarding,
            deadline,
            join_shutdown_tasks(&self.forwarding_tasks, deadline),
        )
        .await;
        retire_gateway_stage(
            &mut retirement.failures[7],
            ng_gateway_error::lifecycle::ShutdownComponent::GatewayNorthwardEvents,
            deadline,
            join_shutdown_tasks(&self.northward_events_tasks, deadline),
        )
        .await;
        retire_gateway_stage(
            &mut retirement.failures[8],
            ng_gateway_error::lifecycle::ShutdownComponent::GatewayCollector,
            deadline,
            self.collector.stop(),
        )
        .await;
        retire_gateway_stage(
            &mut retirement.failures[9],
            ng_gateway_error::lifecycle::ShutdownComponent::GatewaySouthward,
            deadline,
            self.southward_manager.shutdown(deadline),
        )
        .await;
        retire_gateway_stage(
            &mut retirement.failures[10],
            ng_gateway_error::lifecycle::ShutdownComponent::GatewayRevocations,
            deadline,
            async {
                self.revocations
                    .shutdown()
                    .await
                    .map_err(|cause| NGError::StdError(Box::new(cause)))
            },
        )
        .await;
        retire_gateway_stage(
            &mut retirement.failures[11],
            ng_gateway_error::lifecycle::ShutdownComponent::GatewayNorthward,
            deadline,
            self.northward_manager.shutdown(),
        )
        .await;
        if retirement.failures.iter().any(Option::is_some) {
            let failure = Arc::new(ng_gateway_error::lifecycle::GatewayShutdownFailure {
                failures: retirement.failures.clone(),
            });
            *self.state.write().await = GatewayState::Error {
                message: failure.to_string(),
                recoverable: false,
            };
            return Err(NGError::GatewayShutdown(failure));
        }
        *self.state.write().await = GatewayState::Stopped;
        info!("Gateway shutdown confirmed");
        Ok(())
    }

    fn bind_http_ingress_quota(
        &self,
        source: allocation::Shared<dyn HttpIngressQuotaSource>,
    ) -> NGResult<()> {
        self.http_ingress.set(source).map_err(|_| {
            NGError::InvalidStateError(
                "The original HTTP ingress quota owner is already bound".into(),
            )
        })
    }

    fn http_ingress_quota(&self) -> Option<HttpIngressQuotaSnapshot> {
        self.http_ingress.get()?.sample_http_ingress()
    }

    fn bind_quota_management(
        &self,
        source: allocation::Shared<dyn QuotaManagementSource>,
    ) -> NGResult<()> {
        self.northward_manager.bind_quota_management(source)
    }

    fn quota_management_usage(&self) -> Option<QuotaManagementSnapshot> {
        self.northward_manager.quota_management_usage()
    }

    fn bind_websocket_quota(&self, source: Arc<dyn WebSocketQuotaSource>) -> NGResult<()> {
        self.websocket_admission.set(source).map_err(|_| {
            NGError::InvalidStateError("WebSocket quota owner is already installed".into())
        })
    }

    fn websocket_admission_quota(&self) -> Option<WebSocketAdmissionQuotaSnapshot> {
        Some(self.websocket_admission.get()?.sample_websocket())
    }

    fn websocket_traffic_quota(&self) -> Option<WebSocketTrafficQuotaSnapshot> {
        Some(self.websocket_admission.get()?.sample_websocket_traffic())
    }

    fn bind_web_ui_quota(&self, source: Arc<dyn WebUiQuotaSource>) -> NGResult<()> {
        self.web_ui_preparation.set(source).map_err(|_| {
            NGError::InvalidStateError("Web UI quota owner is already installed".into())
        })
    }

    fn web_ui_preparation_quota(&self) -> Option<WebUiPreparationQuotaSnapshot> {
        self.web_ui_preparation.get()?.sample_ui_preparation()
    }

    fn web_ui_response_quota(&self) -> Option<WebUiResponseQuotaSnapshot> {
        self.web_ui_preparation.get()?.sample_ui_response()
    }

    fn bind_web_tls_quota(&self, source: Arc<dyn WebTlsQuotaSource>) -> NGResult<()> {
        self.web_tls.set(source).map_err(|_| {
            NGError::InvalidStateError("Web TLS quota owner is already installed".into())
        })
    }

    fn web_tls_quota(&self) -> Option<WebTlsQuotaSnapshot> {
        self.web_tls.get()?.sample_tls()
    }

    fn bind_web_template_quota(&self, source: Arc<dyn WebTemplateQuotaSource>) -> NGResult<()> {
        self.web_template.set(source).map_err(|_| {
            NGError::InvalidStateError(
                "The original template quota owner is already installed".into(),
            )
        })
    }

    fn web_template_transport_quota(&self) -> Option<WebTemplateTransportQuotaSnapshot> {
        Some(self.web_template.get()?.sample_template_transport())
    }

    fn web_template_workbook_quota(&self) -> Option<WebTemplateWorkbookQuotaSnapshot> {
        Some(self.web_template.get()?.sample_template_workbook())
    }

    fn capability_admission_quota(&self) -> CapabilityAdmissionQuotaSnapshot {
        self.capabilities.quota_snapshot()
    }

    fn process_rss_observation(&self) -> Option<ProcessRssObservation> {
        self.metrics_hub.process_rss_observation()
    }

    async fn export_prometheus_metrics(&self) -> NGResult<PrometheusTextPayload> {
        self.metrics_hub
            .gather_prometheus_text_with_quotas(&self.resource_quota_snapshot().await)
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

    fn northward_events_quota(&self) -> NorthwardEventsQuotaSnapshot {
        let mut sample = self.northward_events_bus.quota_snapshot();
        sample.accepting &= !self.shutdown_token.is_cancelled();
        sample
    }

    fn northward_event_queue_quota(&self) -> NorthwardEventQueueQuotaSnapshot {
        let mut sample = self.northward_events_bus.queue_quota_snapshot();
        sample.accepting &= !self.shutdown_token.is_cancelled();
        sample
    }

    fn northward_app_configuration_quota(&self) -> AppConfigurationQuotaSnapshot {
        let mut sample = self.app_configuration.quota_snapshot();
        sample.accepting &= !self.shutdown_token.is_cancelled();
        sample
    }

    fn northward_app_queue_quota(&self, app_id: i32) -> Option<NorthwardAppQueueSnapshot> {
        self.northward_manager
            .get_app(app_id)?
            .queue_quota_snapshot()
    }

    fn northward_app_queue_policy_witness(
        &self,
        app_id: i32,
        revision: QuotaAmount,
        desired: QueuePolicy,
    ) -> Option<QuotaPolicyWitness> {
        self.northward_manager
            .get_app(app_id)?
            .queue_policy_witness(revision, desired)
    }

    fn southward_retained_state_quota(&self) -> SouthwardRetainedStateQuotaSnapshot {
        let runtime = &self.southward_manager.runtime;
        runtime.retained_state_quota.snapshot(
            &runtime.ingress_bytes,
            &runtime.pending_ingress_budget,
            !self.shutdown_token.is_cancelled(),
        )
    }

    fn channel_retained_state_quota(
        &self,
        channel_id: i32,
    ) -> Option<ChannelRetainedStateQuotaSnapshot> {
        let (ingress, configuration_revision) = {
            let channel = self.southward_manager.get_channel(channel_id)?;
            if channel.status != Status::Enabled {
                return None;
            }
            (Arc::clone(&channel.ingress), channel.configuration_revision)
        };
        ingress.retained_quota_snapshot(
            &self.southward_manager.runtime,
            configuration_revision,
            !self.shutdown_token.is_cancelled(),
        )
    }

    fn southward_configuration_quota(&self) -> NGResult<SouthwardConfigurationQuotaSnapshot> {
        let mut sample = self.configuration.quota_snapshot()?;
        sample.accepting &= !self.shutdown_token.is_cancelled();
        Ok(sample)
    }

    fn auth_admission_quota(&self) -> AuthAdmissionQuotaSnapshot {
        let mut sample = self.authentication.quota_snapshot();
        sample.accepting &= !self.shutdown_token.is_cancelled();
        sample
    }

    fn login_admission_quota(&self) -> Option<LoginAdmissionQuotaSnapshot> {
        let mut sample = self.authentication.login_quota_snapshot()?;
        sample.accepting &= !self.shutdown_token.is_cancelled();
        Some(sample)
    }

    fn session_admission_quota(&self) -> SessionAdmissionQuotaSnapshot {
        let mut sample = self.authentication.session_quota_snapshot();
        sample.accepting &= !self.shutdown_token.is_cancelled();
        sample
    }

    async fn active_session_usage(&self) -> Option<ActiveSessionQuotaSample> {
        self.authentication.active_session_usage().await
    }

    fn authorization_policy_quota(&self) -> Option<AuthorizationPolicyQuotaSnapshot> {
        let mut sample = self.authentication.authorization_policy_snapshot()?;
        sample.accepting &= !self.shutdown_token.is_cancelled();
        Some(sample)
    }

    fn validate_auth_admission_capacity(&self, max_pending: usize) -> NGResult<()> {
        self.authentication.validate_registry_capacity(max_pending)
    }

    fn engineering_admission_quota(&self) -> NGResult<EngineeringAdmissionQuotaSnapshot> {
        let mut sample = self.engineering.quota_snapshot()?;
        sample.accepting &= !self.shutdown_token.is_cancelled();
        Ok(sample)
    }

    fn engineering_publication_quota(&self) -> EngineeringPublicationQuotaSnapshot {
        let mut sample = self.configuration.publication_quota();
        sample.accepting &= !self.shutdown_token.is_cancelled();
        sample
    }

    async fn engineering_publication_usage(&self) -> Option<EngineeringPublicationUsage> {
        if self.shutdown_token.is_cancelled() {
            return None;
        }
        self.configuration.publication_usage().await
    }

    fn engineering_validator_quota(&self) -> EngineeringValidatorQuotaSnapshot {
        let mut sample = self.engineering.validator_quota_snapshot();
        sample.accepting &= !self.shutdown_token.is_cancelled();
        sample.validator_ready &= sample.accepting;
        sample
    }

    fn native_library_quota(&self) -> NGResult<NativeLibraryQuotaSnapshot> {
        let sample = self
            .native_images
            .observation()
            .map_err(|_| NGError::ServiceUnavailable)?;
        let limits = sample.limits;
        Ok(NativeLibraryQuotaSnapshot {
            owner_id: sample.owner_id,
            policy_revision: QuotaAmount(1),
            sampled_at: Utc::now(),
            accepting: !self.shutdown_token.is_cancelled(),
            images: QuotaUsage {
                limit: limits.max_images.into(),
                used: sample.active.images.into(),
                peak: sample.peak_images.into(),
                available: (limits.max_images - sample.active.images).into(),
            },
            bytes: QuotaUsage {
                limit: QuotaAmount(limits.max_total_bytes),
                used: QuotaAmount(sample.active.artifact_bytes),
                peak: QuotaAmount(sample.peak_bytes),
                available: QuotaAmount(limits.max_total_bytes - sample.active.artifact_bytes),
            },
            loads: QuotaUsage {
                limit: limits.max_concurrent_loads.into(),
                used: sample.active.active_loads.into(),
                peak: sample.peak_loads.into(),
                available: (limits.max_concurrent_loads - sample.active.active_loads).into(),
            },
            max_image_bytes: QuotaAmount(limits.max_image_bytes),
            refused_count: QuotaAmount(sample.refused_count),
            refused_total_bytes: QuotaAmount(sample.refused_total_bytes),
            refused_image_bytes: QuotaAmount(sample.refused_image_bytes),
            refused_loads: QuotaAmount(sample.refused_loads),
        })
    }

    fn control_admission_quota(&self) -> ControlAdmissionQuotaSnapshot {
        let mut sample = self.control.coordinator.quota_snapshot();
        sample.accepting &= !self.shutdown_token.is_cancelled();
        sample
    }

    fn validate_control_admission_capacity(
        &self,
        limits: ControlAdmissionQuotaLimits,
    ) -> NGResult<()> {
        self.control.coordinator.validate_quota_growth(limits)
    }

    async fn publish_control_admission_quota(
        &self,
        expected: QuotaPolicyWitness,
        limits: ControlAdmissionQuotaLimits,
        context: QuotaApplyContext,
    ) -> NGResult<u64> {
        if self.shutdown_token.is_cancelled() {
            return Err(NGError::ServiceUnavailable);
        }
        self.control
            .coordinator
            .publish_quota(expected, limits, context, &self.quota_settings)
            .await
    }

    fn ethernet_capture_quota(&self) -> NGResult<EthernetCaptureQuotaSnapshot> {
        let sample = self
            .southward_manager
            .runtime
            .ethernet_captures
            .observation()
            .map_err(|_| NGError::ServiceUnavailable)?;
        Ok(EthernetCaptureQuotaSnapshot {
            owner_id: sample.owner_id,
            policy_revision: QuotaAmount(1),
            sampled_at: Utc::now(),
            accepting: !self.shutdown_token.is_cancelled(),
            interfaces: QuotaUsage {
                limit: sample.max_interfaces.into(),
                used: sample.used_interfaces.into(),
                peak: sample.peak_interfaces.into(),
                available: (sample.max_interfaces - sample.used_interfaces).into(),
            },
            bytes: QuotaUsage {
                limit: sample.max_bytes.into(),
                used: sample.total_bytes.into(),
                peak: sample.peak_bytes.into(),
                available: (sample.max_bytes - sample.total_bytes).into(),
            },
            capture_bytes: sample.capture_bytes.into(),
            runtime_bytes: sample.runtime_bytes.into(),
            refused_occupied_interface: QuotaAmount(sample.refused_occupied_interface),
            refused_interface_count: QuotaAmount(sample.refused_interface_count),
            refused_capture_bytes: QuotaAmount(sample.refused_capture_bytes),
            refused_runtime_bytes: QuotaAmount(sample.refused_runtime_bytes),
        })
    }

    fn southward_materials_quota(&self) -> SouthwardMaterialQuotaSnapshot {
        self.southward_manager
            .runtime
            .material_quota
            .snapshot(!self.shutdown_token.is_cancelled())
    }

    fn publish_southward_retained_state_quota(
        &self,
        expected: QuotaPolicyWitness,
        limits: SouthwardRetainedStateLimits,
    ) -> NGResult<u64> {
        if self.shutdown_token.is_cancelled() {
            return Err(NGError::ServiceUnavailable);
        }
        self.southward_manager
            .runtime
            .retained_state_quota
            .publish(expected, limits)
    }

    async fn publish_northward_event_queue_quota(
        &self,
        expected: QuotaPolicyWitness,
        limit: NorthwardEventQueueLimit,
        context: QuotaApplyContext,
    ) -> NGResult<u64> {
        if !self.is_running().await {
            return Err(NGError::ServiceUnavailable);
        }
        // The command policy supplies a bounded drain window measured from the
        // same original request. Expiry never cancels accepted event handlers.
        let origin = context.request.origin();
        let drain_limit = origin.received_at()
            + Duration::from_millis(self.quota_settings.general.control.max_timeout_ms);
        let deadline = origin
            .deadline()
            .map_or(drain_limit, |deadline| deadline.min(drain_limit));
        self.northward_events_bus
            .replace_queue(
                Arc::clone(&self.metrics_hub),
                limit,
                expected,
                QueueCutover::Operator {
                    context,
                    settings: self.quota_settings.clone(),
                },
                deadline.into(),
            )
            .await
    }

    fn publish_northward_events_quota(
        &self,
        expected_owner: Uuid,
        expected_revision: u64,
        limits: NorthwardEventQuotaLimits,
    ) -> NGResult<u64> {
        if self.shutdown_token.is_cancelled() {
            return Err(NGError::InvalidStateError(
                "Northward event owner is stopping".into(),
            ));
        }
        self.northward_events_bus
            .publish_quota(expected_owner, expected_revision, limits)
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
}

#[async_trait]
impl ChannelRuntimeCmd for NGGateway {
    async fn create_channel(
        &self,
        channel: RequestInput<NewChannel>,
    ) -> RequestInput<NGResult<()>> {
        self.configuration.create_channel(channel).await
    }
    async fn update_channel(
        &self,
        channel: RequestInput<UpdateChannel>,
    ) -> RequestInput<NGResult<()>> {
        match channel
            .boxed()
            .map(|result| {
                result
                    .map(ConfigurationChange::UpdateChannel)
                    .map_err(|_| NGError::ServiceUnavailable)
            })
            .transpose()
        {
            Ok(change) => self.configuration.apply(change).await,
            Err(error) => error.map(Err),
        }
    }
    async fn delete_channel(&self, channel_id: RequestInput<i32>) -> RequestInput<NGResult<()>> {
        self.configuration.delete_channel(channel_id).await
    }
    async fn change_channel_status(
        &self,
        channel: RequestInput<ChangeChannelStatus>,
    ) -> RequestInput<NGResult<()>> {
        self.configuration
            .apply(channel.map(ConfigurationChange::SetChannelStatus))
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
    async fn create_devices(
        &self,
        devices: RequestInput<Vec<NewDevice>>,
    ) -> RequestInput<NGResult<()>> {
        if devices.is_empty() {
            return devices.map(|_| Ok(()));
        }
        self.configuration
            .apply(devices.map(ConfigurationChange::CreateDevices))
            .await
    }
    async fn update_devices(
        &self,
        devices: RequestInput<Vec<UpdateDevice>>,
    ) -> RequestInput<NGResult<()>> {
        if devices.is_empty() {
            return devices.map(|_| Ok(()));
        }
        self.configuration
            .apply(devices.map(ConfigurationChange::UpdateDevices))
            .await
    }
    async fn delete_devices(&self, ids: RequestInput<Vec<i32>>) -> RequestInput<NGResult<()>> {
        if ids.is_empty() {
            return ids.map(|_| Ok(()));
        }
        self.configuration
            .apply(ids.map(ConfigurationChange::DeleteDevices))
            .await
    }
    async fn change_device_status(
        &self,
        device: RequestInput<ChangeDeviceStatus>,
    ) -> RequestInput<NGResult<()>> {
        self.configuration
            .apply(device.map(ConfigurationChange::SetDeviceStatus))
            .await
    }
}

#[async_trait]
impl PointRuntimeCmd for NGGateway {
    async fn create_points(
        &self,
        points: RequestInput<Vec<NewPoint>>,
    ) -> RequestInput<NGResult<()>> {
        if points.is_empty() {
            return points.map(|_| Ok(()));
        }
        self.configuration
            .apply(points.map(ConfigurationChange::CreatePoints))
            .await
    }
    async fn update_points(
        &self,
        points: RequestInput<Vec<UpdatePoint>>,
    ) -> RequestInput<NGResult<()>> {
        if points.is_empty() {
            return points.map(|_| Ok(()));
        }
        self.configuration
            .apply(points.map(ConfigurationChange::UpdatePoints))
            .await
    }
    async fn delete_points(&self, ids: RequestInput<Vec<i32>>) -> RequestInput<NGResult<()>> {
        if ids.is_empty() {
            return ids.map(|_| Ok(()));
        }
        self.configuration
            .apply(ids.map(ConfigurationChange::DeletePoints))
            .await
    }
}

#[async_trait]
impl ActionRuntimeCmd for NGGateway {
    async fn create_actions(
        &self,
        actions: RequestInput<Vec<NewAction>>,
    ) -> RequestInput<NGResult<()>> {
        if actions.is_empty() {
            return actions.map(|_| Ok(()));
        }
        self.configuration
            .apply(actions.map(ConfigurationChange::CreateActions))
            .await
    }
    async fn update_actions(
        &self,
        actions: RequestInput<Vec<UpdateAction>>,
    ) -> RequestInput<NGResult<()>> {
        if actions.is_empty() {
            return actions.map(|_| Ok(()));
        }
        self.configuration
            .apply(actions.map(ConfigurationChange::UpdateActions))
            .await
    }
    async fn delete_actions(&self, ids: RequestInput<Vec<i32>>) -> RequestInput<NGResult<()>> {
        if ids.is_empty() {
            return ids.map(|_| Ok(()));
        }
        self.configuration
            .apply(ids.map(ConfigurationChange::DeleteActions))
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
        .map_err(|error| match error {
            DriverError::ConfigurationError(message) => NGError::ConfigurationError(message),
            error => NGError::DriverError(error.to_string()),
        })
    }

    async fn install_driver(&self, driver_id: RequestInput<i32>) -> RequestInput<NGResult<()>> {
        let context = driver_id.context();
        driver_id
            .then(|driver_id| async move {
                context.check().map_err(|_| NGError::ServiceUnavailable)?;
                let receiving = context.storage_credit();
                let driver = DriverRepository::read_by_id(&self.db, driver_id, receiving)
                    .await
                    .map_err(|error| match error {
                        ng_gateway_repository::driver::read::ReadError::Storage(error) => {
                            NGError::from(error)
                        }
                        ng_gateway_repository::driver::read::ReadError::Capacity => {
                            NGError::DataAdmission
                        }
                        ng_gateway_repository::driver::read::ReadError::InvalidPage => {
                            NGError::InvalidStateError(error.to_string())
                        }
                    })?
                    .ok_or_else(|| {
                        NGError::ConfigurationError("Driver registration does not exist".into())
                    })?;
                let bytes = [
                    &driver.checksum,
                    &driver.driver_type,
                    &driver.version,
                    &driver.boot_contract,
                    &driver.sdk_version,
                ]
                .into_iter()
                .try_fold(0usize, |n, s| n.checked_add(s.len()))
                .ok_or(NGError::DataAdmission)?;
                let credit = receiving
                    .budget()
                    .reserve(bytes)
                    .ok_or(NGError::DataAdmission)?;
                let identity =
                    ng_gateway_models::domain::driver::DriverArtifactIdentity::try_from(&*driver)
                        .map_err(|error| {
                        receiving
                            .format(format_args!("{error}"))
                            .map(NGError::ConfigurationError)
                            .unwrap_or(NGError::DataAdmission)
                    })?;
                let expected = BackingOwner::new(identity, credit);
                self.southward_loader
                    .load_driver_library(Path::new(&driver.path), driver_id, &expected)
                    .await
                    .map_err(|error| {
                        receiving
                            .format(format_args!("{error}"))
                            .map(NGError::DriverError)
                            .unwrap_or(NGError::DataAdmission)
                    })?;
                Ok(())
            })
            .await
    }

    async fn uninstall_driver(&self, driver_id: RequestInput<i32>) -> RequestInput<NGResult<()>> {
        let context = driver_id.context();
        driver_id.then(|driver_id| async move {
            context.check().map_err(|_| NGError::ServiceUnavailable)?;
            let receiving = context.storage_credit();
            let driver = DriverRepository::read_by_id(&self.db, driver_id, receiving)
                .await.map_err(|error| match error {
                    ng_gateway_repository::driver::read::ReadError::Storage(error) => NGError::from(error),
                    ng_gateway_repository::driver::read::ReadError::Capacity => NGError::DataAdmission,
                    ng_gateway_repository::driver::read::ReadError::InvalidPage => NGError::InvalidStateError(error.to_string()),
                })?.ok_or_else(|| NGError::ConfigurationError("Driver registration does not exist".into()))?;
            let transaction = self.db.begin().await?;
            DriverRepository::delete(driver_id, &transaction, receiving)
                .await.map_err(|error| error.into_received_error(receiving))?;
            transaction.commit().await?;
            // The process image/sink owner outlives every external native trait object.
            self.southward_loader.unregister(driver_id).await;
            fs::remove_file(&driver.path).await.map_err(|error| {
                match receiving.format(format_args!("Driver registration {driver_id} was removed, but its original artifact could not be removed: {error}")) {
                    Ok(message) => NGError::IoError(std::io::Error::new(error.kind(), message)),
                    Err(_) => NGError::DataAdmission,
                }
            })?;
            Ok(())
        }).await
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
        .map_err(|error| match error {
            NorthwardError::ConfigurationError { message } => NGError::ConfigurationError(message),
            error => NGError::DriverError(error.to_string()),
        })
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
    async fn create_app(
        &self,
        app: RequestInput<NewApp>,
        initial_policy_authority: Option<QuotaPublicationGrant>,
    ) -> RequestInput<NGResult<()>> {
        self.app_configuration
            .create(app, initial_policy_authority)
            .await
    }
    async fn update_app(&self, app: RequestInput<UpdateApp>) -> RequestInput<NGResult<()>> {
        self.app_configuration.update(app).await
    }
    async fn change_app_queue_quota(
        &self,
        app_id: i32,
        actor_id: i32,
        request: RequestInput<AppQueueQuotaChangeRequest>,
        grant: QuotaPublicationGrant,
    ) -> RequestInput<NGResult<()>> {
        self.app_configuration
            .change_queue_quota(app_id, actor_id, request, grant)
            .await
    }

    async fn delete_app(&self, request: RequestInput<(i32, String)>) -> RequestInput<NGResult<()>> {
        self.app_configuration.delete(request).await
    }
    async fn change_app_status(
        &self,
        change: RequestInput<ChangeAppStatus>,
    ) -> RequestInput<NGResult<()>> {
        self.app_configuration.change_status(change).await
    }
}

#[async_trait]
impl AppSubRuntimeCmd for NGGateway {
    async fn create_sub(&self, sub: RequestInput<NewAppSub>) -> RequestInput<NGResult<()>> {
        self.app_configuration.create_subscription(sub).await
    }
    async fn update_sub(&self, sub: RequestInput<UpdateAppSub>) -> RequestInput<NGResult<()>> {
        self.app_configuration.update_subscription(sub).await
    }

    async fn delete_sub(&self, id: RequestInput<i32>) -> RequestInput<NGResult<()>> {
        self.app_configuration.delete_subscription(id).await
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
        events_rx: EventsReceiver,
    ) -> tokio::task::JoinHandle<()> {
        host_runtime.spawn(
            async move {
                info!("Unified northward event processor started");
                events_bus
                    .process(events_rx, token, move |envelope| {
                        let northward_manager = Arc::clone(&northward_manager);
                        let control = Arc::clone(&control);
                        async move {
                            Self::handle_northward_event(envelope, &northward_manager, &control)
                                .await;
                        }
                    })
                    .await;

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
        let Some(source) = envelope.source.upgrade() else {
            return;
        };
        let app_id = envelope.app_id;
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
        // Declare the guard first so cancellation retires payload and receipt before admission.
        let _admission = envelope.admission;
        let event = envelope.event;
        let control_receipt = envelope.control_receipt;
        let received_at = envelope.received_at;
        match event {
            NorthwardEvent::CommandReceived(cmd) => {
                let input_receiving = cmd.receiving.clone();
                let received_at = cmd.received_at.min(received_at);
                info!(
                    app_id = app_id,
                    command_id = %cmd.correlation_id,
                    command_key = %cmd.key,
                    target_type = ?cmd.target_type,
                    "Processing command from northward app"
                );

                match cmd.target_type {
                    TargetType::Gateway => {
                        let response = Self::handle_gateway_commands(cmd)
                            .await
                            .with_receiving(input_receiving, None);
                        Self::reply_to_source(&source, NorthwardData::RpcResponse(response)).await;
                    }
                    TargetType::SubDevice => {
                        let original = &control.coordinator.original;
                        let receiving =
                            match ng_gateway_runtime::allocation::Shared::try_new(original, || {
                                DataLease::from(ByteLease::new(original.clone()))
                            }) {
                                Ok(receiving) => receiving,
                                Err(_) => {
                                    warn!(app_id, "Control response data admission rejected");
                                    return;
                                }
                            };
                        let response = Self::handle_subdevice_commands(
                            cmd,
                            control,
                            &source,
                            received_at,
                            receiving,
                            control_receipt,
                        )
                        .await;
                        let output_receiving = response.retained().clone();
                        drop(response.then(|response| async {
                            match response {
                                Ok(response) => Self::reply_to_source(&source, NorthwardData::RpcResponse(response.with_receiving(input_receiving, Some(output_receiving)))).await,
                                Err(error) => warn!(app_id, %error, "Control response data admission rejected"),
                            }
                        }).await);
                    }
                }
            }

            NorthwardEvent::WritePoint(req) => {
                let received_at = req.received_at.min(received_at);
                Self::handle_write_point(req, &source, control, received_at, control_receipt).await;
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
    }

    /// A plugin receives durable protocol state, never an echo of its requested value.
    async fn handle_write_point(
        req: WritePoint,
        source: &Arc<AppActor>,
        control: &Arc<ControlRuntime>,
        received_at: Instant,
        control_receipt: Option<oneshot::Sender<Uuid>>,
    ) {
        let original = &control.coordinator.original;
        let receiving = match ng_gateway_runtime::allocation::Shared::try_new(original, || {
            DataLease::from(ByteLease::new(original.clone()))
        }) {
            Ok(receiving) => receiving,
            Err(_) => {
                warn!(
                    app_id = source.app_id(),
                    "Control response data admission rejected"
                );
                return;
            }
        };
        // The incoming identifier moves into the reply and outlives event admission.
        if receiving.grow(req.request_id.capacity()).is_err() {
            warn!(
                app_id = source.app_id(),
                "Control reply identity admission rejected"
            );
            return;
        }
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
        let result = match control.coordinator.timeout(req.timeout_ms) {
            Ok(timeout) => {
                let deadline = received_at + timeout;
                control
                    .submit_from_app(
                        ControlRequest::PointWrite {
                            point_id: req.point_id,
                            value: ControlValue::Typed(req.value),
                        },
                        caller,
                        Arc::clone(source),
                        receiving.clone(),
                    )
                    .await
                    .then(|result| async {
                        let operation = result?;
                        if let Some(receipt) = control_receipt {
                            let _ = receipt.send(operation.operation_id);
                        }
                        control
                            .coordinator
                            .wait(operation.operation_id, deadline, &receiving)
                            .await?;
                        // Only historical receipt fields are consumed by this native reply.
                        control
                            .coordinator
                            .snapshot(operation.operation_id, &receiving)
                            .await?
                            .ok_or_else(|| {
                                receiving
                                    .format(format_args!("Control evidence is missing"))
                                    .map(NGError::InvalidStateError)
                                    .unwrap_or(NGError::DataAdmission)
                            })
                    })
                    .await
            }
            Err(error) => BackingOwner::new(Err(error), receiving.clone()),
        };
        let response = result.map(|result| {
            Ok(match result {
                Ok((operation, mut events)) => {
                    let last = events.pop();
                    let (reason, evidence) = last
                        .map(|event| (event.reason, event.evidence))
                        .unwrap_or_default();
                    let target = WritePointResponseTarget {
                        request_id: req.request_id,
                        point_id: req.point_id,
                        device_id: operation.device_id,
                        device_name: Self::control_response_label(
                            operation
                                .target_snapshot
                                .get("deviceName")
                                .and_then(serde_json::Value::as_str)
                                .unwrap_or(""),
                            &receiving,
                        )?,
                        point_key: Self::control_response_label(
                            operation
                                .target_snapshot
                                .get("pointKey")
                                .and_then(serde_json::Value::as_str)
                                .unwrap_or(""),
                            &receiving,
                        )?,
                    };
                    WritePointResponse::operation(
                        target,
                        ControlReceipt {
                            operation_id: operation.operation_id,
                            state: operation.state,
                            phase: operation.phase,
                            reason,
                            evidence,
                        },
                        Utc::now(),
                        receiving.clone(),
                    )
                }
                Err(error) => WritePointResponse::rejected(
                    WritePointResponseTarget {
                        request_id: req.request_id,
                        point_id: req.point_id,
                        device_id: 0,
                        device_name: Self::control_response_label("", &receiving)?,
                        point_key: Self::control_response_label("", &receiving)?,
                    },
                    WritePointError::new(
                        error.point_write_kind(),
                        receiving
                            .format(format_args!("{error}"))
                            .map_err(|_| NGError::DataAdmission)?,
                    ),
                    Utc::now(),
                    receiving.clone(),
                ),
            })
        });
        drop(response.then(|response: NGResult<WritePointResponse>| async {
            match response {
                Ok(response) => Self::reply_to_source(source, NorthwardData::WritePointResponse(response)).await,
                Err(error) => warn!(app_id=source.app_id(), %error, "Control response data admission rejected"),
            }
        }).await);
    }

    /// Admit the complete immutable label before constructing its reply allocation.
    fn control_response_label(text: &str, receiving: &DataLease) -> NGResult<Arc<str>> {
        let bytes = std::alloc::Layout::new::<[usize; 2]>()
            .extend(
                std::alloc::Layout::array::<u8>(text.len()).map_err(|_| NGError::DataAdmission)?,
            )
            .map_err(|_| NGError::DataAdmission)?
            .0
            .pad_to_align()
            .size();
        receiving.grow(bytes).map_err(|_| NGError::DataAdmission)?;
        Ok(Arc::from(text))
    }

    /// Replies remain bound to the producing instance even if its app ID is reused.
    async fn reply_to_source(source: &AppActor, response: NorthwardData) {
        if let NorthwardData::WritePointResponse(reply) = &response {
            let Some(receiving) = reply.receiving() else {
                warn!(
                    app_id = source.app_id(),
                    "Control reply has no original receiving owner"
                );
                return;
            };
            let Some(bytes) = std::alloc::Layout::new::<[usize; 2]>()
                .extend(std::alloc::Layout::new::<NorthwardData>())
                .ok()
                .map(|(layout, _)| layout.pad_to_align().size())
            else {
                warn!(
                    app_id = source.app_id(),
                    "Control reply container layout refused"
                );
                return;
            };
            if receiving.grow(bytes).is_err() {
                warn!(
                    app_id = source.app_id(),
                    "Control reply container admission refused"
                );
                return;
            }
        }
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
        receiving: ng_gateway_runtime::allocation::Shared<DataLease>,
        control_receipt: Option<oneshot::Sender<Uuid>>,
    ) -> BackingOwner<NGResult<ClientRpcResponse>, ng_gateway_runtime::allocation::Shared<DataLease>>
    {
        let Some(idempotency_key) = cmd.idempotency_key else {
            return BackingOwner::new(Ok(ClientRpcResponse::error(cmd.correlation_id,cmd.target_type,cmd.device_id.unwrap_or_default(),cmd.device_name,
                "A stable business idempotencyKey is required for device controls; correlation identifiers are not execution identities".into())), receiving);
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
                return BackingOwner::new(
                    Ok(ClientRpcResponse::error(
                        cmd.correlation_id,
                        cmd.target_type,
                        cmd.device_id.unwrap_or_default(),
                        cmd.device_name,
                        "Point RPC requires a sub-device name".into(),
                    )),
                    receiving,
                );
            };
            let point: RpcPointWriteParameters =
                match serde_json::from_value(cmd.params.take().unwrap_or_default()) {
                    Ok(point) => point,
                    Err(error) => {
                        return BackingOwner::new(
                            Ok(ClientRpcResponse::error(
                                cmd.correlation_id,
                                cmd.target_type,
                                cmd.device_id.unwrap_or_default(),
                                cmd.device_name,
                                format!("Point RPC requires exact pointKey and value: {error}"),
                            )),
                            receiving,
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
                return BackingOwner::new(
                    Ok(ClientRpcResponse::error(
                        cmd.correlation_id,
                        cmd.target_type,
                        cmd.device_id.unwrap_or_default(),
                        cmd.device_name,
                        "Point RPC target or value is invalid".into(),
                    )),
                    receiving,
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
        let formatting = receiving.clone();
        control
            .submit_from_app(request, caller, Arc::clone(source), receiving)
            .await
            .map(|result| {
                Ok(match result {
                    Ok(operation) => {
                        if let Some(receipt) = control_receipt {
                            let _ = receipt.send(operation.operation_id);
                        }
                        ClientRpcResponse::success(
                            cmd.correlation_id,
                            cmd.target_type,
                            operation.device_id,
                            cmd.device_name,
                            serde_json::json!({
                                "operationId": operation.operation_id,
                                "state": operation.state,
                            }),
                        )
                    }
                    Err(error) => ClientRpcResponse::error(
                        cmd.correlation_id,
                        cmd.target_type,
                        cmd.device_id.unwrap_or_default(),
                        cmd.device_name,
                        formatting
                            .format(format_args!("{error}"))
                            .map_err(|_| NGError::DataAdmission)?,
                    ),
                })
            })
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

/// One retained absolute deadline and fixed evidence slots; no growing error list.
#[derive(Default)]
struct GatewayRetirement {
    deadline: Option<tokio::time::Instant>,
    failures: [Option<Arc<ng_gateway_error::lifecycle::ShutdownStageFailure>>; 12],
}

/// A cancelled caller leaves each component's real handles owned by that component.
async fn retire_gateway_stage(
    retained: &mut Option<Arc<ng_gateway_error::lifecycle::ShutdownStageFailure>>,
    component: ng_gateway_error::lifecycle::ShutdownComponent,
    deadline: tokio::time::Instant,
    future: impl std::future::Future<Output = NGResult<()>>,
) {
    let failure = match timeout_at(deadline, future).await {
        Ok(Ok(())) if tokio::time::Instant::now() < deadline => None,
        Ok(Err(cause)) => {
            Some(ng_gateway_error::lifecycle::ShutdownStageFailure::Failed { component, cause })
        }
        Ok(Ok(())) | Err(_) => Some(
            ng_gateway_error::lifecycle::ShutdownStageFailure::Deadline {
                component,
                deadline,
            },
        ),
    };
    match (retained.as_ref(), failure) {
        (None, Some(failure)) => *retained = Some(Arc::new(failure)),
        (
            Some(original),
            Some(ng_gateway_error::lifecycle::ShutdownStageFailure::Failed { cause, .. }),
        ) if matches!(
            original.as_ref(),
            ng_gateway_error::lifecycle::ShutdownStageFailure::Deadline { .. }
        ) =>
        {
            *retained = Some(Arc::new(
                ng_gateway_error::lifecycle::ShutdownStageFailure::Retirement {
                    primary: Arc::clone(original),
                    retirement: cause,
                },
            ));
        }
        _ => {}
    }
}
