//! Next-generation NG Gateway Core
//!
//! This is a complete rewrite of the gateway system with focus on:
//! - High performance and scalability
//! - Elegant architecture with clear separation of concerns
//! - Efficient resource utilization
//! - Real-time data processing capabilities
//! - Comprehensive monitoring and diagnostics

use allocation::Shared as AllocationShared;
use log_control::{LogControlRuntime, SinkRegistration};
use ng_gateway_error::control::WritePointErrorKind;
use ng_gateway_native::plugin_identity::resident::NativeImageRegistry;
use oneshot::Sender;
use serde_json::Value;
pub mod persistence;

pub(crate) mod forwarding;

use self::persistence::GatewayPersistence;
use crate::{
    artifacts::BuiltinArtifacts,
    auth::AuthenticationService,
    capability::CapabilityOwner,
    collector::NGCollector,
    commissioning::{CommissioningContext, CommissioningService},
    configuration::{ConfigurationCoordinator, ConfigurationCoordinatorParams},
    control::ControlCoordinator,
    control_runtime::{ControlPersistence, ControlRuntime},
    engineering::service::EngineeringService,
    gateway::forwarding::Forwarder,
    network::service::NetworkService,
    northward::{
        actor::AppActor,
        bus::{processor::QueueCutover, NorthwardEventEnvelope, NorthwardEventsBus},
        configuration::{AppConfigurationOwner, AppConfigurationPersistence},
        loader::NorthwardLoader,
        manager::NGNorthwardManager,
    },
    quota_recovery,
    revocation::Revocations,
    southward::{
        bus::SouthwardDataBus, index::RuntimeIndex, loader::SouthwardLoader, NGSouthwardManager,
    },
};
use async_trait::async_trait;
use chrono::{DateTime, Duration as ChronoDuration, Utc};
use dashmap::DashMap;
use ng_gateway_common::{
    log::control::{self as log_control, LogOverrideChangeSink},
    metrics::{
        channel::{bounded, InstrumentedReceiver, InstrumentedSender},
        NGMetricsHub,
    },
};
use ng_gateway_domain::{
    authentication::{AuthenticatedPrincipal, AuthenticationAuthority},
    core::metrics::{
        AppActorState, ChannelStatsSnapshot, DeviceStatsSnapshot, GatewayStatusSnapshot,
        NorthwardAppStatsSnapshot,
    },
    domain::{
        app::{ChangeAppStatus, NewApp, UpdateApp},
        app_sub::{AppSubUpdate, NewAppSub},
        configuration::{ActivateRequest, ActivationRecovery},
        control::{
            target::ResolvedControlTarget, BrokerDelivery, ControlAuthority, ControlCapacity,
            ControlOperation, ControlRouteBinding,
        },
        control_request::{
            CancelControlRequest, ControlCaller, ControlOperationDetails, ControlRequest,
            ControlServiceStatus, ControlValue, CreateControlAuthority, ProposeControlRoute,
            ReconcileControlRequest, VerifyControlAuthority,
        },
        native_artifact::{DriverProbeInfo, NorthwardProbeInfo},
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
            ExtensionStoreQuotaPatch, ExtensionStoreQuotaSnapshot, GatewayQuotaSnapshot,
            GlobalQuotaResource, NorthwardEventsQuotaSnapshot, ProcessRssObservation, QuotaAmount,
            QuotaPolicyWitness, QuotaUsage,
        },
        system_settings::{LogLevel, RuntimeSettingKey},
    },
    enums::{
        common::{OsArch, OsType, SourceType},
        core::GatewayState,
    },
    error::{
        auth::AuthError,
        init::InitContextError,
        lifecycle::{GatewayShutdownFailure, ShutdownComponent, ShutdownStageFailure},
        NGError, NGResult,
    },
    lifecycle::{tasks::ProcessTasks, StartupContext},
    ports::{
        capability::Capabilities,
        commissioning::Commissioning,
        control_operations::ControlOperations,
        driver_registration::{DriverArtifactReader, DriverInstallation, DriverRegistrationStore},
        engineering::Engineering,
        logging::LogOverrideScope,
        metrics::MetricsSource,
        network::{NetworkManagement, NetworkStart, NetworkStarter},
        observation::RuntimeObservationPort,
        plugin_read::PluginArtifactReader,
        quota_journal::QuotaChanges,
        runtime_quotas::{QuotaApplyContext, QuotaPublicationGrant, RuntimeQuotas},
    },
    settings::{
        ControlAdmissionQuotaLimits, ExtensionStoreSettings, NorthwardEventQuotaLimits, Settings,
        SouthwardRetainedStateLimits,
    },
    web::{input::RequestInput, PrometheusTextPayload},
    AppRuntimeCmd, AppSubRuntimeCmd, ChannelRuntimeCmd, DriverRuntimeCmd, NorthwardManager,
    PluginRuntimeCmd, SouthwardManager,
};
use ng_gateway_models::{
    artifact_platform::{BinaryArch, BinaryOsType},
    broker::{IngressReceipt, Refusal},
    control::binding::PhysicalAuthorityId,
    identity::{BusinessKey, DeviceId, OperationId},
    lifecycle::{BusinessReadiness, DeliveryDrain, ForwardingWatermark, StartupStage, TaskRole},
};
use ng_gateway_repository::{
    control_operation::SqliteControlHistoryReader, resource_alarm::SqliteQuotaAlarms,
};
use ng_gateway_runtime::{
    admission::{ByteBudget, ByteLease, DataLease},
    allocation::{self, BackingOwner, Shared as NgGatewayRuntimeAllocationShared},
    cpu::CpuPool,
    execution::{ProcessMemory, RuntimeContext},
    supervision::TaskTicket,
};
use ng_gateway_sdk::{
    control_operation::ControlReceipt,
    engineering::Originals,
    error::{DriverError, NorthwardError},
    northward::{
        model::{
            ClientRpcResponse, Command, QueuePolicy, WritePoint, WritePointError,
            WritePointResponse, WritePointResponseTarget, POINT_WRITE_RPC_METHOD,
        },
        types::TargetType,
        NorthwardData, NorthwardEvent,
    },
    revocation::Authority,
    southward::types::Status,
};
use serde::Deserialize;
use std::{
    alloc::Layout,
    collections::HashMap,
    future::Future,
    io::{Error as IoError, ErrorKind as StdErrorKind, Result as StdResult},
    num::NonZeroU64,
    path::Path,
    sync::{Arc, Mutex as SyncMutex, OnceLock, Weak},
    time::{Duration, Instant},
};
use tokio::{
    fs,
    runtime::Handle,
    sync::{oneshot, Mutex, RwLock},
    time::{timeout_at, Instant as TimeInstant},
};
use tokio_util::sync::CancellationToken;
use tracing::{error, info, instrument, warn, Instrument};
use uuid::Uuid;

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct RpcPointWriteParameters {
    point_key: String,
    value: Value,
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
    logging: Arc<LogControlRuntime>,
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
        let overrides = self.logging.overrides();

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

/// Process-owned execution and observability resources transferred during application composition.
pub struct GatewayResources<'a> {
    pub execution: RuntimeContext,
    pub cpu: Arc<CpuPool>,
    pub supervised: ProcessTasks,
    pub memory: &'a ProcessMemory,
    pub logging: Arc<LogControlRuntime>,
}

/// Next-generation gateway implementation with high-performance architecture
pub struct NGGateway {
    logging: Arc<LogControlRuntime>,
    /// One persisted revocation authority survives native connector replacement.
    revocations: Arc<Revocations>,
    /// One authority serves all transports and is initialized before native control owners.
    authentication: Arc<AuthenticationService>,
    /// Owns every offline schema job, source catalog and immutable model lease.
    engineering: Arc<EngineeringService>,
    /// Account-bound local drafts and strictly scoped acquisition work.
    commissioning: Arc<CommissioningService>,
    capabilities: Arc<CapabilityOwner>,
    /// Component tasks outlive HTTP workers and bind to this process runtime.
    host_runtime: Handle,
    /// Native network work is admitted on the original process data domain.
    network_budget: ByteBudget,
    driver_artifacts: Arc<dyn DriverArtifactReader>,
    driver_registrations: Arc<dyn DriverRegistrationStore>,
    /// Original startup source for scoped policy drift observations.
    quota_settings: Settings,
    quota_alarms: Arc<SqliteQuotaAlarms>,
    quota_changes: QuotaChanges,
    native_images: Arc<NativeImageRegistry>,
    configuration: Arc<ConfigurationCoordinator>,
    app_configuration: Arc<AppConfigurationOwner>,
    /// Durable plugin usage from the same application pool as configuration.
    /// Persisted image identities for this installation's registration owner.
    plugin_artifacts: Arc<dyn PluginArtifactReader>,
    control: Arc<ControlRuntime>,
    control_history: Arc<SqliteControlHistoryReader>,
    /// The process startup retains the exact Web quota owner after listener activation.
    http_ingress: OnceLock<AllocationShared<dyn HttpIngressQuotaSource>>,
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
    /// High-performance collection engine
    collector: Arc<NGCollector>,

    /// Gateway state management
    state: Arc<RwLock<GatewayState>>,
    /// The lock serializes stop; the value preserves any unconfirmed cleanup evidence.
    retirement: Mutex<GatewayRetirement>,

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
    forwarding: Forwarder,
    supervised: ProcessTasks,
    log_sink: SyncMutex<Option<SinkRegistration>>,
    /// Northward events task handle for graceful shutdown
    northward_events_task: Mutex<Option<TaskTicket<NGError>>>,
    /// Cancellation token for tasks
    shutdown_token: CancellationToken,
}

/// The response slot and journal receipt have different lifetimes. Dispatching
/// an OPC UA write always retains its final service response independently.
struct IngressAcknowledgement {
    key: Option<BusinessKey>,
    delivery: Option<Arc<BrokerDelivery>>,
    waiter: Option<Sender<IngressReceipt>>,
}

impl IngressAcknowledgement {
    fn complete(self, outcome: IngressReceipt) {
        if let Some(waiter) = self.waiter {
            let _observer = waiter.send(outcome);
        }
    }

    async fn refuse(self, coordinator: &ControlCoordinator, reason: Refusal) {
        let result = match &self.delivery {
            Some(delivery) => {
                coordinator
                    .reject_delivery(delivery, reason, self.key.as_ref())
                    .await
            }
            None => IngressReceipt::Unavailable,
        };
        self.complete(result);
    }

    async fn registered(
        self,
        coordinator: &ControlCoordinator,
        result: &NGResult<ControlOperation>,
    ) {
        match result {
            Ok(operation) => self.complete(IngressReceipt::Registered(operation.operation_id)),
            Err(NGError::BrokerRefused(reason)) => self.refuse(coordinator, *reason).await,
            Err(NGError::Authentication(AuthError::Forbidden)) => {
                self.refuse(coordinator, Refusal::PermissionDenied).await
            }
            Err(
                NGError::ControlTargetRejected(_)
                | NGError::WireWriteValue(_)
                | NGError::PointWriteRejected {
                    kind:
                        WritePointErrorKind::TypeMismatch
                        | WritePointErrorKind::InvalidRequest
                        | WritePointErrorKind::OutOfRange,
                    ..
                },
            ) => self.refuse(coordinator, Refusal::InvalidControl).await,
            Err(
                NGError::ServiceUnavailable
                | NGError::ResourceExhausted(_)
                | NGError::DataAdmission,
            ) => self.complete(IngressReceipt::Unavailable),
            Err(_) => self.complete(IngressReceipt::Unknown),
        }
    }
}

struct NorthwardEventHandler {
    northward_manager: Arc<NGNorthwardManager>,
    control: Arc<ControlRuntime>,
    control_history: Arc<SqliteControlHistoryReader>,
    metrics: Weak<dyn MetricsSource>,
}

impl NGGateway {
    /// Prepare the original services before the application activates any workload.
    #[instrument(name = "gateway-prepare", skip_all)]
    pub async fn prepare(
        settings: &Settings,
        persistence: GatewayPersistence,
        startup: &StartupContext,
        resources: GatewayResources<'_>,
    ) -> NGResult<Arc<Self>, InitContextError> {
        let GatewayResources {
            execution,
            cpu,
            supervised,
            memory,
            logging,
        } = resources;
        info!("Initializing NGGateway with enhanced architecture");

        execution
            .ensure_current()
            .map_err(|cause| InitContextError::Component {
                stage: "gateway preparation original runtime domain",
                cause: Box::new(cause),
            })?;
        let host_runtime = execution.handle().clone();
        let original_runtime = execution.allocation_budget().clone();

        let authentication = AuthenticationService::new(
            persistence.authentication,
            settings,
            host_runtime.clone(),
            original_runtime.clone(),
            Arc::clone(&cpu),
            startup.deadline,
        )
        .await
        .map_err(|cause| InitContextError::Component {
            stage: "gateway preparation",
            cause: Box::new(cause),
        })?;
        let engineering = EngineeringService::prepare(
            startup,
            settings.general.engineering.clone(),
            persistence.engineering_assets,
            persistence.engineering_capture,
            host_runtime.clone(),
            Arc::clone(&authentication) as Arc<dyn AuthenticationAuthority>,
            original_runtime.clone(),
        )
        .await
        .map_err(|cause| InitContextError::Component {
            stage: "gateway preparation",
            cause: Box::new(cause),
        })?;

        let (os_type, os_arch) = (BinaryOsType::current(), BinaryArch::current());

        // Initialize the metrics hub (single source of truth) owned by this gateway instance.
        let metrics_hub =
            Arc::new(
                NGMetricsHub::new().map_err(|cause| InitContextError::Component {
                    stage: "gateway preparation",
                    cause: Box::new(cause),
                })?,
            );

        let southward_data_bus = Arc::new(SouthwardDataBus::default());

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

        let native_images = NativeImageRegistry::process(
            (&settings.general.native_libraries).into(),
            memory,
            (&settings.general.runtime).into(),
            settings.paths(),
        )
        .map_err(|cause| InitContextError::Component {
            stage: "gateway preparation",
            cause: Box::new(cause),
        })?;
        // Initialize driver system
        // Recover old intentions before artifact refresh can inspect their physical claims.
        let coordinator = ControlCoordinator::new(
            persistence.control_operations,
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
            NgGatewayRuntimeAllocationShared::try_new(&original_runtime, || {
                DataLease::from(ByteLease::new(original_runtime.clone()))
            })
            .map_err(|_| InitContextError::Component {
                stage: "builtin fingerprint data admission",
                cause: Box::new(NGError::DataAdmission),
            })?;
        let control_recovery = persistence.control_recovery;
        coordinator
            .recover(control_recovery.as_ref(), &artifact_receiving)
            .await
            .map_err(|cause| InitContextError::Component {
                stage: "gateway preparation",
                cause: Box::new(BackingOwner::new(cause, artifact_receiving.clone())),
            })?;
        if let Err(error) = BuiltinArtifacts::sync(
            persistence.builtin_artifacts.as_ref(),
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
        let southward_loader = SouthwardLoader::new(
            Arc::clone(&southward_registry),
            Arc::clone(&native_images),
            host_runtime.clone(),
            Arc::clone(&logging),
        );

        let drivers = persistence
            .driver_artifacts
            .startup(os_type, os_arch)
            .await
            .map_err(|cause| InitContextError::Component {
                stage: "gateway preparation",
                cause: Box::new(cause),
            })?;
        for driver in drivers {
            if let Err(error) = driver.identity.validate() {
                error!(driver_id=driver.id,%error,"Driver registration has no valid artifact identity");
                continue;
            }
            if let Err(error) = southward_loader
                .load_driver_library(
                    Path::new(&driver.path),
                    driver.id,
                    driver.source,
                    &driver.identity,
                )
                .await
            {
                error!(driver_id=driver.id,%error,"Driver artifact was not loaded; diagnostic access remains available");
            }
        }

        // Initialize southward manager (owns snapshot GC config).
        // Use Arc to avoid repeated multi-Arc clones for hot-reloadable settings.
        let southward_cfg = Arc::new(settings.general.southward.clone());
        let revocations = Revocations::new(
            persistence.revocations,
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
                Arc::clone(&revocations) as Arc<dyn Authority>,
                Arc::clone(&engineering) as Arc<dyn Originals>,
                memory.clone(),
                host_runtime.clone(),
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
            host_runtime.clone(),
            Arc::clone(&logging),
        ));

        let plugin_artifacts = persistence.plugin_artifacts;
        let plugins = plugin_artifacts
            .platform_artifacts(OsType::from(os_type), OsArch::from(os_arch))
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
            persistence.app_extensions,
            host_runtime.clone(),
            settings.general.northward.extension_store,
        )
        .map_err(|cause| InitContextError::Component {
            stage: "gateway preparation",
            cause: Box::new(cause),
        })?;

        let capabilities = CapabilityOwner::new(
            host_runtime.clone(),
            Arc::clone(&southward_manager),
            Arc::clone(&northward_manager),
            Arc::clone(&authentication) as Arc<dyn AuthenticationAuthority>,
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
        let configuration = ConfigurationCoordinator::new(ConfigurationCoordinatorParams {
            activation_store: persistence.channel_activation,
            restoration: persistence.channel_restoration,
            writer: persistence.configuration_writer,
            publication_store: persistence.publication_writer,
            commissioning: persistence.commissioning,
            runtime: Arc::clone(&southward_manager),
            collector: Arc::clone(&collector),
            capabilities: Some(Arc::clone(&capabilities)),
            bus: Arc::clone(&southward_data_bus),
            settings: Arc::clone(&southward_cfg),
            engineering: Some(Arc::clone(&engineering)),
            publication_limits: (&settings.general.engineering).into(),
            control_capacity: ControlCapacity::from(&settings.general.control),
            host_runtime: host_runtime.clone(),
            original: original_runtime.clone(),
        })
        .map_err(|cause| InitContextError::Component {
            stage: "configuration coordinator preparation",
            cause: Box::new(cause),
        })?;
        let control_authentication = Arc::clone(&authentication);
        let control = ControlRuntime::new(
            control_authentication,
            coordinator,
            ControlPersistence {
                authorities: persistence.control_authority,
                driver_artifacts: Arc::clone(&persistence.driver_artifacts),
                actions: persistence.control_actions,
                activation: persistence.control_activation,
            },
            Arc::clone(&southward_manager),
            Arc::clone(&northward_manager),
        );
        let shutdown_token = CancellationToken::new();
        let app_configuration = AppConfigurationOwner::new(
            host_runtime.clone(),
            AppConfigurationPersistence {
                configuration: persistence.app_configuration,
                app_deletion: persistence.app_deletion,
                app_queue: persistence.app_queue,
                subscriptions: persistence.app_subscriptions,
            },
            Arc::clone(&northward_manager),
            Arc::clone(&northward_events_bus),
            shutdown_token.clone(),
            settings.general.northward.clone(),
        )
        .map_err(|cause| InitContextError::Component {
            stage: "gateway preparation",
            cause: Box::new(cause),
        })?;
        let commissioning = Arc::new(
            CommissioningService::new(CommissioningContext {
                coordinator: Arc::clone(&configuration),
                southward: Arc::clone(&southward_manager),
                runtime: host_runtime.clone(),
                capabilities: Arc::clone(&capabilities) as Arc<dyn Capabilities>,
                authentication: Arc::clone(&authentication) as Arc<dyn AuthenticationAuthority>,
                engineering: Arc::clone(&engineering),
                settings: &settings.general.commissioning,
                engineering_settings: &settings.general.engineering,
                original: memory,
                cpu,
            })
            .map_err(|cause| InitContextError::Component {
                stage: "commissioning preparation",
                cause: Box::new(cause),
            })?,
        );
        let gateway = Arc::new(Self {
            revocations,
            authentication,
            engineering,
            commissioning,
            capabilities,
            host_runtime,
            network_budget: original_runtime,
            driver_artifacts: persistence.driver_artifacts,
            driver_registrations: persistence.driver_registrations,
            quota_settings: settings.clone(),
            quota_alarms: persistence.quota_alarms,
            quota_changes: persistence.quota_changes,
            native_images,
            logging,
            configuration,
            app_configuration,
            plugin_artifacts,
            control,
            control_history: persistence.control_history,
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
            retirement: Mutex::new(GatewayRetirement::default()),
            southward_data_bus: Arc::clone(&southward_data_bus),
            northward_events_bus: Arc::clone(&northward_events_bus),
            northward_events_rx: Arc::new(RwLock::new(Some(northward_events_rx))),
            start_time: Some(Utc::now()),
            log_sink: SyncMutex::new(None),
            forwarding: Forwarder::new(),
            supervised,
            northward_events_task: Mutex::new(None),
            shutdown_token,
        });

        info!("Gateway owners prepared without background activation");
        Ok(gateway)
    }

    /// Bind the receiving quota owners prepared by the installed Web server.
    pub fn bind_http_quotas(
        &self,
        ingress: Option<AllocationShared<dyn HttpIngressQuotaSource>>,
        management: Option<AllocationShared<dyn QuotaManagementSource>>,
    ) -> NGResult<()> {
        if let Some(source) = ingress {
            self.http_ingress.set(source).map_err(|_| {
                NGError::InvalidStateError(
                    "The original HTTP ingress quota owner is already bound".into(),
                )
            })?;
        }
        if let Some(source) = management {
            self.northward_manager.bind_quota_management(source)?;
        }
        Ok(())
    }
}

impl NetworkStarter for NGGateway {
    fn start_network(&self, input: NetworkStart<'_>) -> NGResult<Arc<dyn NetworkManagement>> {
        let service = self.host_runtime.block_on(NetworkService::new(
            self.network_budget.clone(),
            input.startup,
            input.probe,
            input.status,
            input.services,
            input.bus,
        ))?;
        Ok(Arc::new(service))
    }
}

impl NGGateway {
    /// Registered observations share host authorization, admission and lifecycle ownership.
    pub fn capabilities(&self) -> Arc<dyn Capabilities> {
        Arc::clone(&self.capabilities) as Arc<dyn Capabilities>
    }

    /// Draft reads never imply permission to operate the installed runtime.
    pub fn commissioning(&self) -> Arc<dyn Commissioning> {
        Arc::clone(&self.commissioning) as Arc<dyn Commissioning>
    }

    /// Offline engineering has its own resource/lifetime owner and needs no live driver.
    pub fn engineering(&self) -> Arc<dyn Engineering> {
        Arc::clone(&self.engineering) as Arc<dyn Engineering>
    }

    /// Shared host authority; transports cannot construct independent authorization caches.
    pub fn authentication(&self) -> Arc<dyn AuthenticationAuthority> {
        Arc::clone(&self.authentication) as Arc<dyn AuthenticationAuthority>
    }

    /// Activate only after the application retains this exact owner.
    #[instrument(name = "gateway-start", skip_all)]
    pub async fn start(self: Arc<Self>, context: StartupContext) -> NGResult<()> {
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
        self.commissioning.recover(&context).await?;
        self.app_configuration
            .initialize_topology(
                Arc::clone(&self.quota_alarms),
                &self.quota_settings,
                &context,
            )
            .await?;
        context.check()?;
        // Close the semantic loop for cdylib log level control:
        // lease/override changes (including expiry) => `ng_driver_set_max_level` / `ng_plugin_set_max_level`.
        //
        // Best-effort: install once and align all loaded libs to current effective global level.
        {
            let rt = &self.logging;
            let sink = SinkRegistration::install(
                rt.overrides(),
                Arc::new(CdyLibLogOverrideSink {
                    logging: Arc::clone(rt),
                    driver_loader: self.southward_loader.clone(),
                    index: self.southward_manager.runtime_index(),
                    plugin_loader: Arc::clone(&self.northward_loader),
                    northward_manager: Arc::clone(&self.northward_manager),
                }),
            )?;
            *self
                .log_sink
                .lock()
                .map_err(|_| NGError::ServiceUnavailable)? = Some(sink);
            let desired: u8 = rt.overrides().effective_global_level().into();
            let _ = self.southward_loader.set_max_level_all(desired);
            let _ = self.northward_loader.set_max_level_all(desired);
        }

        context.check()?;
        self.collector.start().await?;
        context.check()?;
        self.forwarding
            .start(
                &self.supervised,
                Arc::clone(&self.northward_manager),
                Arc::clone(&self.southward_manager),
                Arc::clone(&self.southward_data_bus),
            )
            .await?;
        context.check()?;
        self.start_northward_event_processor().await?;
        context.check()?;
        self.configuration.restore(context.clone()).await?;
        let mut state = self.state.write().await;
        context.check()?;
        *state = GatewayState::Running;
        info!("Gateway activation completed under original startup witnesses");
        Ok(())
    }

    /// Reconcile durable quotas only after the original gateway and web owners activate.
    pub async fn confirm_quota_startup(&self, context: &StartupContext) {
        if let Err(error) = context.check() {
            warn!(%error, "Quota boot receipt needs recovery");
            return;
        }
        let scope = match self.quota_changes.unresolved_resource().await {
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
                    quota_recovery::reconcile::<ExtensionStoreQuotaPatch>(
                        &self.quota_changes,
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
                    quota_recovery::reconcile::<NorthwardEventsQuotaPatch>(
                        &self.quota_changes,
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
                    quota_recovery::reconcile::<NorthwardEventQueueQuotaPatch>(
                        &self.quota_changes,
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
                    quota_recovery::reconcile::<AppConfigurationQuotaPatch>(
                        &self.quota_changes,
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
                    quota_recovery::reconcile::<SouthwardRetainedStateQuotaPatch>(
                        &self.quota_changes,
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
                    quota_recovery::reconcile::<SouthwardConfigurationQuotaPatch>(
                        &self.quota_changes,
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
                    quota_recovery::reconcile::<SouthwardMaterialQuotaPatch>(
                        &self.quota_changes,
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
                    quota_recovery::reconcile::<EthernetCaptureQuotaPatch>(
                        &self.quota_changes,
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
                    quota_recovery::reconcile::<ControlAdmissionQuotaPatch>(
                        &self.quota_changes,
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
                    quota_recovery::reconcile::<NativeLibraryQuotaPatch>(
                        &self.quota_changes,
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
                    quota_recovery::reconcile::<EngineeringAdmissionQuotaPatch>(
                        &self.quota_changes,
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
                    quota_recovery::reconcile::<EngineeringAssetQuotaPatch>(
                        &self.quota_changes,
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
                    quota_recovery::reconcile::<EngineeringBrowseQuotaPatch>(
                        &self.quota_changes,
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
                    quota_recovery::reconcile::<EngineeringComparisonQuotaPatch>(
                        &self.quota_changes,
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
                    quota_recovery::reconcile::<EngineeringMappingQuotaPatch>(
                        &self.quota_changes,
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
                    quota_recovery::reconcile::<EngineeringPublicationQuotaPatch>(
                        &self.quota_changes,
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
                    quota_recovery::reconcile::<EngineeringSourceQuotaPatch>(
                        &self.quota_changes,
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
                    quota_recovery::reconcile::<EngineeringValidatorQuotaPatch>(
                        &self.quota_changes,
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
                    quota_recovery::reconcile::<AuthAdmissionQuotaPatch>(
                        &self.quota_changes,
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
                    quota_recovery::reconcile::<LoginAdmissionQuotaPatch>(
                        &self.quota_changes,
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
                    quota_recovery::reconcile::<SessionAdmissionQuotaPatch>(
                        &self.quota_changes,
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
                    quota_recovery::reconcile::<AuthorizationPolicyQuotaPatch>(
                        &self.quota_changes,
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
                    quota_recovery::reconcile::<HttpIngressQuotaPatch>(
                        &self.quota_changes,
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
                    quota_recovery::reconcile::<WebSocketAdmissionQuotaPatch>(
                        &self.quota_changes,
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
                    quota_recovery::reconcile::<WebSocketTrafficQuotaPatch>(
                        &self.quota_changes,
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
                    quota_recovery::reconcile::<WebUiPreparationQuotaPatch>(
                        &self.quota_changes,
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
                    quota_recovery::reconcile::<WebUiResponseQuotaPatch>(
                        &self.quota_changes,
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
                    quota_recovery::reconcile::<WebTlsPemQuotaPatch>(
                        &self.quota_changes,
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
                    quota_recovery::reconcile::<WebTlsWorkQuotaPatch>(
                        &self.quota_changes,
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
                    quota_recovery::reconcile::<WebTemplateTransportQuotaPatch>(
                        &self.quota_changes,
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
                    quota_recovery::reconcile::<CapabilityAdmissionQuotaPatch>(
                        &self.quota_changes,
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
                    quota_recovery::reconcile::<WebTemplateWorkbookQuotaPatch>(
                        &self.quota_changes,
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

    /// Use the same control and configuration authorities consulted by real operations.
    pub fn business_readiness(&self) -> BusinessReadiness {
        let field = self.metrics_hub.snapshot_southward_manager();
        BusinessReadiness {
            control: self.control.coordinator.new_execution_available()
                && self.authentication.control_ready(),
            configuration: self
                .configuration
                .quota_snapshot()
                .is_ok_and(|snapshot| snapshot.accepting)
                && self.app_configuration.quota_snapshot().accepting,
            channels: field.total_channels,
            connected_channels: field.connected_channels,
        }
    }

    /// Observe the forwarding owner independently of device and broker connectivity.
    pub async fn check_forwarding(&self, until: TimeInstant) -> StdResult<()> {
        self.forwarding.check_responsive(until).await
    }

    /// Observe issued delivery outcomes after the northward retirement pass.
    pub fn delivery_drain(&self) -> Option<DeliveryDrain> {
        self.northward_manager.delivery_drain()
    }

    /// Read the final local watermark only after this gateway confirmed full retirement.
    pub async fn forwarding_watermark(&self) -> Option<ForwardingWatermark> {
        if *self.state.read().await != GatewayState::Stopped {
            return None;
        }
        self.forwarding.watermark().await
    }

    /// Close new control and configuration work before reporting the process as stopping.
    /// Already accepted operations continue under their existing owners and cancellation policy.
    pub fn close_mutation_admission(&self) {
        self.control.coordinator.close_admission();
        self.configuration.close_admission();
        self.app_configuration.close_admission();
    }

    /// Drain under the original process shutdown deadline; never renew it.
    #[instrument(name = "gateway-stop", skip_all)]
    pub async fn stop(&self, requested: TimeInstant) -> NGResult<()> {
        self.close_mutation_admission();
        let mut retirement = self.retirement.lock().await;
        if *self.state.read().await == GatewayState::Stopped {
            return Ok(());
        }
        let deadline = *retirement.deadline.get_or_insert(requested);
        *self.state.write().await = GatewayState::Stopping;
        if let Some(task) = self.northward_events_task.lock().await.as_ref() {
            task.expect_stop();
        }
        drop(
            self.log_sink
                .lock()
                .map_err(|_| NGError::ServiceUnavailable)?
                .take(),
        );
        self.shutdown_token.cancel();
        // Continue observing actual owners on repeated waits, while old failure
        // evidence and the original deadline remain unchanged.
        retire_gateway_stage(
            &mut retirement.failures[13],
            ShutdownComponent::GatewayCommissioning,
            deadline,
            self.commissioning.shutdown(),
        )
        .await;
        retire_gateway_stage(
            &mut retirement.failures[0],
            ShutdownComponent::GatewayCapabilities,
            deadline,
            self.capabilities.shutdown(),
        )
        .await;
        retire_gateway_stage(
            &mut retirement.failures[1],
            ShutdownComponent::GatewayEngineering,
            deadline,
            self.engineering.shutdown(),
        )
        .await;
        retire_gateway_stage(
            &mut retirement.failures[2],
            ShutdownComponent::GatewayAuthentication,
            deadline,
            async { self.authentication.stop().await.map_err(NGError::from) },
        )
        .await;
        retire_gateway_stage(
            &mut retirement.failures[3],
            ShutdownComponent::GatewayControl,
            deadline,
            self.control.coordinator.shutdown(),
        )
        .await;
        retire_gateway_stage(
            &mut retirement.failures[4],
            ShutdownComponent::GatewayConfiguration,
            deadline,
            self.configuration.shutdown(),
        )
        .await;
        retire_gateway_stage(
            &mut retirement.failures[5],
            ShutdownComponent::GatewayApps,
            deadline,
            self.app_configuration.shutdown(),
        )
        .await;
        retire_gateway_stage(
            &mut retirement.failures[7],
            ShutdownComponent::GatewayNorthwardEvents,
            deadline,
            async {
                let task = self.northward_events_task.lock().await;
                if let Some(task) = task.as_ref() {
                    task.wait()
                        .await
                        .map_err(|error| NGError::StdError(Box::new(error)))?;
                }
                Ok(())
            },
        )
        .await;
        // A cancelled native read can request an immediate reconnect. Close
        // every channel's attempt authority before issuing that cancellation.
        let southward = self.southward_manager.begin_retirement(deadline);
        retire_gateway_stage(
            &mut retirement.failures[8],
            ShutdownComponent::GatewayCollector,
            deadline,
            self.collector.stop(),
        )
        .await;
        retire_gateway_stage(
            &mut retirement.failures[9],
            ShutdownComponent::GatewaySouthward,
            deadline,
            southward,
        )
        .await;
        retire_gateway_stage(
            &mut retirement.failures[6],
            ShutdownComponent::GatewayForwarding,
            deadline,
            self.forwarding.finish(),
        )
        .await;
        if retirement.failures[8].is_none()
            && retirement.failures[9].is_none()
            && retirement.failures[6].is_none()
        {
            retire_gateway_stage(
                &mut retirement.failures[9],
                ShutdownComponent::GatewaySouthward,
                deadline,
                async { self.southward_manager.release_quiescent_channels() },
            )
            .await;
        }
        retire_gateway_stage(
            &mut retirement.failures[10],
            ShutdownComponent::GatewayRevocations,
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
            ShutdownComponent::GatewayNorthward,
            deadline,
            self.northward_manager.shutdown(deadline),
        )
        .await;
        retire_gateway_stage(
            &mut retirement.failures[12],
            ShutdownComponent::GatewayNativeLogs,
            deadline,
            async {
                self.native_images
                    .retire_log_producers(deadline)
                    .await
                    .map_err(|cause| NGError::StdError(Box::new(cause)))
            },
        )
        .await;
        if retirement.failures.iter().any(Option::is_some) {
            let failure = Arc::new(GatewayShutdownFailure {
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

    /// Bind the existing WebSocket quota owner after the Web activation.
    pub fn bind_websocket_quota(&self, source: Arc<dyn WebSocketQuotaSource>) -> NGResult<()> {
        self.websocket_admission.set(source).map_err(|_| {
            NGError::InvalidStateError("WebSocket quota owner is already installed".into())
        })
    }

    /// Bind readback of the original static asset domain after Web activation.
    pub fn bind_web_ui_quota(&self, source: Arc<dyn WebUiQuotaSource>) -> NGResult<()> {
        self.web_ui_preparation.set(source).map_err(|_| {
            NGError::InvalidStateError("Web UI quota owner is already installed".into())
        })
    }

    /// Bind the original TLS observer after successful Web activation.
    pub fn bind_web_tls_quota(&self, source: Arc<dyn WebTlsQuotaSource>) -> NGResult<()> {
        self.web_tls.set(source).map_err(|_| {
            NGError::InvalidStateError("Web TLS quota owner is already installed".into())
        })
    }

    /// Bind the one original template import/export service.
    pub fn bind_web_template_quota(&self, source: Arc<dyn WebTemplateQuotaSource>) -> NGResult<()> {
        self.web_template.set(source).map_err(|_| {
            NGError::InvalidStateError(
                "The original template quota owner is already installed".into(),
            )
        })
    }

    /// Clone the installed lock-free runtime observation port for Web monitor assembly.
    pub fn runtime_observation(&self) -> Arc<dyn RuntimeObservationPort> {
        Arc::clone(&self.southward_manager) as Arc<dyn RuntimeObservationPort>
    }

    /// Get the southward manager for accessing channel connection states
    pub fn southward_manager(&self) -> Arc<dyn SouthwardManager> {
        Arc::clone(&self.southward_manager) as Arc<dyn SouthwardManager>
    }

    /// Get the northward manager for accessing app connection states
    pub fn northward_manager(&self) -> Arc<dyn NorthwardManager> {
        Arc::clone(&self.northward_manager) as Arc<dyn NorthwardManager>
    }
}

#[async_trait]
impl ControlOperations for NGGateway {
    fn control_status(
        &self,
        input: RequestInput<()>,
    ) -> RequestInput<NGResult<ControlServiceStatus>> {
        let result = self
            .control
            .coordinator
            .status_with_credentials(input.storage_credit(), || {
                self.authentication.control_ready()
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
        input: RequestInput<OperationId>,
    ) -> RequestInput<NGResult<Option<ControlOperationDetails>>> {
        let retention = input.context().into_parts().retention;
        input
            .then(|id| async move {
                self.control
                    .details(self.control_history.as_ref(), id, &retention)
                    .await
            })
            .await
    }

    async fn cancel_control_operation(
        &self,
        id: OperationId,
        request: RequestInput<CancelControlRequest>,
        principal: AuthenticatedPrincipal,
    ) -> RequestInput<NGResult<ControlOperation>> {
        self.control.cancel_operation(id, request, principal).await
    }

    async fn find_control_operation(
        &self,
        input: RequestInput<(String, BusinessKey)>,
    ) -> RequestInput<NGResult<Option<ControlOperationDetails>>> {
        let retention = input.context().into_parts().retention;
        input
            .then(|(principal, key)| async move {
                let history = self.control_history.as_ref();
                let Some(id) = self
                    .control
                    .coordinator
                    .find(history, &principal, &key, &retention)
                    .await?
                else {
                    return Ok(None);
                };
                self.control.details(history, id, &retention).await
            })
            .await
    }

    async fn reconcile_control(
        &self,
        id: OperationId,
        request: RequestInput<ReconcileControlRequest>,
        principal: AuthenticatedPrincipal,
    ) -> RequestInput<NGResult<ControlOperation>> {
        self.control.reconcile(id, request, principal).await
    }

    async fn create_control_authority(
        &self,
        request: RequestInput<CreateControlAuthority>,
        principal: AuthenticatedPrincipal,
    ) -> RequestInput<NGResult<ControlAuthority>> {
        self.control.create_authority(request, principal).await
    }

    async fn verify_control_authority(
        &self,
        id: PhysicalAuthorityId,
        request: RequestInput<VerifyControlAuthority>,
        principal: AuthenticatedPrincipal,
    ) -> RequestInput<NGResult<ControlAuthority>> {
        self.control
            .verify_authority(id, request, principal, false)
            .await
    }

    async fn invalidate_control_authority(
        &self,
        id: PhysicalAuthorityId,
        request: RequestInput<VerifyControlAuthority>,
        principal: AuthenticatedPrincipal,
    ) -> RequestInput<NGResult<ControlAuthority>> {
        self.control
            .verify_authority(id, request, principal, true)
            .await
    }

    async fn propose_control_route(
        &self,
        id: DeviceId,
        request: RequestInput<ProposeControlRoute>,
        principal: AuthenticatedPrincipal,
    ) -> RequestInput<NGResult<ControlRouteBinding>> {
        self.control.propose_route(id, request, principal).await
    }

    async fn verify_control_route(
        &self,
        id: DeviceId,
        request: RequestInput<VerifyControlAuthority>,
        principal: AuthenticatedPrincipal,
    ) -> RequestInput<NGResult<ControlRouteBinding>> {
        self.control.verify_route(id, request, principal).await
    }
}

#[async_trait]
impl RuntimeQuotas for NGGateway {
    fn extension_store_quota(&self) -> NGResult<ExtensionStoreQuotaSnapshot> {
        self.northward_manager.extension_store_quota()
    }

    fn publish_extension_store_quota(
        &self,
        expected_owner: Uuid,
        expected_revision: u64,
        policy: ExtensionStoreSettings,
    ) -> NGResult<u64> {
        self.northward_manager.publish_extension_store_quota(
            expected_owner,
            expected_revision,
            policy,
        )
    }

    /// Sample the same original owners for the management API and Prometheus scrape.
    async fn resource_quota_snapshot(&self) -> GatewayQuotaSnapshot {
        let (active_sessions, publication_usage) = tokio::join!(
            self.active_session_usage(),
            self.engineering_publication_usage(),
        );
        let mut session_admission = self.session_admission_quota();
        session_admission.active_sessions = active_sessions;
        let mut engineering_publication = self.engineering_publication_quota();
        engineering_publication.storage = publication_usage;
        GatewayQuotaSnapshot {
            process_rss: self.process_rss_observation(),
            extension_store: self.extension_store_quota().ok(),
            northward_events: self.northward_events_quota(),
            northward_event_queue: self.northward_event_queue_quota(),
            northward_app_configuration: self.northward_app_configuration_quota(),
            southward_retained_state: self.southward_retained_state_quota(),
            southward_configuration: self.southward_configuration_quota().ok(),
            southward_materials: self.southward_materials_quota(),
            ethernet_capture: self.ethernet_capture_quota().ok(),
            control_admission: self.control_admission_quota(),
            native_libraries: self.native_library_quota().ok(),
            engineering_admission: self.engineering_admission_quota().ok(),
            engineering_publication,
            engineering_validator: self.engineering_validator_quota(),
            auth_admission: self.auth_admission_quota(),
            http_ingress: self.http_ingress_quota(),
            quota_management: self.quota_management_usage(),
            login_admission: self.login_admission_quota(),
            session_admission,
            authorization_policy: self.authorization_policy_quota(),
            websocket_admission: self.websocket_admission_quota(),
            websocket_traffic: self.websocket_traffic_quota(),
            web_ui_preparation: self.web_ui_preparation_quota(),
            web_ui_response: self.web_ui_response_quota(),
            web_tls: self.web_tls_quota(),
            web_template_transport: self.web_template_transport_quota(),
            web_template_workbook: self.web_template_workbook_quota(),
            capability_admission: self.capability_admission_quota(),
        }
    }

    fn http_ingress_quota(&self) -> Option<HttpIngressQuotaSnapshot> {
        self.http_ingress.get()?.sample_http_ingress()
    }

    fn quota_management_usage(&self) -> Option<QuotaManagementSnapshot> {
        self.northward_manager.quota_management_usage()
    }

    fn websocket_admission_quota(&self) -> Option<WebSocketAdmissionQuotaSnapshot> {
        Some(self.websocket_admission.get()?.sample_websocket())
    }

    fn websocket_traffic_quota(&self) -> Option<WebSocketTrafficQuotaSnapshot> {
        Some(self.websocket_admission.get()?.sample_websocket_traffic())
    }

    fn web_ui_preparation_quota(&self) -> Option<WebUiPreparationQuotaSnapshot> {
        self.web_ui_preparation.get()?.sample_ui_preparation()
    }

    fn web_ui_response_quota(&self) -> Option<WebUiResponseQuotaSnapshot> {
        self.web_ui_preparation.get()?.sample_ui_response()
    }

    fn web_tls_quota(&self) -> Option<WebTlsQuotaSnapshot> {
        self.web_tls.get()?.sample_tls()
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
            runtime.pending_ingress.host(),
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
            runtimes: QuotaUsage::new(
                QuotaAmount(u64::from(sample.runtime_limits.max_runtimes)),
                sample.active.bound_runtimes.into(),
                sample.active.bound_runtimes.into(),
            ),
            plugin_worker_threads: sample.runtime_limits.worker_threads,
            plugin_max_blocking_threads: sample.runtime_limits.max_blocking_threads,
            refused_runtimes: QuotaAmount(sample.refused_runtimes),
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
                QueueCutover {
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
impl MetricsSource for NGGateway {
    async fn export_prometheus_metrics(&self) -> NGResult<PrometheusTextPayload> {
        self.metrics_hub
            .gather_prometheus_with_quotas(&self.resource_quota_snapshot().await)
    }

    async fn gateway_snapshot(&self) -> GatewayStatusSnapshot {
        let state = self.state.read().await.clone();
        let uptime = self
            .start_time
            .map(|t| Utc::now() - t)
            .unwrap_or(ChronoDuration::zero());

        self.metrics_hub.build_gateway_snapshot(
            state,
            env!("CARGO_PKG_VERSION").to_string(),
            uptime,
        )
    }

    fn has_channel(&self, channel_id: i32) -> bool {
        self.southward_manager.get_channel(channel_id).is_some()
    }

    fn has_app(&self, app_id: i32) -> bool {
        self.northward_manager.has_app(app_id)
    }

    fn channel_snapshot(&self, channel_id: i32) -> Option<ChannelStatsSnapshot> {
        self.southward_manager.get_channel_snapshot(channel_id)
    }

    fn app_incarnation(&self, app_id: i32) -> Option<NonZeroU64> {
        self.northward_manager
            .get_app(app_id)
            .map(|actor| actor.app_instance_id())
    }

    fn admit_apps(&self, apps: &[(i32, NonZeroU64)], commit: &mut dyn FnMut()) -> bool {
        self.northward_manager.admit_app_observations(apps, commit)
    }

    fn app_snapshot(&self, app_id: i32) -> Option<NorthwardAppStatsSnapshot> {
        self.northward_manager.get_app_snapshot(app_id)
    }

    fn device_snapshots(
        &self,
        channel_id: i32,
        max_entries: usize,
    ) -> Option<Vec<DeviceStatsSnapshot>> {
        self.southward_manager
            .get_channel_device_snapshots(channel_id, max_entries)
    }
}

#[async_trait]
impl ChannelRuntimeCmd for NGGateway {
    async fn activate_channel(&self, channel_id: i32, request: ActivateRequest) -> NGResult<()> {
        let revision = u64::from(request.expected_revision);
        match request.recovery {
            ActivationRecovery::Confirm => self.configuration.confirm(channel_id, revision).await,
            ActivationRecovery::Reconnect => {
                self.configuration.reactivate(channel_id, revision).await
            }
        }
    }
}

#[async_trait]
impl DriverRuntimeCmd for NGGateway {
    async fn probe_driver(&self, file_path: &Path) -> NGResult<DriverProbeInfo> {
        self.native_images
            .probe_driver(file_path, SourceType::Custom)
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
                let DriverInstallation {
                    record: driver,
                    identity: expected,
                } = self
                    .driver_artifacts
                    .driver_installation(driver_id, receiving)
                    .await?
                    .ok_or_else(|| {
                        NGError::ConfigurationError("Driver registration does not exist".into())
                    })?;
                self.southward_loader
                    .load_driver_library(
                        Path::new(&driver.path),
                        driver_id,
                        driver.source,
                        &expected,
                    )
                    .await
                    .map_err(|error| match error {
                        DriverError::ResourceExhausted { resource } => {
                            NGError::NativeRuntimeCapacity(resource)
                        }
                        error => receiving
                            .format(format_args!("{error}"))
                            .map(NGError::DriverError)
                            .unwrap_or(NGError::DataAdmission),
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
            let artifact = self.driver_registrations.remove(driver_id, receiving).await?
                .ok_or_else(|| NGError::ConfigurationError("Driver registration does not exist".into()))?;
            // The process image/sink owner outlives every external native trait object.
            self.southward_loader.unregister(driver_id).await;
            fs::remove_file(self.native_images.paths().resolve(artifact.as_str())).await.map_err(|error| {
                match receiving.format(format_args!("Driver registration {driver_id} was removed, but its original artifact could not be removed: {error}")) {
                    Ok(message) => NGError::IoError(IoError::new(error.kind(), message)),
                    Err(_) => NGError::DataAdmission,
                }
            })?;
            Ok(())
        }).await
    }
}

#[async_trait]
impl PluginRuntimeCmd for NGGateway {
    async fn probe_plugin(&self, file_path: &Path) -> NGResult<NorthwardProbeInfo> {
        self.native_images
            .probe_plugin(file_path, SourceType::Custom)
            .await
            .map_err(|error| match error {
                NorthwardError::ConfigurationError { message } => {
                    NGError::ConfigurationError(message)
                }
                error => NGError::DriverError(error.to_string()),
            })
    }

    async fn install_plugin(&self, plugin_id: i32, file_path: &Path) -> NGResult<()> {
        let expected = self
            .plugin_artifacts
            .artifact(plugin_id)
            .await?
            .ok_or_else(|| {
                NGError::ConfigurationError("Northward registration does not exist".into())
            })?;
        self.northward_loader
            .load_library(file_path, plugin_id, &expected)
            .await
            .map_err(|error| match error {
                NorthwardError::ResourceExhausted { resource } => {
                    NGError::NativeRuntimeCapacity(resource)
                }
                error => NGError::DriverError(error.to_string()),
            })?;
        Ok(())
    }

    async fn uninstall_plugin(&self, plugin_id: i32, file_path: &Path) -> NGResult<()> {
        // The catalog writer has atomically checked references and returned this exact artifact path.
        self.northward_loader.unregister(plugin_id).await;
        match fs::remove_file(self.native_images.paths().resolve(file_path)).await {
            Ok(()) => {}
            Err(error) if error.kind() == StdErrorKind::NotFound => {}
            Err(error) => return Err(NGError::IoError(error)),
        }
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
    async fn update_sub(&self, sub: RequestInput<AppSubUpdate>) -> RequestInput<NGResult<()>> {
        self.app_configuration.update_subscription(sub).await
    }

    async fn delete_sub(&self, id: RequestInput<i32>) -> RequestInput<NGResult<()>> {
        self.app_configuration.delete_subscription(id).await
    }
}

impl NGGateway {
    fn northward_event_processor(
        handler: AllocationShared<NorthwardEventHandler>,
        token: CancellationToken,
        events_bus: Arc<NorthwardEventsBus>,
        events_rx: EventsReceiver,
    ) -> impl Future<Output = NGResult<()>> {
        async move {
            info!("Unified northward event processor started");
            events_bus
                .process(events_rx, token, move |envelope| {
                    let handler = handler.clone();
                    async move {
                        Self::handle_northward_event(envelope, &handler).await;
                    }
                })
                .await;

            info!("✅ Northward event processor stopped");
            Ok(())
        }
        .in_current_span()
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
    async fn start_northward_event_processor(self: &Arc<Self>) -> NGResult<()> {
        // Take the global events receiver (can only be done once)
        let mut events_rx_guard = self.northward_events_rx.write().await;
        let events_rx = events_rx_guard.take().ok_or(NGError::InvalidStateError(
            "Northward events processor already started".to_string(),
        ))?;
        let handler = match AllocationShared::try_new(&self.control.coordinator.original, || {
            NorthwardEventHandler {
                northward_manager: Arc::clone(&self.northward_manager),
                control: Arc::clone(&self.control),
                control_history: Arc::clone(&self.control_history),
                metrics: Arc::downgrade(self) as Weak<dyn MetricsSource>,
            }
        }) {
            Ok(handler) => handler,
            Err(error) => {
                *events_rx_guard = Some(events_rx);
                return Err(error.into());
            }
        };
        drop(events_rx_guard);

        let mut slot = self.northward_events_task.lock().await;
        let handle = self.supervised.resident(
            TaskRole::NorthwardIngress,
            StartupStage::GatewayStart,
            || {
                Self::northward_event_processor(
                    handler,
                    self.shutdown_token.clone(),
                    Arc::clone(&self.northward_events_bus),
                    events_rx,
                )
            },
        )?;
        *slot = Some(handle);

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
    /// - `RpcResponseReceived`: Platform RPC response received for observation
    ///
    /// # Arguments
    /// * `envelope` - The admitted event and its originating application.
    /// * `handler` - The original runtime services retained by the processor.
    async fn handle_northward_event(
        envelope: NorthwardEventEnvelope,
        handler: &NorthwardEventHandler,
    ) {
        let NorthwardEventHandler {
            northward_manager,
            control,
            metrics,
            ..
        } = handler;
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
        let delivery = if let Some(record) = envelope.input.broker {
            let (Ok(app), Ok(revision)) = (
                app_id.try_into(),
                source.configuration_revision().try_into(),
            ) else {
                return;
            };
            let issued_at = match &envelope.input.event {
                Ok(NorthwardEvent::CommandReceived(command)) => command.timestamp,
                Ok(NorthwardEvent::WritePoint(request)) => Some(request.timestamp),
                _ => None,
            };
            Some(Arc::new(BrokerDelivery {
                app,
                revision,
                record,
                issued_at,
                limits: control.coordinator.broker_limits(),
            }))
        } else {
            None
        };
        let key = delivery.as_ref().and_then(|_| match &envelope.input.event {
            Ok(NorthwardEvent::CommandReceived(command)) => command.idempotency_key.clone(),
            Ok(NorthwardEvent::WritePoint(request)) => Some(request.idempotency_key.clone()),
            _ => None,
        });
        let control_receipt = IngressAcknowledgement {
            key,
            delivery,
            waiter: envelope.control_receipt,
        };
        let event = match envelope.input.event {
            Ok(event) => event,
            Err(reason) => {
                control_receipt.refuse(&control.coordinator, reason).await;
                return;
            }
        };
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
                        let response = Self::handle_gateway_command(cmd, metrics)
                            .await
                            .with_receiving(input_receiving, None);
                        Self::reply_to_source(&source, NorthwardData::RpcResponse(response)).await;
                    }
                    TargetType::SubDevice => {
                        let original = &control.coordinator.original;
                        let receiving =
                            match NgGatewayRuntimeAllocationShared::try_new(original, || {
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
                        let output_receiving = match source
                            .retain_control_reply(response.retained().clone())
                        {
                            Ok(receiving) => receiving,
                            Err(error) => {
                                warn!(app_id, %error, "Control response data admission rejected");
                                return;
                            }
                        };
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
                Self::handle_write_point(req, &source, handler, received_at, control_receipt).await;
            }

            NorthwardEvent::RpcResponseReceived(response) => {
                info!(
                    app_id = app_id,
                    request_id = %response.request_id,
                    response_has_result = response.result.is_some(),
                    "RPC response received from northward app"
                );
            }
        }
    }

    /// A plugin receives durable protocol state, never an echo of its requested value.
    async fn handle_write_point(
        req: WritePoint,
        source: &Arc<AppActor>,
        handler: &NorthwardEventHandler,
        received_at: Instant,
        control_receipt: IngressAcknowledgement,
    ) {
        let control = &handler.control;
        let original = &control.coordinator.original;
        let receiving = match NgGatewayRuntimeAllocationShared::try_new(original, || {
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
            broker: control_receipt.delivery.as_ref().map(Arc::clone),
            user: None,
            principal: format!("app:{}", source.app_id()),
            scope: "control".into(),
            idempotency_key: req.idempotency_key.clone(),
            timeout_ms: req.timeout_ms,
            expected_configuration_revision: None,
            expected_target: Default::default(),
            received_at,
        };
        let result = match control
            .coordinator
            .timeout(req.timeout_ms)
            .and_then(|timeout| {
                req.point_id
                    .try_into()
                    .map(|id| (timeout, id))
                    .map_err(|_| NGError::ConfigurationError("invalid point identity".into()))
            }) {
            Ok((timeout, point_id)) => {
                let deadline = received_at + timeout;
                control
                    .submit_from_app(
                        ControlRequest::PointWrite {
                            point_id,
                            value: ControlValue::Typed(req.value),
                        },
                        caller,
                        Arc::clone(source),
                        receiving.clone(),
                    )
                    .await
                    .then(|result| async {
                        control_receipt
                            .registered(&control.coordinator, &result)
                            .await;
                        let operation = result?;
                        control
                            .coordinator
                            .wait(operation.operation_id, deadline, &receiving)
                            .await?;
                        // Only historical receipt fields are consumed by this native reply.
                        handler
                            .control_history
                            .read_snapshot(operation.operation_id, &receiving)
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
            Err(error) => {
                control_receipt
                    .refuse(&control.coordinator, Refusal::InvalidControl)
                    .await;
                BackingOwner::new(Err(error), receiving.clone())
            }
        };
        let output_receiving = match source.retain_control_reply(receiving.clone()) {
            Ok(receiving) => receiving,
            Err(error) => {
                warn!(app_id = source.app_id(), %error, "Control response data admission rejected");
                return;
            }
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
                        device_id: operation.device_id.into(),
                        device_name: Self::control_response_label(
                            &operation.target_snapshot.resolution.device_name,
                            &receiving,
                        )?,
                        point_key: match &operation.target_snapshot.resolution.target {
                            ResolvedControlTarget::Point {
                                point_id,
                                point_key,
                                ..
                            } if i32::from(*point_id) == req.point_id => {
                                Self::control_response_label(point_key, &receiving)?
                            }
                            _ => {
                                return Err(NGError::InvalidStateError(
                                    "registered target differs from the original point".into(),
                                ))
                            }
                        },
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
                        output_receiving.clone(),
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
                    output_receiving.clone(),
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
        let bytes = Layout::new::<[usize; 2]>()
            .extend(Layout::array::<u8>(text.len()).map_err(|_| NGError::DataAdmission)?)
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
            let Some(bytes) = Layout::new::<[usize; 2]>()
                .extend(Layout::new::<NorthwardData>())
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

    async fn handle_gateway_command(
        cmd: Command,
        metrics: &Weak<dyn MetricsSource>,
    ) -> ClientRpcResponse {
        if cmd.key != "get_status" {
            return ClientRpcResponse::error(
                cmd.correlation_id,
                cmd.target_type,
                0,
                cmd.device_name,
                "Command not found".to_string(),
            );
        }

        let result = match metrics.upgrade() {
            Some(metrics) => {
                serde_json::to_value(&metrics.gateway_snapshot().await).map_err(|error| {
                    NGError::from(format!(
                        "Failed to serialize gateway status snapshot to JSON: {error}"
                    ))
                })
            }
            None => Err(NGError::ServiceUnavailable),
        };
        match result {
            Ok(value) => ClientRpcResponse::success(
                cmd.correlation_id,
                cmd.target_type,
                0,
                cmd.device_name,
                value,
            ),
            Err(error) => ClientRpcResponse::error(
                cmd.correlation_id,
                cmd.target_type,
                0,
                cmd.device_name,
                error.to_string(),
            ),
        }
    }

    async fn handle_subdevice_commands(
        mut cmd: Command,
        control: &Arc<ControlRuntime>,
        source: &Arc<AppActor>,
        received_at: Instant,
        receiving: NgGatewayRuntimeAllocationShared<DataLease>,
        control_receipt: IngressAcknowledgement,
    ) -> BackingOwner<NGResult<ClientRpcResponse>, NgGatewayRuntimeAllocationShared<DataLease>>
    {
        let Some(idempotency_key) = cmd.idempotency_key.take() else {
            control_receipt
                .refuse(&control.coordinator, Refusal::MissingBusinessKey)
                .await;
            return BackingOwner::new(Ok(ClientRpcResponse::error(cmd.correlation_id,cmd.target_type,cmd.device_id.unwrap_or_default(),cmd.device_name,
                "A stable business idempotencyKey is required for device controls; correlation identifiers are not execution identities".into())), receiving);
        };
        let caller = ControlCaller {
            broker: control_receipt.delivery.as_ref().map(Arc::clone),
            user: None,
            principal: format!("app:{}", source.app_id()),
            scope: "control".into(),
            idempotency_key,
            timeout_ms: cmd.timeout_ms,
            expected_configuration_revision: None,
            expected_target: Default::default(),
            received_at,
        };
        let Ok(device_id) = cmd.device_id.map(TryInto::try_into).transpose() else {
            control_receipt
                .refuse(&control.coordinator, Refusal::InvalidControl)
                .await;
            return BackingOwner::new(
                Ok(ClientRpcResponse::error(
                    cmd.correlation_id,
                    cmd.target_type,
                    cmd.device_id.unwrap_or_default(),
                    cmd.device_name,
                    "Invalid device identity".into(),
                )),
                receiving,
            );
        };
        let request = if cmd.key == POINT_WRITE_RPC_METHOD {
            let Some(device_name) = cmd.device_name.clone() else {
                control_receipt
                    .refuse(&control.coordinator, Refusal::InvalidControl)
                    .await;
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
                        control_receipt
                            .refuse(&control.coordinator, Refusal::InvalidControl)
                            .await;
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
                    Value::Bool(_) | Value::Number(_) | Value::String(_)
                )
            {
                control_receipt
                    .refuse(&control.coordinator, Refusal::InvalidControl)
                    .await;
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
                device_id,
                device_name,
                point_key: point.point_key,
                value: ControlValue::Json(point.value),
            }
        } else {
            ControlRequest::DeviceAction {
                device_id,
                device_name: cmd.device_name.clone(),
                command: cmd.key,
                params: cmd.params,
            }
        };
        let formatting = receiving.clone();
        let admitted = control
            .submit_from_app(request, caller, Arc::clone(source), receiving)
            .await;
        control_receipt
            .registered(&control.coordinator, &admitted)
            .await;
        admitted.map(|result| {
            Ok(match result {
                Ok(operation) => ClientRpcResponse::success(
                    cmd.correlation_id,
                    cmd.target_type,
                    operation.device_id.into(),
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
                    formatting
                        .format(format_args!("{error}"))
                        .map_err(|_| NGError::DataAdmission)?,
                ),
            })
        })
    }

    async fn is_running(&self) -> bool {
        matches!(*self.state.read().await, GatewayState::Running)
    }
}

#[cfg(test)]
#[path = "../../tests/unit/northward/gateway_command.rs"]
mod gateway_command_cases;

/// One retained absolute deadline and fixed evidence slots; no growing error list.
#[derive(Default)]
struct GatewayRetirement {
    deadline: Option<TimeInstant>,
    failures: [Option<Arc<ShutdownStageFailure>>; 14],
}

/// A cancelled caller leaves each component's real handles owned by that component.
async fn retire_gateway_stage(
    retained: &mut Option<Arc<ShutdownStageFailure>>,
    component: ShutdownComponent,
    deadline: TimeInstant,
    future: impl Future<Output = NGResult<()>>,
) {
    let failure = match timeout_at(deadline, future).await {
        Ok(Ok(())) if TimeInstant::now() < deadline => None,
        Ok(Err(cause)) => Some(ShutdownStageFailure::Failed { component, cause }),
        Ok(Ok(())) | Err(_) => Some(ShutdownStageFailure::Deadline {
            component,
            deadline,
        }),
    };
    match (retained.as_ref(), failure) {
        (None, Some(failure)) => *retained = Some(Arc::new(failure)),
        (Some(original), Some(ShutdownStageFailure::Failed { cause, .. }))
            if matches!(original.as_ref(), ShutdownStageFailure::Deadline { .. }) =>
        {
            *retained = Some(Arc::new(ShutdownStageFailure::Retirement {
                primary: Arc::clone(original),
                retirement: cause,
            }));
        }
        _ => {}
    }
}
