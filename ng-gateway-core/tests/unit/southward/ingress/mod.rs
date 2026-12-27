use super::{sample_bytes, ChannelSampleIngress, CommitPause};
use crate::{
    capability::InstalledDefinitions,
    collection::plan::ChannelCollectionPlanner,
    southward::{
        bus::SouthwardDataBus,
        index::PointEntry,
        loader::SouthwardRegistration,
        native_driver::RuntimeDriver,
        native_models::RuntimeChannelView,
        observations::ObservationEvent,
        observer::SouthwardChannelObserverFactory,
        state::{
            slots::{ChannelActivationInput, DeviceActivationInput},
            ChannelStateStore,
        },
        topology::ChannelActivationState,
        ChannelInstance, DeviceInstance, NGSouthwardManager,
    },
};
use async_trait::async_trait;
use bytes::Bytes;
use chrono::{DateTime, Duration as ChronoDuration, Utc};
use dashmap::DashMap;
use futures::executor::block_on;
use ng_gateway_common::metrics::{southward::devices::PreparedDeviceMetrics, NGMetricsHub};
use ng_gateway_domain::{
    domain::{
        action::Parameter, driver::DriverArtifactIdentity, resource_quota::QuotaPolicyWitness,
    },
    enums::common::{OsArch, OsType},
    error::NGError,
    ports::{
        observation::{DeviceObservation, ObservationBinding, RuntimeObservationPort},
        topology::{ChannelInput, ChannelTopologyInput},
    },
    settings::{Southward, SouthwardRetainedStateLimits},
};
use ng_gateway_models::{
    collection::{CollectionPlanCacheKey, SessionCapabilities},
    control::binding::{ControlBinding, PhysicalAuthorityId},
    key::SnapshotScope,
    sample::{
        time::{ProtocolTimeKind, ProtocolTimestamp, SourceTimeStatus},
        Freshness, PointSample, QualityValidity, SampleOrigin, SourceQuality,
    },
    value::{binary::BinaryValue, data_type::DataType, NGValue},
};
use ng_gateway_native::{
    budget::HostBudgetProvider, sample_batch::SampleBatchProvider,
    sample_generation::SampleGenerationProvider,
};
use ng_gateway_runtime::{admission::ByteBudget, allocation::Shared};
use ng_gateway_sdk::{
    admission::ByteBudget as AdmissionByteBudget,
    allocation::{PreparedShared, Shared as AllocationShared},
    collection::{
        compiled::CompiledProtocolPlan,
        output::CollectionOutput,
        plan::{CollectionPlan, CollectionPointSpec},
        CollectionContext, CollectionIdentity, CollectionOutcome,
    },
    control::{ControlBindingRequest, ControlContext, ControlOutcome},
    engineering,
    error::{DriverError, DriverResult},
    ffi::{
        abi::{
            NG_STATUS_RESOURCE_RETIRED, NG_STATUS_SAMPLE_CAPACITY, NG_STATUS_SAMPLE_UNAVAILABLE,
        },
        sample_batch::NativeSampleBatch,
        sample_generation::NativeSampleGeneration,
        sample_ingress::NativeSampleIngress,
        sample_work::NativeSampleWorkFactory,
    },
    ingress::{
        IngressError, IngressGeneration, IngressReceipt, IngressWork, PointPatch, SampleIngress,
        SourceTimeUpdate, SourceTimestamp,
    },
    northward::{
        model::{AttributeData, PointMeta, TelemetryData},
        NorthwardData,
    },
    revocation, sdk,
    southward::{
        model::{
            ActionModel, ChannelModel, ConnectionPolicy, DeviceModel, Parameter as ModelParameter,
            PointModel, SouthwardInitContext,
        },
        types::{AccessMode, CollectionType, DataPointType, DeviceState, ReportType, Status},
        CollectItem, Driver, DriverConfig, DriverFactory, RuntimeAction, RuntimeChannel,
        RuntimeDelta, RuntimeDevice, RuntimeParameter, RuntimePoint,
    },
    supervision::{
        observer::{Observer, ObserverFactory, SouthwardObserverLabels},
        state::{ConnectionState, Phase},
    },
    transform::Transform,
};
use serde_json::{Error as JsonError, Value};
use std::{
    collections::HashMap,
    error::Error,
    iter, mem, slice,
    sync::{
        atomic::{AtomicUsize, Ordering},
        mpsc::{self, RecvTimeoutError},
        Arc,
    },
    thread,
    time::{Duration, Instant},
};
use watch::Receiver;

#[path = "native_driver/mod.rs"]
pub(crate) mod native_driver;
use tokio::{
    runtime::{Builder, Handle, Runtime},
    sync::watch,
    time::{self, Instant as TimeInstant},
};
use tokio_util::sync::CancellationToken;

#[path = "goose.rs"]
pub(crate) mod goose;

#[path = "collection_publication.rs"]
mod collection_publication;

#[derive(Debug)]
struct Channel {
    policy: ConnectionPolicy,
    status: Status,
}
impl Default for Channel {
    fn default() -> Self {
        Self {
            policy: ConnectionPolicy::default(),
            status: Status::Enabled,
        }
    }
}
impl DriverConfig for Channel {}
impl RuntimeChannel for Channel {
    fn id(&self) -> i32 {
        1
    }
    fn name(&self) -> &str {
        "channel"
    }
    fn driver_id(&self) -> i32 {
        1
    }
    fn collection_type(&self) -> CollectionType {
        CollectionType::Report
    }
    fn report_type(&self) -> ReportType {
        ReportType::Change
    }
    fn period(&self) -> Option<u32> {
        None
    }
    fn status(&self) -> Status {
        self.status
    }
    fn connection_policy(&self) -> &ConnectionPolicy {
        &self.policy
    }
    fn config(&self) -> &dyn DriverConfig {
        self
    }
}
#[derive(Debug)]
struct Device {
    id: i32,
    name: String,
}
impl RuntimeDevice for Device {
    fn id(&self) -> i32 {
        self.id
    }
    fn device_name(&self) -> &str {
        &self.name
    }
    fn device_type(&self) -> &str {
        "test"
    }
    fn channel_id(&self) -> i32 {
        1
    }
    fn status(&self) -> Status {
        Status::Enabled
    }
}
#[derive(Debug)]
struct Point {
    address: u16,
    id: i32,
    device_id: i32,
    key: String,
    kind: DataType,
    point_type: DataPointType,
    scope: SnapshotScope,
    transform: Transform,
    minimum: Option<f64>,
    maximum: Option<f64>,
}
impl RuntimePoint for Point {
    fn id(&self) -> i32 {
        self.id
    }
    fn device_id(&self) -> i32 {
        self.device_id
    }
    fn name(&self) -> &str {
        &self.key
    }
    fn key(&self) -> &str {
        &self.key
    }
    fn r#type(&self) -> DataPointType {
        self.point_type
    }
    fn snapshot_scope(&self) -> SnapshotScope {
        self.scope
    }
    fn data_type(&self) -> DataType {
        self.kind
    }
    fn access_mode(&self) -> AccessMode {
        AccessMode::Read
    }
    fn unit(&self) -> Option<&str> {
        None
    }
    fn min_value(&self) -> Option<f64> {
        self.minimum
    }
    fn max_value(&self) -> Option<f64> {
        self.maximum
    }
    fn transform(&self) -> &Transform {
        &self.transform
    }
}
#[derive(Default)]
struct TestDriver {
    stops: Arc<AtomicUsize>,
    fail_stops: Arc<AtomicUsize>,
    stop_delay_ms: Arc<AtomicUsize>,
}
#[async_trait]
impl Driver for TestDriver {
    fn resolve_control_binding(
        &self,
        _: PhysicalAuthorityId,
        _: ControlBindingRequest<'_>,
    ) -> DriverResult<ControlBinding> {
        Err(DriverError::ConfigurationError(
            "ingress fixture does not resolve controls".into(),
        ))
    }
    async fn start(&self) -> DriverResult<()> {
        Ok(())
    }
    async fn stop(&self) -> DriverResult<()> {
        self.stops.fetch_add(1, Ordering::AcqRel);
        let delay = self.stop_delay_ms.load(Ordering::Acquire);
        if delay > 0 {
            time::sleep(Duration::from_millis(u64::try_from(delay).map_err(
                |_| DriverError::ConfigurationError("fixture delay overflow".into()),
            )?))
            .await;
        }
        if self
            .fail_stops
            .try_update(Ordering::AcqRel, Ordering::Acquire, |remaining| {
                remaining.checked_sub(1)
            })
            .is_ok()
        {
            return Err(DriverError::ShutdownIncomplete {
                reason: "fixture cleanup still owns a task".into(),
            });
        }
        Ok(())
    }
    fn session_capabilities(
        &self,
        _: IngressGeneration,
    ) -> DriverResult<Option<SessionCapabilities>> {
        Ok(Some(SessionCapabilities::static_default()))
    }
    fn compile_collection_plan(
        &self,
        _: IngressGeneration,
        _: &[CollectItem],
        _: &Arc<CollectionPlan>,
        _: CollectionPlanCacheKey,
        _: &AdmissionByteBudget,
    ) -> DriverResult<Arc<dyn CompiledProtocolPlan>> {
        Err(DriverError::ExecutionError(
            "fixture does not collect".into(),
        ))
    }
    async fn execute_compiled_plan(
        &self,
        _: &Arc<dyn CompiledProtocolPlan>,
        context: CollectionContext,
    ) -> DriverResult<CollectionOutcome> {
        context
            .run(async {
                Err(DriverError::ExecutionError(
                    "fixture does not collect".into(),
                ))
            })
            .await
    }
    async fn execute_action(
        &self,
        _: Arc<dyn RuntimeDevice>,
        _: Arc<dyn RuntimeAction>,
        _: Vec<(Arc<dyn RuntimeParameter>, NGValue)>,
        _: ControlContext,
    ) -> DriverResult<ControlOutcome> {
        Err(DriverError::ExecutionError(
            "fixture does not control".into(),
        ))
    }
    async fn write_point(
        &self,
        _: Arc<dyn RuntimeDevice>,
        _: Arc<dyn RuntimePoint>,
        _: &NGValue,
        _: ControlContext,
    ) -> DriverResult<ControlOutcome> {
        Err(DriverError::ExecutionError("fixture does not write".into()))
    }
    fn subscribe_connection_state(&self) -> Receiver<Arc<ConnectionState>> {
        watch::channel(ConnectionState::arc_now(Phase::Disconnected, 0)).1
    }
}
struct TestFactory {
    creations: Arc<AtomicUsize>,
    stops: Arc<AtomicUsize>,
    fail_stops: Arc<AtomicUsize>,
    stop_delay_ms: Arc<AtomicUsize>,
}
#[async_trait]
impl DriverFactory for TestFactory {
    async fn create_driver(
        &self,
        context: SouthwardInitContext,
    ) -> DriverResult<AllocationShared<dyn Driver>> {
        let output_storage =
            PreparedShared::try_new(&context.allocation_budget).map_err(|error| {
                DriverError::ExecutionError(format!(
                    "fixture driver output admission refused: {error}"
                ))
            })?;

        self.creations.fetch_add(1, Ordering::AcqRel);
        Ok(output_storage
            .initialize(TestDriver {
                stops: Arc::clone(&self.stops),
                fail_stops: Arc::clone(&self.fail_stops),
                stop_delay_ms: Arc::clone(&self.stop_delay_ms),
            })
            .map_err(|error| {
                DriverError::ExecutionError(format!("driver output initialization failed: {error}"))
            })?
            .map(|value| value as &dyn Driver))
    }
    fn convert_runtime_channel(
        &self,
        model: ChannelModel,
    ) -> DriverResult<Arc<dyn RuntimeChannel>> {
        Ok(Arc::new(Channel {
            policy: model.connection_policy,
            status: model.status,
        }))
    }
    fn convert_runtime_device(&self, model: DeviceModel) -> DriverResult<Arc<dyn RuntimeDevice>> {
        Ok(Arc::new(Device {
            id: model.id,
            name: model.device_name,
        }))
    }
    fn convert_runtime_point(&self, model: PointModel) -> DriverResult<Arc<dyn RuntimePoint>> {
        let address = model
            .driver_config
            .get("address")
            .and_then(|value| value.as_u64())
            .and_then(|value| u16::try_from(value).ok())
            .ok_or_else(|| DriverError::ConfigurationError("missing test address".into()))?;
        Ok(Arc::new(Point {
            address,
            id: model.id,
            device_id: model.device_id,
            key: model.key,
            kind: model.data_type,
            point_type: model.r#type,
            scope: match model.r#type {
                DataPointType::Telemetry => SnapshotScope::Telemetry,
                DataPointType::Attribute => SnapshotScope::ClientAttribute,
            },
            transform: model.transform,
            minimum: model.min_value,
            maximum: model.max_value,
        }))
    }
    fn convert_runtime_action(&self, model: ActionModel) -> DriverResult<Arc<dyn RuntimeAction>> {
        if model.command != "bounds-fixture" {
            return Err(DriverError::ConfigurationError(
                "fixture does not define this action".into(),
            ));
        }
        let mut model = model;
        let inputs = mem::take(&mut model.inputs)
            .into_iter()
            .map(|model| Arc::new(BoundsParameter { model }) as Arc<dyn RuntimeParameter>)
            .collect();
        Ok(Arc::new(BoundsAction { model, inputs }))
    }
}

/// Metadata-only fixtures exercise the same preparation path as a driver conversion.
#[derive(Debug)]
struct BoundsAction {
    model: ActionModel,
    inputs: Vec<Arc<dyn RuntimeParameter>>,
}
impl RuntimeAction for BoundsAction {
    fn target(&self) -> &ng_gateway_models::control::method::ActionTarget {
        &ng_gateway_models::control::method::ActionTarget::Parameters
    }

    fn id(&self) -> i32 {
        self.model.id
    }
    fn device_id(&self) -> i32 {
        self.model.device_id
    }
    fn name(&self) -> &str {
        &self.model.name
    }
    fn command(&self) -> &str {
        &self.model.command
    }
    fn input_parameters(&self) -> &[Arc<dyn RuntimeParameter>] {
        &self.inputs
    }
}
#[derive(Debug)]
struct BoundsParameter {
    model: ModelParameter,
}
impl RuntimeParameter for BoundsParameter {
    fn name(&self) -> &str {
        &self.model.name
    }
    fn key(&self) -> &str {
        &self.model.key
    }
    fn data_type(&self) -> DataType {
        self.model.data_type
    }
    fn required(&self) -> bool {
        self.model.required
    }
    fn default_value(&self) -> Option<&Value> {
        self.model.default_value.as_ref()
    }
    fn min_value(&self) -> Option<f64> {
        self.model.min_value
    }
    fn max_value(&self) -> Option<f64> {
        self.model.max_value
    }
    fn transform(&self) -> &Transform {
        &self.model.transform
    }
}

struct Fixture {
    pending_root_bytes: usize,
    metric_bytes: AtomicUsize,
    factory_calls: Arc<AtomicUsize>,
    factory_stops: Arc<AtomicUsize>,
    factory_fail_stops: Arc<AtomicUsize>,
    factory_stop_delay_ms: Arc<AtomicUsize>,
    manager: NGSouthwardManager,
    ingress: Arc<ChannelSampleIngress>,
    observer: Arc<dyn Observer>,
    bus: Arc<SouthwardDataBus>,
    _runtime: Option<Runtime>,
}

impl Fixture {
    /// Prepare one real retained fixture driver whose cleanup outlives a connection budget.
    async fn prepare_process_stop_owner(
        &self,
        connect_timeout_ms: u64,
        delay_ms: usize,
        installed: bool,
    ) -> Result<(), Box<dyn Error>> {
        self.manager.revoke_channel_ingress(1)?;
        self.manager.stop_revoked_channel(1).await?;
        let (mut channel, topology) = desired_topology(9, Status::Disabled);
        channel.connection_policy = ConnectionPolicy {
            connect_timeout_ms,
            ..ConnectionPolicy::default()
        };
        let validated = self
            .manager
            .validate_staged_topology(topology_input(&channel, &topology))?;
        let prepared = self
            .manager
            .prepare_channel_activation(validated, 2, &self.bus)
            .await?;
        if installed {
            self.manager
                .install_channel_activations(
                    self.manager
                        .validate_install_batch(vec![prepared])
                        .map_err(|rejected| rejected.error)?,
                )
                .map_err(|rejected| rejected.error)?;
        } else {
            drop(prepared);
        }
        self.factory_stop_delay_ms
            .store(delay_ms, Ordering::Release);
        Ok(())
    }
}

/// A short connection budget cannot replace the original process retirement deadline.
#[tokio::test]
async fn process_shutdown_uses_original_deadline_for_installed_and_quarantined_owners(
) -> Result<(), Box<dyn Error>> {
    for installed in [true, false] {
        let fixture = Fixture::new(DataType::Int32, Southward::default())?;
        fixture.prepare_process_stop_owner(1, 30, installed).await?;
        let deadline = TimeInstant::now() + Duration::from_millis(500);
        fixture.manager.shutdown(deadline).await?;
        assert_eq!(fixture.factory_stops.load(Ordering::Acquire), 1);
        assert!(fixture.manager.runtime.candidates.is_empty());
        assert!(fixture.manager.get_channel(1).is_none());
    }
    Ok(())
}

/// A long connection budget cannot extend a caller's shorter retirement deadline.
#[tokio::test]
async fn process_shutdown_deadline_expiry_retains_the_actual_unclosed_owner(
) -> Result<(), Box<dyn Error>> {
    for installed in [true, false] {
        let fixture = Fixture::new(DataType::Int32, Southward::default())?;
        fixture
            .prepare_process_stop_owner(1000, 100, installed)
            .await?;
        let old = fixture
            .manager
            .get_channel(1)
            .map(|channel| channel.clone());
        let deadline = TimeInstant::now() + Duration::from_millis(5);
        assert!(matches!(
            fixture.manager.shutdown(deadline).await,
            Err(NGError::ShutdownError(_))
        ));
        if installed {
            let old = old.ok_or("installed owner missing")?;
            assert!(fixture
                .manager
                .get_channel(1)
                .is_some_and(|current| old.driver.same_instance(&current.driver)));
            assert!(!old.ingress.shutdown_confirmed()?);
        } else {
            assert_eq!(fixture.manager.runtime.candidates.len(), 1);
        }
        // Independent fixture cleanup confirms the retained owner; it does not turn the failed wait into success.
        fixture.factory_stop_delay_ms.store(0, Ordering::Release);
        fixture
            .manager
            .shutdown(TimeInstant::now() + Duration::from_millis(500))
            .await?;
        assert!(fixture.manager.runtime.candidates.is_empty());
        assert!(fixture.manager.get_channel(1).is_none());
    }
    Ok(())
}

impl Fixture {
    fn new(kind: DataType, config: Southward) -> Result<Self, Box<dyn Error>> {
        let metrics = Arc::new(NGMetricsHub::new()?);
        let (host_runtime, owned_runtime) = match Handle::try_current() {
            Ok(runtime) => (runtime, None),
            Err(_) => {
                let runtime = Builder::new_current_thread().enable_all().build()?;
                (runtime.handle().clone(), Some(runtime))
            }
        };
        let manager = NGSouthwardManager::new(
            Arc::new(DashMap::new()),
            Arc::clone(&metrics),
            Arc::new(config),
            Arc::new(revocation::Unavailable),
            Arc::new(engineering::Unavailable),
            {
                let root = ByteBudget::control_bytes().expect("test root layout");
                ByteBudget::try_new(
                    root.checked_add(256 * 1024 * 1024)
                        .expect("test quota total"),
                )
                .expect("test budget admission")
            }
            .into(),
            host_runtime,
        )?;
        let bus = Arc::new(SouthwardDataBus::default());
        let prom = metrics.register_southward_channel_metrics(1, Arc::from("test"))?;
        let pending_root_bytes = manager.runtime.pending_ingress.host().used_bytes();
        let metric_plan = PreparedDeviceMetrics::new(
            iter::once(10),
            manager.runtime.pending_ingress.host().clone(),
        )?;
        let metric_bytes = metric_plan.retained_bytes();
        prom.install_devices(metric_plan);
        let ingress =
            ChannelSampleIngress::new(&manager.runtime, Arc::clone(&bus), Arc::clone(&prom), 1)?;
        let original_driver_budget = HostBudgetProvider::retained_sdk(&manager.allocation_budget)?;
        let driver: AllocationShared<dyn Driver> =
            AllocationShared::try_new(&original_driver_budget, TestDriver::default)
                .map_err(|error| {
                    NGError::Error(format!("fixture driver output admission refused: {error}"))
                })?
                .map(|value| value as &dyn Driver);
        let factory_calls = Arc::new(AtomicUsize::new(0));
        let factory_stops = Arc::new(AtomicUsize::new(0));
        let factory_fail_stops = Arc::new(AtomicUsize::new(0));
        let factory_stop_delay_ms = Arc::new(AtomicUsize::new(0));
        let factory: Shared<dyn DriverFactory> =
            Shared::try_new(&manager.allocation_budget, || TestFactory {
                creations: Arc::clone(&factory_calls),
                stops: Arc::clone(&factory_stops),
                fail_stops: Arc::clone(&factory_fail_stops),
                stop_delay_ms: Arc::clone(&factory_stop_delay_ms),
            })
            .map_err(|error| NGError::Error(format!("fixture factory admission refused: {error}")))?
            .map(|value| value as &dyn DriverFactory);
        let artifact = DriverArtifactIdentity {
            checksum: "a".repeat(64),
            driver_type: "fixture".into(),
            version: "1.0.0".into(),
            boot_contract: sdk::SDK_BOOT_CONTRACT.into(),
            sdk_version: sdk::SDK_VERSION.into(),
            os_type: OsType::Mac,
            os_arch: OsArch::X86_64,
            size: 1,
        };
        let registration = SouthwardRegistration::fixture(factory.clone(), artifact);
        manager
            .southward_registry
            .insert(1, Arc::clone(&registration));
        manager.runtime.index.channels.insert(
            1,
            ChannelInstance {
                configuration_revision: 1,
                ingress: Arc::clone(&ingress),
                collection_planner: Arc::new(ChannelCollectionPlanner::new()),
                driver: RuntimeDriver::fixture(driver.clone()),
                definitions: InstalledDefinitions::Linked(factory.capabilities()),
                boot_certificate: None,
                registration,
                config: RuntimeChannelView::from_linked(Arc::new(Channel::default())),
                state: ConnectionState::arc_now(Phase::Disconnected, 0),
                status: Status::Enabled,
                prom: Arc::clone(&prom),
                driver_label: Arc::from("test"),
                created_at: Utc::now(),
                last_activity: Utc::now(),
            },
        );
        manager.runtime.index.devices.insert(
            10,
            DeviceInstance {
                config: Arc::new(Device {
                    id: 10,
                    name: "device".into(),
                }),
                state: DeviceState::Inactive,
                status: Status::Enabled,
                driver: RuntimeDriver::fixture(driver),
                last_collection: None,
                last_data_change: None,
                created_at: Utc::now(),
            },
        );
        manager
            .runtime
            .index
            .channel_devices
            .insert(1, Arc::from([10]));
        let mut points = Vec::<Arc<dyn RuntimePoint>>::new();
        for id in [7, 8] {
            let key = format!("point-{id}");
            let point: Arc<dyn RuntimePoint> = Arc::new(Point {
                address: 1,
                id,
                device_id: 10,
                key: key.clone(),
                kind,
                point_type: DataPointType::Telemetry,
                scope: SnapshotScope::Telemetry,
                transform: Transform::default(),
                minimum: None,
                maximum: None,
            });
            let meta = Arc::new(PointMeta {
                point_id: id,
                channel_id: 1,
                channel_name: "channel".into(),
                device_id: 10,
                device_name: "device".into(),
                point_name: key.as_str().into(),
                point_key: key.as_str().into(),
                data_type: kind,
                point_type: DataPointType::Telemetry,
                access_mode: AccessMode::Read,
                unit: None,
                min_value: None,
                max_value: None,
                transform: Transform::default(),
                description: None,
            });
            manager
                .runtime
                .index
                .point_entries_by_id
                .insert(id, Arc::new(PointEntry::new(Arc::clone(&point), meta)));
            points.push(point);
        }
        manager.runtime.index.set_device_points(10, points);
        let observer = SouthwardChannelObserverFactory::new(1, prom, metrics, Arc::clone(&ingress))
            .create_southward(SouthwardObserverLabels {
                channel_id: 1,
                driver_kind: Arc::from("test"),
            });
        let fixture = Self {
            pending_root_bytes,
            metric_bytes: AtomicUsize::new(metric_bytes),
            factory_calls,
            factory_stops,
            factory_fail_stops,
            factory_stop_delay_ms,
            manager,
            ingress,
            observer,
            bus,
            _runtime: owned_runtime,
        };
        fixture.sync_state_store()?;
        fixture.phase(Phase::Connecting);
        Ok(fixture)
    }

    /// Synchronize channel 1's dense slot directory, dirty queue, and state store with index entries.
    fn sync_state_store(&self) -> Result<(), Box<dyn Error>> {
        let runtime = &self.manager.runtime;
        let device_ids = runtime
            .index
            .channel_devices
            .get(&1)
            .map(|ids| ids.to_vec())
            .unwrap_or_default();
        let mut owned_devices = Vec::with_capacity(device_ids.len());
        let mut owned_points = Vec::with_capacity(device_ids.len());
        for device_id in device_ids {
            let device = runtime
                .index
                .devices
                .get(&device_id)
                .map(|d| Arc::clone(&d.config))
                .ok_or("missing fixture device")?;
            let points = runtime
                .index
                .device_points_slice(device_id)
                .map(|slice| slice.to_vec())
                .unwrap_or_default();
            owned_devices.push(device);
            owned_points.push(points);
        }
        let activation_devices: Vec<DeviceActivationInput<'_>> = owned_devices
            .iter()
            .zip(owned_points.iter())
            .map(|(device, points)| DeviceActivationInput {
                device: device.as_ref(),
                points: points.as_slice(),
            })
            .collect();
        let mut outcome = runtime.slot_directory.activate_channels_atomic(
            vec![ChannelActivationInput {
                channel_id: 1,
                channel_name: "channel",
                report_type: ReportType::Change,
                devices: activation_devices,
            }],
            |_, topology| {
                ChannelStateStore::try_new(
                    Arc::clone(topology),
                    runtime.retained_memory.clone(),
                    Arc::clone(&runtime.dirty_queue),
                    Arc::clone(&runtime.ingress_bytes),
                    Arc::clone(self.ingress.retained_budget()),
                )
                .map(Arc::new)
                .map_err(Box::<dyn Error>::from)
            },
        )?;
        let (topology, store) = outcome.outcomes.pop().ok_or("missing channel activation")?;
        runtime.dirty_queue.activate_channel(
            &topology,
            &outcome.retired_devices,
            outcome.device_slot_capacity,
        );
        self.ingress.bind_state_store(store);
        Ok(())
    }

    /// Clear retained state for channel 1 and release its logical retained-state charge.
    fn clear_retained_state(&self) -> Result<(), Box<dyn Error>> {
        self.ingress.require_state_store()?.clear_state()?;
        Ok(())
    }

    /// Build a two-point coverage plan for device 10 using live dense slot keys.
    fn coverage(&self, budget: AdmissionByteBudget) -> DriverResult<Arc<CollectionPlan>> {
        let store = self
            .ingress
            .require_state_store()
            .map_err(|_| DriverError::ServiceUnavailable)?;
        let version = store.load_full();
        let meta_7 = version
            .topology
            .point_by_id(7)
            .ok_or_else(|| DriverError::ConfigurationError("missing point 7 slot".into()))?;
        let meta_8 = version
            .topology
            .point_by_id(8)
            .ok_or_else(|| DriverError::ConfigurationError("missing point 8 slot".into()))?;
        CollectionPlan::new(
            [
                CollectionPointSpec {
                    device_id: 10,
                    point_id: 7,
                    key: meta_7.key,
                    scope: meta_7.fixed_scope(),
                    point_key: "point-7",
                    kind: DataPointType::Telemetry,
                },
                CollectionPointSpec {
                    device_id: 10,
                    point_id: 8,
                    key: meta_8.key,
                    scope: meta_8.fixed_scope(),
                    point_key: "point-8",
                    kind: DataPointType::Telemetry,
                },
            ]
            .into_iter(),
            budget,
        )
    }
    /// Expected idle storage includes the live root and configured metric owners.
    fn retained_baseline_bytes(&self) -> usize {
        self.pending_root_bytes + self.metric_bytes.load(Ordering::Relaxed)
    }

    fn phase(&self, phase: Phase) {
        self.observer.on_state(&ConnectionState::arc_now(phase, 0));
    }
    fn accept(&self, samples: Vec<PointSample>) -> Result<(), IngressError> {
        self.ingress
            .accept(self.ingress.generation()?, &payload(samples))
            .map(|_| ())
    }
    fn register_second_device(&self) -> Result<(), Box<dyn Error>> {
        let driver = self
            .manager
            .runtime
            .index
            .channels
            .get(&1)
            .ok_or("missing channel")?
            .driver
            .clone();
        self.manager.runtime.index.devices.insert(
            11,
            DeviceInstance {
                config: Arc::new(Device {
                    id: 11,
                    name: "other".into(),
                }),
                state: DeviceState::Inactive,
                status: Status::Enabled,
                driver,
                last_collection: None,
                last_data_change: None,
                created_at: Utc::now(),
            },
        );
        self.manager
            .runtime
            .index
            .channel_devices
            .insert(1, Arc::from([10, 11]));
        let point: Arc<dyn RuntimePoint> = Arc::new(Point {
            address: 2,
            id: 9,
            device_id: 11,
            key: "point-9".into(),
            kind: DataType::Int32,
            point_type: DataPointType::Telemetry,
            scope: SnapshotScope::Telemetry,
            transform: Transform::default(),
            minimum: None,
            maximum: None,
        });
        let meta = Arc::new(PointMeta {
            point_id: 9,
            channel_id: 1,
            channel_name: "channel".into(),
            device_id: 11,
            device_name: "other".into(),
            point_name: "point-9".into(),
            point_key: "point-9".into(),
            data_type: DataType::Int32,
            point_type: DataPointType::Telemetry,
            access_mode: AccessMode::Read,
            unit: None,
            min_value: None,
            max_value: None,
            transform: Transform::default(),
            description: None,
        });
        self.manager
            .runtime
            .index
            .point_entries_by_id
            .insert(9, Arc::new(PointEntry::new(Arc::clone(&point), meta)));
        self.manager
            .runtime
            .index
            .set_device_points(11, vec![point]);
        let metric_plan = PreparedDeviceMetrics::new(
            [10, 11].into_iter(),
            self.manager.runtime.pending_ingress.host().clone(),
        )?;
        self.metric_bytes
            .store(metric_plan.retained_bytes(), Ordering::Relaxed);
        self.ingress.prom.install_devices(metric_plan);
        self.sync_state_store()?;
        Ok(())
    }
}
#[test]
fn native_source_retirement_keeps_the_next_generation_current() -> Result<(), Box<dyn Error>> {
    let fixture = Fixture::new(DataType::Int32, Southward::default())?;
    let original = &fixture.manager.allocation_budget;
    let provider = SampleGenerationProvider::new(
        original,
        Arc::<ChannelSampleIngress>::clone(&fixture.ingress),
    )?;
    // SAFETY: The fixture publishes its original ingress throughout the initial retain.
    let native = unsafe { NativeSampleGeneration::from_abi(provider.callbacks()) }
        .map_err(|status| format!("sample generation retain status {status}"))?;
    let first = native.current()?;
    assert_eq!(first, fixture.ingress.generation()?);
    fixture.accept(vec![sample(7, NGValue::Int32(11))])?;
    let future = IngressGeneration {
        session_epoch: first.session_epoch + 1,
        ..first
    };
    assert!(matches!(
        native.retire(future),
        Err(IngressError::ObsoleteGeneration)
    ));
    assert_eq!(native.current()?, first);
    native.retire(first)?;
    assert!(matches!(native.current(), Err(IngressError::Inactive)));
    let retired = fixture
        .manager
        .get_device_snapshot(10)
        .ok_or("first sample missing")?;
    assert_eq!(
        retired.telemetry_entries()[&7].sample.value,
        Some(NGValue::Int32(11))
    );
    assert_eq!(
        retired.telemetry_entries()[&7].sample.freshness,
        Freshness::Stale
    );
    drop(retired);

    fixture.phase(Phase::Reconnecting);
    fixture.phase(Phase::Connecting);
    let next = native.current()?;
    assert_eq!(next, future);
    fixture.accept(vec![sample(7, NGValue::Int32(12))])?;
    native.retire(first)?;
    assert_eq!(native.current()?, next);
    let current = fixture
        .manager
        .get_device_snapshot(10)
        .ok_or("replacement sample missing")?;
    assert_eq!(
        current.telemetry_entries()[&7].sample.value,
        Some(NGValue::Int32(12))
    );
    assert_eq!(
        current.telemetry_entries()[&7].sample.freshness,
        Freshness::Current
    );
    drop(current);

    drop(provider);
    assert!(matches!(native.current(), Err(IngressError::Unavailable)));
    assert!(matches!(
        native.retire(next),
        Err(IngressError::Unavailable)
    ));
    assert_eq!(fixture.ingress.generation()?, next);
    let retained = original.used_bytes();
    drop(native);
    assert!(original.used_bytes() < retained);
    Ok(())
}

#[test]
fn native_point_batches_commit_only_through_the_original_channel() -> Result<(), Box<dyn Error>> {
    let fixture = Fixture::new(DataType::Int32, Southward::default())?;
    let pending = fixture.manager.runtime.pending_ingress.host().clone();
    let baseline = pending.used_bytes();
    let provider = SampleBatchProvider::new(
        &fixture.manager.allocation_budget,
        fixture.manager.runtime.pending_ingress.clone(),
        Arc::<ChannelSampleIngress>::clone(&fixture.ingress),
    )?;
    // SAFETY: The fixture owns the exact original callback through synchronous retention.
    let native = unsafe { NativeSampleBatch::from_abi(provider.callbacks()) }
        .map_err(|status| format!("native batch retain status {status}"))?;
    let generation = fixture.ingress.generation()?;
    let data = payload(vec![
        sample(7, NGValue::Int32(17)),
        sample(8, NGValue::Int32(18)),
    ]);
    assert_eq!(
        native.accept(generation, &data)?,
        IngressReceipt {
            accepted_samples: 2,
            changed_samples: 2,
        }
    );
    assert_eq!(pending.used_bytes(), baseline);
    let accepted = fixture
        .manager
        .get_device_snapshot(10)
        .ok_or("missing accepted native data")?;
    assert_eq!(
        accepted.telemetry_entries()[&7].sample.value,
        Some(NGValue::Int32(17))
    );
    assert_eq!(
        accepted.telemetry_entries()[&8].sample.value,
        Some(NGValue::Int32(18))
    );
    assert_eq!(
        accepted.telemetry_entries()[&7].sample.freshness,
        Freshness::Current
    );
    drop(accepted);

    let invalid = payload(vec![
        sample(7, NGValue::Int32(27)),
        sample(8, NGValue::Boolean(true)),
    ]);
    assert!(matches!(
        native.accept(generation, &invalid),
        Err(IngressError::TypeMismatch { point_id: 8 })
    ));
    assert_eq!(pending.used_bytes(), baseline);
    let refused = fixture
        .manager
        .get_device_snapshot(10)
        .ok_or("missing original native data")?;
    assert_eq!(
        refused.telemetry_entries()[&7].sample.value,
        Some(NGValue::Int32(17))
    );
    assert_eq!(
        refused.telemetry_entries()[&8].sample.value,
        Some(NGValue::Int32(18))
    );
    assert_eq!(
        refused.telemetry_entries()[&7].sample.freshness,
        Freshness::Stale
    );
    drop(refused);

    let future = IngressGeneration {
        session_epoch: generation.session_epoch + 1,
        ..generation
    };
    assert!(matches!(
        native.accept(future, &data),
        Err(IngressError::ObsoleteGeneration)
    ));
    assert_eq!(pending.used_bytes(), baseline);
    drop(provider);
    assert!(matches!(
        native.accept(generation, &data),
        Err(IngressError::Unavailable)
    ));
    Ok(())
}

#[test]
fn native_point_patches_keep_the_original_baseline_and_atomic_merge_rule(
) -> Result<(), Box<dyn Error>> {
    let fixture = Fixture::new(DataType::Int32, Southward::default())?;
    let pending = fixture.manager.runtime.pending_ingress.host().clone();
    let baseline = pending.used_bytes();
    let provider = SampleBatchProvider::new(
        &fixture.manager.allocation_budget,
        fixture.manager.runtime.pending_ingress.clone(),
        Arc::<ChannelSampleIngress>::clone(&fixture.ingress),
    )?;
    // SAFETY: The fixture retains the original scoped ingress table through the initial borrow.
    let native = unsafe { NativeSampleBatch::from_abi(provider.callbacks()) }
        .map_err(|status| format!("native batch retain status {status}"))?;
    let generation = fixture.ingress.generation()?;
    let mut update = point_patch(7, generation);
    update.value = Some(NGValue::Int32(27));
    assert!(matches!(
        native.accept_patches(generation, slice::from_ref(&update)),
        Err(IngressError::MissingBaseline { point_id: 7 })
    ));
    assert_eq!(pending.used_bytes(), baseline);
    let mut initial = sample(7, NGValue::Int32(17));
    initial.origin = source_origin(generation);
    initial.source_time = initial.received_time;
    initial.source_time_status = SourceTimeStatus::Provided;
    native.accept(generation, &payload(vec![initial]))?;
    update.source_quality = Some(SourceQuality {
        validity: QualityValidity::Questionable,
        test: Some(false),
        raw: None,
    });
    update.source_time = Some(SourceTimeUpdate::Unavailable(SourceTimeStatus::NotBound));
    assert_eq!(
        native.accept_patches(generation, slice::from_ref(&update))?,
        IngressReceipt {
            accepted_samples: 1,
            changed_samples: 1,
        }
    );
    assert_eq!(pending.used_bytes(), baseline);
    let accepted = fixture
        .manager
        .get_device_snapshot(10)
        .ok_or("missing original patched sample")?;
    let sample = accepted.telemetry_entries()[&7].sample.clone();
    assert_eq!(sample.value, Some(NGValue::Int32(27)));
    assert_eq!(sample.source_quality.test, Some(false));
    assert_eq!(sample.source_time, None);
    assert_eq!(sample.source_time_status, SourceTimeStatus::NotBound);
    assert_eq!(sample.protocol_time, update.protocol_time);
    drop(accepted);

    update.value = Some(NGValue::Int32(37));
    let mut missing = point_patch(8, generation);
    missing.value = Some(NGValue::Int32(28));
    assert!(matches!(
        native.accept_patches(generation, &[update, missing]),
        Err(IngressError::MissingBaseline { point_id: 8 })
    ));
    let refused = fixture
        .manager
        .get_device_snapshot(10)
        .ok_or("missing original sample after refusal")?;
    assert_eq!(
        refused.telemetry_entries()[&7].sample.value,
        Some(NGValue::Int32(27))
    );
    assert!(!refused.telemetry_entries().contains_key(&8));
    assert_eq!(pending.used_bytes(), baseline);
    Ok(())
}

#[test]
fn native_sample_deadline_covers_the_gate_and_keeps_a_late_receipt() -> Result<(), Box<dyn Error>> {
    let fixture = Fixture::new(DataType::Int32, Southward::default())?;
    fixture.register_second_device()?;
    let pending = fixture.manager.runtime.pending_ingress.host().clone();
    let baseline = pending.used_bytes();
    let provider = SampleBatchProvider::new(
        &fixture.manager.allocation_budget,
        fixture.manager.runtime.pending_ingress.clone(),
        Arc::<ChannelSampleIngress>::clone(&fixture.ingress),
    )?;
    // SAFETY: The fixture owns this exact scoped original table through retention.
    let native = unsafe { NativeSampleBatch::from_abi(provider.callbacks()) }
        .map_err(|status| format!("native batch retain status {status}"))?;
    let generation = fixture.ingress.generation()?;
    assert!(matches!(
        native.accept_before(
            generation,
            &payload(vec![sample(7, NGValue::Int32(7))]),
            Instant::now()
        ),
        Err(IngressError::AdmissionExpired)
    ));
    assert!(fixture.manager.get_device_snapshot(10).is_none());
    assert_eq!(pending.used_bytes(), baseline);

    let pause = Arc::new(CommitPause::new());
    fixture
        .ingress
        .commit_pause
        .set(Arc::clone(&pause))
        .map_err(|_| "commit pause already attached")?;
    let started = Instant::now();
    let deadline = started + Duration::from_secs(2);
    let writer = thread::spawn(move || {
        let data = [
            NorthwardData::Telemetry(TelemetryData::new(
                10,
                "device",
                vec![sample(7, NGValue::Int32(17))],
            )),
            NorthwardData::Telemetry(TelemetryData::new(
                11,
                "other",
                vec![sample(9, NGValue::Int32(19))],
            )),
        ];
        let receipt = native.accept_before(generation, &data, deadline);
        (receipt, Instant::now())
    });
    pause.entered.wait();
    thread::sleep(deadline.saturating_duration_since(Instant::now()) + Duration::from_millis(10));
    pause.release.wait();
    let (confirmed, returned) = writer
        .join()
        .map_err(|_| "native deadline writer panicked")?;
    let confirmed = confirmed?;
    assert!(returned >= deadline);
    assert!(confirmed.admitted_no_later_than >= started);
    assert!(confirmed.admitted_no_later_than < deadline);
    assert_eq!(confirmed.receipt.accepted_samples, 2);
    let first = fixture
        .manager
        .get_device_snapshot(10)
        .ok_or("missing first accepted device")?;
    let second = fixture
        .manager
        .get_device_snapshot(11)
        .ok_or("missing second accepted device")?;
    assert_eq!(
        first.telemetry_entries()[&7].sample.value,
        Some(NGValue::Int32(17))
    );
    assert_eq!(
        second.telemetry_entries()[&9].sample.value,
        Some(NGValue::Int32(19))
    );
    assert_eq!(pending.used_bytes(), baseline);
    Ok(())
}

#[test]
fn native_reusable_work_keeps_original_pending_capacity_until_retirement(
) -> Result<(), Box<dyn Error>> {
    let fixture = Fixture::new(DataType::Int32, Southward::default())?;
    let pending = fixture.manager.runtime.pending_ingress.host().clone();
    let baseline = pending.used_bytes();
    let original = &fixture.manager.allocation_budget;
    let control_baseline = original.used_bytes();
    let provider = SampleBatchProvider::new(
        original,
        fixture.manager.runtime.pending_ingress.clone(),
        Arc::<ChannelSampleIngress>::clone(&fixture.ingress),
    )?;
    // SAFETY: The original provider stays published throughout the initial retain.
    let factory = unsafe { NativeSampleWorkFactory::from_abi(provider.work_callbacks()) }
        .map_err(|status| format!("work factory retain status {status}"))?;
    let generation = fixture.ingress.generation()?;
    let obsolete = IngressGeneration {
        session_epoch: generation.session_epoch + 1,
        ..generation
    };
    assert!(matches!(
        factory.open(obsolete),
        Err(NG_STATUS_RESOURCE_RETIRED)
    ));
    let mut work = factory
        .open(generation)
        .map_err(|status| format!("open work status {status}"))?;
    assert_eq!(work.reserved_bytes(), 0);
    assert_eq!(pending.used_bytes(), baseline);
    work.ensure(8192)
        .map_err(|status| format!("reserve work status {status}"))?;
    work.ensure(4096)
        .map_err(|status| format!("reuse work status {status}"))?;
    assert_eq!(work.reserved_bytes(), 8192);
    assert_eq!(pending.used_bytes(), baseline + 8192);
    let pressure = pending
        .reserve(pending.limit() - pending.used_bytes())
        .ok_or("pending pressure")?;
    assert_eq!(work.ensure(16384), Err(NG_STATUS_SAMPLE_CAPACITY));
    assert_eq!(work.reserved_bytes(), 8192);
    drop(pressure);
    work.rollback_to(4096)
        .map_err(|status| format!("rollback work status {status}"))?;
    assert_eq!(work.reserved_bytes(), 4096);
    assert_eq!(pending.used_bytes(), baseline + 4096);
    drop(provider);
    assert!(matches!(
        factory.open(generation),
        Err(NG_STATUS_SAMPLE_UNAVAILABLE)
    ));
    drop(factory);
    assert_eq!(pending.used_bytes(), baseline + 4096);
    drop(work);
    assert_eq!(pending.used_bytes(), baseline);
    assert_eq!(original.used_bytes(), control_baseline);
    Ok(())
}

#[test]
fn native_sample_ingress_reuses_only_the_installed_sources_working_credit(
) -> Result<(), Box<dyn Error>> {
    let fixture = Fixture::new(DataType::Int32, Southward::default())?;
    let pending = fixture.manager.runtime.pending_ingress.sdk().clone();
    let original = &fixture.manager.allocation_budget;
    let baseline = pending.used_bytes();
    let generation = SampleGenerationProvider::new(
        original,
        Arc::<ChannelSampleIngress>::clone(&fixture.ingress),
    )?;
    let batch = SampleBatchProvider::new(
        original,
        fixture.manager.runtime.pending_ingress.clone(),
        Arc::<ChannelSampleIngress>::clone(&fixture.ingress),
    )?;
    let replacement = SampleBatchProvider::new(
        original,
        fixture.manager.runtime.pending_ingress.clone(),
        Arc::<ChannelSampleIngress>::clone(&fixture.ingress),
    )?;
    // SAFETY: All published services belong to the same live channel and exact pending domain.
    let native = unsafe {
        NativeSampleIngress::from_abi(
            generation.callbacks(),
            batch.callbacks(),
            batch.work_callbacks(),
            pending.clone(),
        )
    }
    .map_err(|status| format!("native ingress installation status {status}"))?;
    // SAFETY: This second fixture table intentionally owns a distinct installation scope.
    let other = unsafe {
        NativeSampleIngress::from_abi(
            generation.callbacks(),
            replacement.callbacks(),
            replacement.work_callbacks(),
            pending.clone(),
        )
    }
    .map_err(|status| format!("replacement ingress installation status {status}"))?;
    let current = native.generation()?;
    let wrong_pending = AdmissionByteBudget::try_new(pending.limit())?;
    assert!(matches!(
        native.open_work(current, &wrong_pending),
        Err(IngressError::Unavailable)
    ));
    let mut work = native.open_work(current, &pending)?;
    work.ensure(current, &pending, 128)?;
    let first = payload(vec![sample(7, NGValue::Int32(17))]);
    assert!(matches!(
        other.accept_with_work(current, &first, None, &mut work),
        Err(IngressError::ObsoleteGeneration)
    ));
    assert_eq!(work.reserved_bytes(), 128);
    assert_eq!(pending.used_bytes(), baseline + 128);
    let deadline = Instant::now() + Duration::from_secs(2);
    let confirmed = native.accept_with_work(current, &first, Some(deadline), &mut work)?;
    assert!(confirmed.admitted_no_later_than < deadline);
    assert_eq!(confirmed.receipt.accepted_samples, 1);
    let high_water = work.reserved_bytes();
    assert!(high_water > 128);
    assert_eq!(pending.used_bytes(), baseline + high_water);
    let repeated = native.accept_with_work(current, &first, None, &mut work)?;
    assert_eq!(repeated.receipt.accepted_samples, 1);
    assert_eq!(work.reserved_bytes(), high_water);
    let invalid = payload(vec![
        sample(7, NGValue::Int32(27)),
        sample(8, NGValue::Boolean(true)),
    ]);
    assert!(matches!(
        native.accept_with_work(current, &invalid, None, &mut work),
        Err(IngressError::TypeMismatch { point_id: 8 })
    ));
    assert_eq!(work.reserved_bytes(), high_water);
    assert_eq!(pending.used_bytes(), baseline + high_water);
    let retained = fixture
        .manager
        .get_device_snapshot(10)
        .ok_or("missing prior accepted sample")?;
    assert_eq!(
        retained.telemetry_entries()[&7].sample.value,
        Some(NGValue::Int32(17))
    );
    assert!(!retained.telemetry_entries().contains_key(&8));
    drop(retained);
    drop(work);
    assert_eq!(pending.used_bytes(), baseline);
    Ok(())
}

fn sample(id: i32, value: NGValue) -> PointSample {
    PointSample::observed(id, Arc::from(format!("point-{id}")), value, Utc::now())
}

fn source_origin(generation: IngressGeneration) -> SampleOrigin {
    SampleOrigin {
        source_id: Some(Arc::from("report-source")),
        config_epoch: Some(generation.config_epoch),
        session_epoch: Some(generation.session_epoch),
        source_epoch: Some(1),
    }
}

fn point_patch(id: i32, generation: IngressGeneration) -> PointPatch {
    PointPatch {
        device_id: 10,
        point_id: id,
        point_key: Arc::from(format!("point-{id}")),
        value: None,
        source_quality: None,
        source_time: None,
        protocol_time: Some(ProtocolTimestamp {
            kind: ProtocolTimeKind::ReportCreated,
            time: Utc::now(),
        }),
        received_time: Utc::now(),
        origin: source_origin(generation),
    }
}

#[test]
fn partial_reports_merge_only_into_matching_current_host_baselines() -> Result<(), Box<dyn Error>> {
    let fixture = Fixture::new(DataType::Int32, Southward::default())?;
    let generation = fixture.ingress.generation()?;
    let mut quality = point_patch(7, generation);
    quality.source_quality = Some(SourceQuality {
        test: None,
        validity: QualityValidity::Questionable,
        raw: None,
    });
    assert!(matches!(
        fixture
            .ingress
            .accept_patches(generation, slice::from_ref(&quality)),
        Err(IngressError::MissingBaseline { point_id: 7 })
    ));
    let source_time = Utc::now();
    let mut baseline = sample(7, NGValue::Int32(10));
    baseline.source_time = Some(source_time);
    baseline.source_time_status = SourceTimeStatus::Provided;
    baseline.source_quality.validity = QualityValidity::Good;
    baseline.origin = source_origin(generation);
    let deadline = Instant::now() + Duration::from_secs(1);
    let admitted = fixture
        .ingress
        .accept_before(generation, &payload(vec![baseline]), deadline)?;
    assert!(admitted.admitted_no_later_than < deadline);
    assert_eq!(admitted.receipt.accepted_samples, 1);
    let receipt = fixture
        .ingress
        .accept_patches(generation, slice::from_ref(&quality))?;
    assert_eq!(receipt.accepted_samples, 1);
    assert_eq!(receipt.changed_samples, 1);
    let snapshot = fixture
        .manager
        .get_device_snapshot(10)
        .ok_or("missing patched snapshot")?;
    let current = snapshot.telemetry_entries()[&7].sample.clone();
    assert_eq!(current.value, Some(NGValue::Int32(10)));
    assert_eq!(
        current.source_quality.validity,
        QualityValidity::Questionable
    );
    assert_eq!(current.source_time, Some(source_time));
    assert_eq!(current.protocol_time, quality.protocol_time);
    assert_eq!(current.origin, quality.origin);
    let mut value = point_patch(7, generation);
    value.value = Some(NGValue::Int32(20));
    value.protocol_time = None;
    fixture
        .ingress
        .accept_patches(generation, slice::from_ref(&value))?;
    let snapshot = fixture
        .manager
        .get_device_snapshot(10)
        .ok_or("missing updated snapshot")?;
    let current = snapshot.telemetry_entries()[&7].sample.clone();
    assert_eq!(current.value, Some(NGValue::Int32(20)));
    assert_eq!(
        current.source_quality.validity,
        QualityValidity::Questionable
    );
    assert_eq!(current.source_time, None);
    assert_eq!(current.source_time_status, SourceTimeStatus::NotProvided);
    assert_eq!(current.protocol_time, None);
    let updated_time = source_time + ChronoDuration::seconds(1);
    let mut timestamp = point_patch(7, generation);
    timestamp.source_time = Some(SourceTimeUpdate::Provided(SourceTimestamp {
        time: updated_time,
        quality: None,
    }));
    fixture
        .ingress
        .accept_patches(generation, slice::from_ref(&timestamp))?;
    let snapshot = fixture
        .manager
        .get_device_snapshot(10)
        .ok_or("missing timestamp update")?;
    let current = snapshot.telemetry_entries()[&7].sample.clone();
    assert_eq!(current.value, Some(NGValue::Int32(20)));
    assert_eq!(current.source_time, Some(updated_time));
    assert_eq!(current.time_quality, None);
    Ok(())
}

#[test]
fn partial_report_batch_is_atomic_and_stale_or_wrong_source_cannot_restore_current(
) -> Result<(), Box<dyn Error>> {
    let fixture = Fixture::new(DataType::Int32, Southward::default())?;
    let generation = fixture.ingress.generation()?;
    for id in [7, 8] {
        let mut baseline = sample(id, NGValue::Int32(id));
        baseline.origin = source_origin(generation);
        fixture
            .ingress
            .accept(generation, &payload(vec![baseline]))?;
    }
    let mut first = point_patch(7, generation);
    first.value = Some(NGValue::Int32(70));
    let mut wrong_source = first.clone();
    wrong_source.origin.source_epoch = Some(2);
    assert!(matches!(
        fixture
            .ingress
            .accept_patches(generation, slice::from_ref(&wrong_source)),
        Err(IngressError::MissingBaseline { point_id: 7 })
    ));
    let mut invalid = point_patch(8, generation);
    invalid.value = Some(NGValue::Boolean(true));
    assert!(matches!(
        fixture
            .ingress
            .accept_patches(generation, &[first.clone(), invalid]),
        Err(IngressError::TypeMismatch { point_id: 8 })
    ));
    let snapshot = fixture
        .manager
        .get_device_snapshot(10)
        .ok_or("missing snapshots after rejection")?;
    assert_eq!(
        snapshot.telemetry_entries()[&7].sample.value,
        Some(NGValue::Int32(7))
    );
    assert_eq!(
        snapshot.telemetry_entries()[&8].sample.value,
        Some(NGValue::Int32(8))
    );
    assert_eq!(
        snapshot.telemetry_entries()[&7].sample.freshness,
        Freshness::Stale
    );
    assert_eq!(
        snapshot.telemetry_entries()[&8].sample.freshness,
        Freshness::Stale
    );
    fixture.phase(Phase::Reconnecting);
    assert!(matches!(
        fixture
            .ingress
            .accept_patches(generation, slice::from_ref(&first)),
        Err(IngressError::Inactive)
    ));
    fixture.phase(Phase::Connecting);
    let new_generation = fixture.ingress.generation()?;
    let mut next = point_patch(7, new_generation);
    next.value = Some(NGValue::Int32(71));
    assert!(matches!(
        fixture
            .ingress
            .accept_patches(new_generation, slice::from_ref(&next)),
        Err(IngressError::MissingBaseline { point_id: 7 })
    ));
    Ok(())
}

#[test]
fn oversized_partial_report_preserves_value_and_invalidates_matching_freshness(
) -> Result<(), Box<dyn Error>> {
    let mut fixture_sample = sample(7, NGValue::Binary(BinaryValue::from(vec![1; 16])));
    fixture_sample.origin.source_id = Some(Arc::from("report-source"));
    fixture_sample.origin.source_epoch = Some(1);
    let limit = sample_bytes(&fixture_sample);
    let fixture = Fixture::new(DataType::Binary, limits(limit, limit, limit)?)?;
    let generation = fixture.ingress.generation()?;
    let mut baseline = fixture_sample;
    baseline.origin = source_origin(generation);
    fixture
        .ingress
        .accept(generation, &payload(vec![baseline]))?;
    let mut patch = point_patch(7, generation);
    patch.value = Some(NGValue::Binary(BinaryValue::from(vec![2; 64])));
    assert!(matches!(
        fixture
            .ingress
            .accept_patches(generation, slice::from_ref(&patch)),
        Err(IngressError::BudgetExceeded {
            scope: "sample",
            ..
        })
    ));
    let snapshot = fixture
        .manager
        .get_device_snapshot(10)
        .ok_or("missing retained source evidence")?;
    assert_eq!(
        snapshot.telemetry_entries()[&7].sample.value,
        Some(NGValue::Binary(BinaryValue::from(vec![1; 16])))
    );
    assert_eq!(
        snapshot.telemetry_entries()[&7].sample.freshness,
        Freshness::Stale
    );
    Ok(())
}

#[test]
fn retained_ingress_work_and_report_patches_share_one_gateway_byte_limit(
) -> Result<(), Box<dyn Error>> {
    let fixture = Fixture::new(DataType::Int32, Southward::default())?;
    let generation = fixture.ingress.generation()?;
    let mut baseline = sample(7, NGValue::Int32(7));
    baseline.origin = source_origin(generation);
    fixture
        .ingress
        .accept(generation, &payload(vec![baseline]))?;
    let budget = fixture.manager.runtime.pending_ingress.host().clone();
    let collection = CollectionContext::new(
        CollectionIdentity {
            generation,
            attempt: 1,
        },
        fixture.coverage(fixture.manager.runtime.pending_ingress.sdk().clone())?,
        Instant::now() + Duration::from_secs(1),
        CancellationToken::new(),
    )?;
    let mut output = CollectionOutput::new(&collection, iter::once((10, "device")), 0)?;
    output.project(7, 0, |point| {
        Ok(Some(PointSample::observed(
            point.point_id,
            Arc::clone(&point.point_key),
            NGValue::Int32(7),
            Utc::now(),
        )))
    })?;
    let pending = output.finish(Utc::now())?;
    assert!(budget.used_bytes() > ByteBudget::control_bytes().expect("root layout"));
    let remaining = budget
        .limit()
        .checked_sub(budget.used_bytes())
        .and_then(|bytes| bytes.checked_sub(1))
        .ok_or("no remaining pending budget")?;
    let occupied = budget
        .reserve(remaining)
        .ok_or("pending ingress lease denied")?;
    let mut patch = point_patch(7, generation);
    patch.value = Some(NGValue::Int32(8));
    assert!(matches!(
        fixture
            .ingress
            .accept_patches(generation, slice::from_ref(&patch)),
        Err(IngressError::BudgetExceeded {
            scope: "pending ingress bytes",
            ..
        })
    ));
    assert_eq!(budget.used_bytes(), budget.limit() - 1);
    let snapshot = fixture
        .manager
        .get_device_snapshot(10)
        .ok_or("missing retained state")?;
    assert_eq!(
        snapshot.telemetry_entries()[&7].sample.value,
        Some(NGValue::Int32(7))
    );
    assert_eq!(
        snapshot.telemetry_entries()[&7].sample.freshness,
        Freshness::Stale
    );
    drop(occupied);
    drop(pending);
    drop(collection);
    assert_eq!(budget.used_bytes(), fixture.retained_baseline_bytes());
    Ok(())
}

/// Complete observation preparation must use the same pending-byte domain as
/// poll results and partial reports, before allocating a host staging batch.
#[test]
fn full_envelope_staging_shares_pending_budget_and_recovers_without_partial_commit(
) -> Result<(), Box<dyn Error>> {
    let fixture = Fixture::new(DataType::Int32, Southward::default())?;
    fixture.accept(vec![sample(7, NGValue::Int32(1))])?;
    let generation = fixture.ingress.generation()?;
    let budget = fixture.manager.runtime.pending_ingress.host().clone();
    assert_eq!(budget.used_bytes(), fixture.retained_baseline_bytes());
    let occupied = budget
        .reserve(budget.limit() - budget.used_bytes())
        .ok_or("pending byte domain unavailable")?;
    let data = payload(vec![
        sample(7, NGValue::Int32(2)),
        sample(8, NGValue::Int32(99)),
    ]);
    let result = fixture.ingress.accept(generation, &data);
    assert!(
        matches!(
            result,
            Err(IngressError::BudgetExceeded {
                scope: "pending ingress bytes",
                ..
            })
        ),
        "full pending byte domain admitted additional host staging: {result:?}"
    );
    assert_eq!(budget.used_bytes(), budget.limit());
    let retained = fixture
        .manager
        .get_device_snapshot(10)
        .ok_or("missing retained state")?;
    assert_eq!(
        retained.telemetry_entries()[&7].sample.value,
        Some(NGValue::Int32(1))
    );
    assert_eq!(
        retained.telemetry_entries()[&7].sample.freshness,
        Freshness::Stale
    );
    assert!(!retained.telemetry_entries().contains_key(&8));
    drop(retained);
    drop(occupied);
    assert_eq!(budget.used_bytes(), fixture.retained_baseline_bytes());
    let receipt = fixture.ingress.accept(generation, &data)?;
    assert_eq!(receipt.accepted_samples, 2);
    assert_eq!(budget.used_bytes(), fixture.retained_baseline_bytes());
    let recovered = fixture
        .manager
        .get_device_snapshot(10)
        .ok_or("missing recovered state")?;
    assert_eq!(
        recovered.telemetry_entries()[&7].sample.value,
        Some(NGValue::Int32(2))
    );
    assert_eq!(
        recovered.telemetry_entries()[&8].sample.value,
        Some(NGValue::Int32(99))
    );
    assert_eq!(
        recovered.telemetry_entries()[&7].sample.freshness,
        Freshness::Current
    );
    Ok(())
}

/// Opaque SDK collection results already guarantee compact backing. Admission
/// transfers it to the state owner while the original output lease is retained.
#[test]
fn admitted_collection_binary_backing_transfers_without_a_second_payload_copy(
) -> Result<(), Box<dyn Error>> {
    let fixture = Fixture::new(DataType::Binary, Southward::default())?;
    let budget = fixture.manager.runtime.pending_ingress.host().clone();
    let attempt = fixture.ingress.begin_collection(
        fixture.ingress.generation()?,
        fixture.coverage(fixture.manager.runtime.pending_ingress.sdk().clone())?,
        Instant::now() + Duration::from_secs(1),
        CancellationToken::new(),
    )?;
    let mut output = CollectionOutput::new(attempt.context(), iter::once((10, "device")), 0)?;
    output.project(7, 1024 + 4 * mem::size_of::<usize>(), |point| {
        Ok(Some(PointSample::observed(
            point.point_id,
            Arc::clone(&point.point_key),
            NGValue::Binary(BinaryValue::from(vec![37u8; 1024])),
            Utc::now(),
        )))
    })?;
    let outcome = output.finish(Utc::now())?;
    let pointer = match &outcome.data()[0] {
        NorthwardData::Telemetry(data) => match &data.values[0].value {
            Some(NGValue::Binary(value)) => value.as_ptr(),
            _ => return Err("missing admitted binary".into()),
        },
        _ => return Err("unexpected admitted envelope".into()),
    };
    assert!(budget.used_bytes() > 1024 + ByteBudget::control_bytes().expect("root layout"));
    let receipt = attempt.finish(outcome)?;
    assert_eq!(receipt.accepted_samples, 1);
    assert_eq!(receipt.failed_points, 1);
    assert!(
        budget.used_bytes() > fixture.retained_baseline_bytes(),
        "live session lost its admitted fence capacity"
    );
    let snapshot = fixture
        .manager
        .get_device_snapshot(10)
        .ok_or("missing accepted binary")?;
    let Some(NGValue::Binary(value)) = snapshot.telemetry_entries()[&7].sample.value.clone() else {
        return Err("stored point lost binary representation".into());
    };
    assert_eq!(
        value.as_ptr(),
        pointer,
        "host copied already compact admitted collection backing"
    );
    assert_eq!(value.len(), 1024);
    assert!(value.iter().all(|byte| *byte == 37));
    fixture
        .ingress
        .retire_generation(fixture.ingress.generation()?)?;
    assert_eq!(budget.used_bytes(), fixture.retained_baseline_bytes());
    Ok(())
}

#[test]
fn collection_partial_coverage_stales_only_missing_points_after_acceptance(
) -> Result<(), Box<dyn Error>> {
    let fixture = Fixture::new(DataType::UInt16, Southward::default())?;
    fixture.accept(vec![
        sample(7, NGValue::UInt16(1)),
        sample(8, NGValue::UInt16(2)),
    ])?;
    let attempt = fixture.ingress.begin_collection(
        fixture.ingress.generation()?,
        fixture.coverage(fixture.manager.runtime.pending_ingress.sdk().clone())?,
        Instant::now() + Duration::from_secs(1),
        CancellationToken::new(),
    )?;
    let mut output = CollectionOutput::new(attempt.context(), iter::once((10, "device")), 0)?;
    output.project(7, 0, |point| {
        Ok(Some(PointSample::observed(
            point.point_id,
            Arc::clone(&point.point_key),
            NGValue::UInt16(3),
            Utc::now(),
        )))
    })?;
    let outcome = output.finish(Utc::now())?;
    let receipt = attempt.finish(outcome)?;
    assert_eq!(receipt.accepted_samples, 1);
    assert_eq!(receipt.failed_points, 1);
    let snapshot = fixture
        .manager
        .get_device_snapshot(10)
        .ok_or("missing snapshot")?;
    assert_eq!(
        snapshot.telemetry_entries()[&7].sample.value,
        Some(NGValue::UInt16(3))
    );
    assert_eq!(
        snapshot.telemetry_entries()[&7].sample.freshness,
        Freshness::Current
    );
    assert_eq!(
        snapshot.telemetry_entries()[&8].sample.value,
        Some(NGValue::UInt16(2))
    );
    assert_eq!(
        snapshot.telemetry_entries()[&8].sample.freshness,
        Freshness::Stale
    );
    Ok(())
}

#[test]
fn collection_old_success_and_failure_cannot_replace_newer_attempt_or_push(
) -> Result<(), Box<dyn Error>> {
    let fixture = Fixture::new(DataType::UInt16, Southward::default())?;
    fixture.accept(vec![
        sample(7, NGValue::UInt16(1)),
        sample(8, NGValue::UInt16(2)),
    ])?;
    let old = fixture.ingress.begin_collection(
        fixture.ingress.generation()?,
        fixture.coverage(fixture.manager.runtime.pending_ingress.sdk().clone())?,
        Instant::now() + Duration::from_secs(1),
        CancellationToken::new(),
    )?;
    let mut output = CollectionOutput::new(old.context(), iter::once((10, "device")), 0)?;
    output.project(7, 0, |point| {
        Ok(Some(PointSample::observed(
            point.point_id,
            Arc::clone(&point.point_key),
            NGValue::UInt16(9),
            Utc::now(),
        )))
    })?;
    let old_result = output.finish(Utc::now())?;
    let newer = fixture.ingress.begin_collection(
        fixture.ingress.generation()?,
        fixture.coverage(fixture.manager.runtime.pending_ingress.sdk().clone())?,
        Instant::now() + Duration::from_secs(1),
        CancellationToken::new(),
    )?;
    fixture.accept(vec![
        sample(7, NGValue::UInt16(4)),
        sample(8, NGValue::UInt16(5)),
    ])?;
    assert!(matches!(
        old.finish(old_result),
        Err(IngressError::ObsoleteCollection)
    ));
    drop(newer);
    let snapshot = fixture
        .manager
        .get_device_snapshot(10)
        .ok_or("missing snapshot")?;
    assert_eq!(
        snapshot.telemetry_entries()[&7].sample.value,
        Some(NGValue::UInt16(4))
    );
    assert_eq!(
        snapshot.telemetry_entries()[&8].sample.value,
        Some(NGValue::UInt16(5))
    );
    assert_eq!(
        snapshot.telemetry_entries()[&7].sample.freshness,
        Freshness::Current
    );
    assert_eq!(
        snapshot.telemetry_entries()[&8].sample.freshness,
        Freshness::Current
    );
    Ok(())
}

#[test]
fn collection_valid_prefix_is_not_committed_when_later_sample_is_invalid(
) -> Result<(), Box<dyn Error>> {
    let fixture = Fixture::new(DataType::UInt16, Southward::default())?;
    fixture.accept(vec![
        sample(7, NGValue::UInt16(1)),
        sample(8, NGValue::UInt16(2)),
    ])?;
    let attempt = fixture.ingress.begin_collection(
        fixture.ingress.generation()?,
        fixture.coverage(fixture.manager.runtime.pending_ingress.sdk().clone())?,
        Instant::now() + Duration::from_secs(1),
        CancellationToken::new(),
    )?;
    let mut output = CollectionOutput::new(attempt.context(), iter::once((10, "device")), 0)?;
    for (id, value) in [(7, NGValue::UInt16(3)), (8, NGValue::Boolean(true))] {
        output.project(id, 0, |point| {
            Ok(Some(PointSample::observed(
                point.point_id,
                Arc::clone(&point.point_key),
                value,
                Utc::now(),
            )))
        })?;
    }
    let outcome = output.finish(Utc::now())?;
    assert!(matches!(
        attempt.finish(outcome),
        Err(IngressError::TypeMismatch { point_id: 8 })
    ));
    let snapshot = fixture
        .manager
        .get_device_snapshot(10)
        .ok_or("missing snapshot")?;
    assert_eq!(
        snapshot.telemetry_entries()[&7].sample.value,
        Some(NGValue::UInt16(1))
    );
    assert_eq!(
        snapshot.telemetry_entries()[&8].sample.value,
        Some(NGValue::UInt16(2))
    );
    assert_eq!(
        snapshot.telemetry_entries()[&7].sample.freshness,
        Freshness::Stale
    );
    assert_eq!(
        snapshot.telemetry_entries()[&8].sample.freshness,
        Freshness::Stale
    );
    Ok(())
}
fn payload(values: Vec<PointSample>) -> [NorthwardData; 1] {
    [NorthwardData::Telemetry(TelemetryData {
        device_id: 10,
        device_name: "ignored-source-name".into(),
        timestamp: Utc::now(),
        values,
        metadata: HashMap::new(),
    })]
}

#[test]
fn empty_ingress_batch_cannot_claim_a_host_receipt() -> Result<(), Box<dyn Error>> {
    let fixture = Fixture::new(DataType::Int32, Southward::default())?;
    let generation = fixture.ingress.generation()?;
    assert!(matches!(
        fixture.ingress.accept(generation, &[]),
        Err(IngressError::InvalidSample { point_id: 0, .. })
    ));
    assert!(fixture.manager.get_device_snapshot(10).is_none());
    Ok(())
}

#[test]
fn expired_baseline_cannot_publish_current() -> Result<(), Box<dyn Error>> {
    let fixture = Fixture::new(DataType::Int32, Southward::default())?;
    let generation = fixture.ingress.generation()?;
    assert!(matches!(
        fixture.ingress.accept_before(
            generation,
            &payload(vec![sample(7, NGValue::Int32(7))]),
            Instant::now(),
        ),
        Err(IngressError::AdmissionExpired)
    ));
    assert!(fixture.manager.get_device_snapshot(10).is_none());
    fixture.accept(vec![sample(7, NGValue::Int32(1))])?;
    assert!(matches!(
        fixture.ingress.accept_before(
            generation,
            &payload(vec![sample(7, NGValue::Int32(2))]),
            Instant::now(),
        ),
        Err(IngressError::AdmissionExpired)
    ));
    let retained = fixture
        .manager
        .get_device_snapshot(10)
        .ok_or("missing prior baseline")?;
    assert_eq!(
        retained.telemetry_entries()[&7].sample.value,
        Some(NGValue::Int32(1))
    );
    assert_eq!(
        retained.telemetry_entries()[&7].sample.freshness,
        Freshness::Stale
    );
    Ok(())
}

#[test]
fn baseline_waiting_for_publication_gate_expires_without_a_partial_commit(
) -> Result<(), Box<dyn Error>> {
    let fixture = Fixture::new(DataType::Int32, Southward::default())?;
    fixture.register_second_device()?;
    let generation = fixture.ingress.generation()?;
    let publication_guard = fixture
        .ingress
        .session
        .lock()
        .map_err(|_| "poisoned session")?;
    let deadline = Instant::now() + Duration::from_millis(500);
    let ingress = Arc::clone(&fixture.ingress);
    let (started_tx, started_rx) = mpsc::channel();
    let (result_tx, result_rx) = mpsc::channel();
    let writer = thread::spawn(move || {
        started_tx.send(()).ok();
        result_tx
            .send(ingress.accept_before(
                generation,
                &[
                    NorthwardData::Telemetry(TelemetryData::new(
                        10,
                        "device",
                        vec![sample(7, NGValue::Int32(7))],
                    )),
                    NorthwardData::Telemetry(TelemetryData::new(
                        11,
                        "other",
                        vec![sample(9, NGValue::Int32(9))],
                    )),
                ],
                deadline,
            ))
            .ok();
    });
    started_rx.recv_timeout(Duration::from_secs(1))?;
    assert!(matches!(
        result_rx.recv_timeout(Duration::from_millis(20)),
        Err(RecvTimeoutError::Timeout)
    ));
    thread::sleep(deadline.saturating_duration_since(Instant::now()));
    drop(publication_guard);
    assert!(matches!(
        result_rx.recv_timeout(Duration::from_secs(1))?,
        Err(IngressError::AdmissionExpired)
    ));
    writer.join().map_err(|_| "baseline writer panicked")?;
    assert!(fixture.manager.get_device_snapshot(10).is_none());
    assert!(fixture.manager.get_device_snapshot(11).is_none());
    Ok(())
}

#[test]
fn one_gi_batch_across_two_devices_rejects_all_before_any_current_state(
) -> Result<(), Box<dyn Error>> {
    let fixture = Fixture::new(DataType::Int32, Southward::default())?;
    fixture.register_second_device()?;
    let generation = fixture.ingress.generation()?;
    let first = TelemetryData::new(10, "device", vec![sample(7, NGValue::Int32(7))]);
    let rejected = NorthwardData::Telemetry(TelemetryData::new(
        11,
        "other",
        vec![sample(9, NGValue::Boolean(true))],
    ));
    assert!(matches!(
        fixture.ingress.accept(
            generation,
            &[NorthwardData::Telemetry(first.clone()), rejected]
        ),
        Err(IngressError::TypeMismatch { point_id: 9 })
    ));
    assert!(fixture.manager.get_device_snapshot(10).is_none());
    assert!(fixture.manager.get_device_snapshot(11).is_none());
    let second = NorthwardData::Telemetry(TelemetryData::new(
        11,
        "other",
        vec![sample(9, NGValue::Int32(9))],
    ));
    let receipt = fixture
        .ingress
        .accept(generation, &[NorthwardData::Telemetry(first), second])?;
    assert_eq!(receipt.accepted_samples, 2);
    assert_eq!(receipt.changed_samples, 2);
    assert_eq!(
        fixture
            .manager
            .get_device_snapshot(10)
            .ok_or("missing first device")?
            .telemetry_entries()[&7]
            .sample
            .freshness,
        Freshness::Current
    );
    assert_eq!(
        fixture
            .manager
            .get_device_snapshot(11)
            .ok_or("missing second device")?
            .telemetry_entries()[&9]
            .sample
            .freshness,
        Freshness::Current
    );
    let changed_first = NorthwardData::Telemetry(TelemetryData::new(
        10,
        "device",
        vec![sample(7, NGValue::Int32(70))],
    ));
    let invalid_second = NorthwardData::Telemetry(TelemetryData::new(
        11,
        "other",
        vec![sample(9, NGValue::Boolean(true))],
    ));
    assert!(matches!(
        fixture
            .ingress
            .accept(generation, &[changed_first, invalid_second]),
        Err(IngressError::TypeMismatch { point_id: 9 })
    ));
    let first_snapshot = fixture
        .manager
        .get_device_snapshot(10)
        .ok_or("missing preserved first state")?;
    let second_snapshot = fixture
        .manager
        .get_device_snapshot(11)
        .ok_or("missing preserved second state")?;
    assert_eq!(
        first_snapshot.telemetry_entries()[&7].sample.value,
        Some(NGValue::Int32(7))
    );
    assert_eq!(
        second_snapshot.telemetry_entries()[&9].sample.value,
        Some(NGValue::Int32(9))
    );
    assert_eq!(
        first_snapshot.telemetry_entries()[&7].sample.freshness,
        Freshness::Stale
    );
    assert_eq!(
        second_snapshot.telemetry_entries()[&9].sample.freshness,
        Freshness::Stale
    );
    Ok(())
}

#[test]
fn snapshot_readers_cannot_observe_a_batch_between_device_envelopes() -> Result<(), Box<dyn Error>>
{
    let fixture = Fixture::new(DataType::Int32, Southward::default())?;
    fixture.register_second_device()?;
    let generation = fixture.ingress.generation()?;
    let pause = Arc::new(CommitPause::new());
    fixture
        .ingress
        .commit_pause
        .set(Arc::clone(&pause))
        .map_err(|_| "commit pause already attached")?;
    let ingress = Arc::clone(&fixture.ingress);
    let writer = thread::spawn(move || {
        ingress.accept(
            generation,
            &[
                NorthwardData::Telemetry(TelemetryData::new(
                    10,
                    "device",
                    vec![sample(7, NGValue::Int32(7))],
                )),
                NorthwardData::Telemetry(TelemetryData::new(
                    11,
                    "other",
                    vec![sample(9, NGValue::Int32(9))],
                )),
            ],
        )
    });
    pause.entered.wait();
    let pending_during_publication = fixture.manager.runtime.pending_ingress.host().used_bytes();
    let (ready_tx, ready_rx) = mpsc::channel();
    let (result_tx, result_rx) = mpsc::channel();
    thread::scope(|scope| {
        scope.spawn(|| {
            ready_tx.send(()).ok();
            result_tx
                .send((
                    fixture.manager.get_device_snapshot(10),
                    fixture.manager.get_device_snapshot(11),
                ))
                .ok();
        });
        ready_rx.recv_timeout(Duration::from_secs(1))?;
        // Wait-free ArcSwap snapshots never block readers during a paused multi-device commit;
        // instead readers immediately see the consistent pre-commit version with neither device.
        let (before_first, before_second) = result_rx.recv_timeout(Duration::from_secs(1))?;
        assert!(
            before_first.is_none() && before_second.is_none(),
            "reader observed partial cross-device batch before atomic ArcSwap store"
        );
        pause.release.wait();
        Ok::<(), Box<dyn Error>>(())
    })?;
    assert_eq!(
        writer
            .join()
            .map_err(|_| "batch writer panicked")??
            .accepted_samples,
        2
    );
    let first = fixture
        .manager
        .get_device_snapshot(10)
        .ok_or("missing first device snapshot")?;
    let second = fixture
        .manager
        .get_device_snapshot(11)
        .ok_or("missing second device snapshot")?;
    assert_eq!(
        first.telemetry_entries()[&7].sample.value,
        Some(NGValue::Int32(7))
    );
    assert_eq!(
        second.telemetry_entries()[&9].sample.value,
        Some(NGValue::Int32(9))
    );
    assert!(
        pending_during_publication > fixture.retained_baseline_bytes(),
        "publication lost its actual preparation owner"
    );
    assert_eq!(
        fixture.manager.runtime.pending_ingress.host().used_bytes(),
        fixture.retained_baseline_bytes()
    );
    Ok(())
}

#[test]
fn baseline_receipt_records_admission_before_a_slow_publication_returns(
) -> Result<(), Box<dyn Error>> {
    let fixture = Fixture::new(DataType::Int32, Southward::default())?;
    fixture.register_second_device()?;
    let generation = fixture.ingress.generation()?;
    let pause = Arc::new(CommitPause::new());
    fixture
        .ingress
        .commit_pause
        .set(Arc::clone(&pause))
        .map_err(|_| "commit pause already attached")?;
    let deadline = Instant::now() + Duration::from_secs(1);
    let ingress = Arc::clone(&fixture.ingress);
    let writer = thread::spawn(move || {
        ingress.accept_before(
            generation,
            &[
                NorthwardData::Telemetry(TelemetryData::new(
                    10,
                    "device",
                    vec![sample(7, NGValue::Int32(7))],
                )),
                NorthwardData::Telemetry(TelemetryData::new(
                    11,
                    "other",
                    vec![sample(9, NGValue::Int32(9))],
                )),
            ],
            deadline,
        )
    });
    pause.entered.wait();
    thread::sleep(deadline.saturating_duration_since(Instant::now()));
    pause.release.wait();
    let accepted = writer.join().map_err(|_| "baseline writer panicked")??;
    assert!(accepted.admitted_no_later_than < deadline);
    assert_eq!(accepted.receipt.accepted_samples, 2);
    assert_eq!(
        fixture
            .manager
            .get_device_snapshot(10)
            .ok_or("missing first device")?
            .telemetry_entries()[&7]
            .sample
            .freshness,
        Freshness::Current
    );
    assert_eq!(
        fixture
            .manager
            .get_device_snapshot(11)
            .ok_or("missing second device")?
            .telemetry_entries()[&9]
            .sample
            .freshness,
        Freshness::Current
    );
    Ok(())
}
fn limits(sample: usize, channel: usize, gateway: usize) -> Result<Southward, JsonError> {
    serde_json::from_value(
        serde_json::json!({"ingress_max_sample_bytes":sample, "ingress_max_channel_bytes":channel, "ingress_max_state_bytes":gateway}),
    )
}

#[tokio::test]
async fn acceptance_precedes_notifications_and_congestion_coalesces_only_wakes(
) -> Result<(), Box<dyn Error>> {
    let fixture = Fixture::new(DataType::Int32, Southward::default())?;
    for value in 0..100 {
        fixture.accept(vec![sample(7, NGValue::Int32(value))])?;
    }
    let snapshot = fixture
        .manager
        .get_device_snapshot(10)
        .ok_or("missing accepted state")?;
    assert_eq!(snapshot.device_name(), "device");
    assert_eq!(
        snapshot.telemetry_entries()[&7].sample.value,
        Some(NGValue::Int32(99))
    );
    assert_eq!(snapshot.telemetry_entries()[&7].revision, 100);
    time::timeout(Duration::from_millis(100), fixture.bus.notified()).await?;
    assert!(
        time::timeout(Duration::from_millis(2), fixture.bus.notified())
            .await
            .is_err()
    );
    let batches = fixture.manager.take_pending_canonical_batches();
    assert_eq!(batches.len(), 1);
    assert_eq!(batches[0].entries[0].token.semantic, 100);
    assert!(fixture.manager.take_pending_canonical_batches().is_empty());
    let replay = fixture
        .manager
        .snapshot_fragment(10, 0, 64)
        .and_then(|(batch, _)| batch)
        .ok_or("missing replay canonical batch")?;
    assert_eq!(replay.entries[0].token.semantic, 100);
    Ok(())
}

#[test]
fn disconnect_preserves_source_evidence_and_fences_the_old_session() -> Result<(), Box<dyn Error>> {
    let fixture = Fixture::new(DataType::Boolean, Southward::default())?;
    let old_generation = fixture.ingress.generation()?;
    let mut observed = sample(7, NGValue::Boolean(true));
    observed.source_time = Some(Utc::now());
    observed.source_time_status = SourceTimeStatus::Provided;
    observed.source_quality.validity = QualityValidity::Good;
    fixture
        .ingress
        .accept(old_generation, &payload(vec![observed.clone()]))?;
    fixture.phase(Phase::Connected);
    assert_eq!(fixture.ingress.generation()?, old_generation);
    fixture.phase(Phase::Reconnecting);
    let snapshot = fixture
        .manager
        .get_device_snapshot(10)
        .ok_or("missing state")?;
    assert_eq!(
        snapshot.telemetry_entries()[&7].sample.freshness,
        Freshness::Stale
    );
    assert_eq!(
        snapshot.telemetry_entries()[&7].sample.source_time,
        observed.source_time
    );
    assert_eq!(
        snapshot.telemetry_entries()[&7].sample.source_quality,
        observed.source_quality
    );
    assert!(matches!(
        fixture
            .ingress
            .accept(old_generation, &payload(vec![observed.clone()])),
        Err(IngressError::Inactive)
    ));
    fixture.phase(Phase::Connecting);
    assert!(fixture.ingress.generation()?.session_epoch > old_generation.session_epoch);
    assert!(matches!(
        fixture
            .ingress
            .accept(old_generation, &payload(vec![observed])),
        Err(IngressError::ObsoleteGeneration)
    ));
    Ok(())
}

#[test]
fn unknown_points_reject_the_entire_batch_before_replacing_any_state() -> Result<(), Box<dyn Error>>
{
    let fixture = Fixture::new(DataType::Int32, Southward::default())?;
    fixture.accept(vec![sample(7, NGValue::Int32(1))])?;
    assert!(matches!(
        fixture.accept(vec![
            sample(7, NGValue::Int32(2)),
            sample(9, NGValue::Int32(3))
        ]),
        Err(IngressError::UnregisteredPoint { point_id: 9 })
    ));
    let snapshot = fixture
        .manager
        .get_device_snapshot(10)
        .ok_or("missing state")?;
    assert_eq!(snapshot.telemetry_entries().len(), 1);
    assert_eq!(
        snapshot.telemetry_entries()[&7].sample.value,
        Some(NGValue::Int32(1))
    );
    Ok(())
}

#[test]
fn byte_reservations_use_replacement_deltas_and_release_on_store_removal(
) -> Result<(), Box<dyn Error>> {
    let original = sample(7, NGValue::Binary(BinaryValue::from(vec![1; 128])));
    let charge = sample_bytes(&original);
    let fixture = Fixture::new(DataType::Binary, limits(charge, charge, charge)?)?;
    fixture.accept(vec![original])?;
    assert_eq!(
        fixture
            .manager
            .runtime
            .ingress_bytes
            .load(Ordering::Acquire),
        charge
    );
    fixture.accept(vec![sample(
        7,
        NGValue::Binary(BinaryValue::from(vec![2; 128])),
    )])?;
    assert_eq!(
        fixture
            .manager
            .runtime
            .ingress_bytes
            .load(Ordering::Acquire),
        charge
    );
    let before = fixture
        .manager
        .get_device_snapshot(10)
        .ok_or("missing state")?;
    assert!(matches!(
        fixture.accept(vec![sample(
            8,
            NGValue::Binary(BinaryValue::from(vec![3; 128]))
        )]),
        Err(IngressError::BudgetExceeded {
            scope: "gateway",
            ..
        })
    ));
    assert_eq!(
        fixture
            .manager
            .runtime
            .ingress_bytes
            .load(Ordering::Acquire),
        charge
    );
    assert_eq!(
        fixture
            .manager
            .get_device_snapshot(10)
            .ok_or("missing state")?
            .telemetry_entries()
            .len(),
        1
    );
    fixture.clear_retained_state()?;
    assert_eq!(
        fixture
            .manager
            .runtime
            .ingress_bytes
            .load(Ordering::Acquire),
        0
    );
    assert_eq!(
        fixture.ingress.retained_budget.used.load(Ordering::Acquire),
        0
    );
    assert_eq!(
        before.telemetry_entries().len(),
        1,
        "detached snapshots do not own state accounting"
    );
    Ok(())
}

#[test]
fn reported_state_survives_live_reduction_and_uses_the_new_limit_after_retirement(
) -> Result<(), Box<dyn Error>> {
    let report =
        |point, len, value| sample(point, NGValue::Binary(BinaryValue::from(vec![value; len])));
    let first = report(7, 127, 1);
    let second = report(8, 127, 2);
    let larger = report(7, 128, 3);
    let old_bytes = sample_bytes(&first) + sample_bytes(&second);
    let reduced = sample_bytes(&larger);
    assert!(old_bytes > reduced);
    let fixture = Fixture::new(DataType::Binary, limits(reduced, old_bytes, old_bytes)?)?;
    fixture.accept(vec![first, second])?;
    let runtime = &fixture.manager.runtime;
    let readback = || {
        runtime.retained_state_quota.snapshot(
            &runtime.ingress_bytes,
            runtime.pending_ingress.host(),
            true,
        )
    };
    let channel_readback = || {
        fixture
            .ingress
            .retained_quota_snapshot(runtime, 1, true)
            .ok_or("current channel quota sample missing")
    };
    let channel_initial = channel_readback()?;
    assert!(channel_initial.accepting);
    assert_eq!(channel_initial.channel_id, 1);
    assert_eq!(channel_initial.retained.used.0, old_bytes as u64);
    assert_eq!(channel_initial.retained.peak, channel_initial.retained.used);
    let initial = readback();
    assert_eq!(initial.retained.used.0, old_bytes as u64);
    assert_eq!(initial.retained.peak, initial.retained.used);
    let desired = SouthwardRetainedStateLimits {
        max_sample_bytes: reduced,
        max_channel_bytes: reduced,
        max_state_bytes: reduced,
    };
    let expected = QuotaPolicyWitness {
        owner_id: initial.owner_id,
        policy_revision: initial.policy_revision,
    };
    let revision = runtime.retained_state_quota.publish(expected, desired)?;
    assert!(matches!(
        runtime.retained_state_quota.publish(expected, desired),
        Err(NGError::ConfigurationConflict(_))
    ));
    let draining = readback();
    assert!(draining.draining);
    assert_eq!(draining.retained.used, initial.retained.used);
    assert_eq!(draining.retained.available.0, 0);
    assert_eq!(draining.policy_revision.0, revision);
    assert_eq!(draining.staging_limit_bytes, initial.staging_limit_bytes);
    assert!(matches!(
        fixture.accept(vec![larger.clone()]),
        Err(IngressError::BudgetExceeded {
            scope: "gateway",
            ..
        })
    ));
    assert_eq!(readback().refused_gateway_reservations.0, 1);
    assert_eq!(readback().retained.used, initial.retained.used);
    let channel_draining = channel_readback()?;
    assert!(channel_draining.draining);
    assert_eq!(channel_draining.policy_revision.0, revision);
    assert_eq!(channel_draining.refused_gateway.0, 1);
    assert_eq!(channel_draining.refused_channel.0, 0);
    assert_eq!(channel_draining.retained.available.0, 0);
    let retained = fixture
        .manager
        .get_device_snapshot(10)
        .ok_or("missing retained samples")?;
    assert_eq!(retained.telemetry_entries().len(), 2);
    assert_eq!(
        retained.telemetry_entries()[&7].sample.value,
        report(7, 127, 1).value
    );

    fixture.clear_retained_state()?;
    assert_eq!(readback().retained.used.0, 0);
    let expected_value = larger.value.clone();
    fixture.accept(vec![larger])?;
    let after = readback();
    assert!(!after.draining);
    assert_eq!(after.retained.used.0, reduced as u64);
    assert_eq!(after.retained.peak, initial.retained.peak);
    assert_eq!(after.retained.limit.0, reduced as u64);
    assert_eq!(after.owner_id, initial.owner_id);
    let channel_after = channel_readback()?;
    assert_eq!(channel_after.owner_id, channel_initial.owner_id);
    assert_eq!(channel_after.retained.peak, channel_initial.retained.peak);
    assert_eq!(channel_after.retained.used.0, reduced as u64);
    assert_eq!(
        channel_after.configuration_epoch,
        channel_initial.configuration_epoch
    );
    assert!(!channel_after.draining);
    assert_eq!(
        fixture
            .manager
            .get_device_snapshot(10)
            .ok_or("missing new sample")?
            .telemetry_entries()[&7]
            .sample
            .value,
        expected_value
    );
    Ok(())
}

#[test]
fn channel_budget_failure_rolls_back_the_global_reservation() -> Result<(), Box<dyn Error>> {
    let observed = sample(7, NGValue::Binary(BinaryValue::from(vec![1; 128])));
    let charge = sample_bytes(&observed);
    let fixture = Fixture::new(DataType::Binary, limits(charge, charge, charge * 3)?)?;
    fixture.accept(vec![observed])?;
    assert!(matches!(
        fixture.accept(vec![sample(
            8,
            NGValue::Binary(BinaryValue::from(vec![2; 128]))
        )]),
        Err(IngressError::BudgetExceeded {
            scope: "channel",
            ..
        })
    ));
    assert_eq!(
        fixture
            .manager
            .runtime
            .ingress_bytes
            .load(Ordering::Acquire),
        charge
    );
    assert_eq!(
        fixture.ingress.retained_budget.used.load(Ordering::Acquire),
        charge
    );
    let channel = fixture
        .ingress
        .retained_quota_snapshot(&fixture.manager.runtime, 1, true)
        .ok_or("current channel quota sample missing")?;
    assert_eq!(channel.refused_channel.0, 1);
    assert_eq!(channel.refused_gateway.0, 0);
    assert_eq!(channel.retained.peak.0, charge as u64);

    // An oversized batch is refused before attempting the original reservations.
    let report = |point| sample(point, NGValue::Binary(BinaryValue::from(vec![2; 128])));
    assert!(matches!(
        fixture.accept(vec![report(7), report(8)]),
        Err(IngressError::BudgetExceeded {
            scope: "channel",
            ..
        })
    ));
    let after_preparation = fixture
        .ingress
        .retained_quota_snapshot(&fixture.manager.runtime, 1, true)
        .ok_or("current channel quota sample missing")?;
    assert_eq!(after_preparation.refused_channel.0, 2);
    assert_eq!(after_preparation.refused_gateway.0, 0);
    assert_eq!(after_preparation.retained.used, channel.retained.used);

    // A busy publication must not wait in the read-only management path.
    let held = fixture
        .ingress
        .session
        .lock()
        .map_err(|_| "fixture lock failed")?;
    thread::scope(|scope| {
        let (send, receive) = mpsc::sync_channel(1);
        let runtime = &fixture.manager.runtime;
        let ingress = &fixture.ingress;
        scope.spawn(move || send.send(ingress.retained_quota_snapshot(runtime, 1, true)));
        let sampled = receive.recv_timeout(Duration::from_secs(2));
        drop(held);
        assert!(sampled?.is_none());
        Ok::<(), Box<dyn Error>>(())
    })?;
    Ok(())
}

#[test]
fn stored_binary_does_not_retain_a_large_backing_frame() -> Result<(), Box<dyn Error>> {
    let fixture = Fixture::new(DataType::Binary, Southward::default())?;
    let frame = Bytes::from(vec![9; 1024 * 1024]);
    let slice = frame.slice(400..401);
    fixture.accept(vec![sample(7, NGValue::Binary(slice.as_ref().into()))])?;
    let snapshot = fixture
        .manager
        .get_device_snapshot(10)
        .ok_or("missing state")?;
    let Some(NGValue::Binary(value)) = snapshot.telemetry_entries()[&7].sample.value.clone() else {
        return Err("wrong stored type".into());
    };
    assert_eq!(value.as_ref(), &[9]);
    assert_ne!(value.as_ptr(), slice.as_ptr());
    Ok(())
}

#[test]
fn freshness_cannot_undercharge_the_value_retained_in_the_store() -> Result<(), Box<dyn Error>> {
    let fixture = Fixture::new(DataType::Binary, Southward::default())?;
    fixture.accept(vec![sample(
        7,
        NGValue::Binary(BinaryValue::from(vec![1; 128])),
    )])?;
    let snapshot = fixture
        .manager
        .get_device_snapshot(10)
        .ok_or("missing state")?;
    let charged = fixture
        .manager
        .runtime
        .ingress_bytes
        .load(Ordering::Acquire);
    let mut stale = snapshot.telemetry_entries()[&7]
        .sample
        .with_freshness(Freshness::Stale, Utc::now());
    stale.value = None;
    stale.value_type = None;
    fixture.accept(vec![stale])?;
    assert_eq!(
        fixture
            .manager
            .runtime
            .ingress_bytes
            .load(Ordering::Acquire),
        charged
    );
    assert!(fixture
        .manager
        .get_device_snapshot(10)
        .ok_or("missing state")?
        .telemetry_entries()[&7]
        .sample
        .value
        .is_some());
    Ok(())
}

#[test]
fn configuration_replacement_reuses_retained_channel_budget_and_revokes_old_binding(
) -> Result<(), Box<dyn Error>> {
    let observed = sample(7, NGValue::Binary(BinaryValue::from(vec![1; 128])));
    let charge = sample_bytes(&observed);
    let fixture = Fixture::new(DataType::Binary, limits(charge, charge, charge)?)?;
    let old = fixture.ingress.generation()?;
    fixture.accept(vec![observed])?;
    let prom = fixture
        .manager
        .get_channel_metric_handles(1)
        .ok_or("missing metrics")?;
    let replacement =
        ChannelSampleIngress::new(&fixture.manager.runtime, Arc::clone(&fixture.bus), prom, 1)?;
    assert!(Arc::ptr_eq(
        &replacement.retained_budget,
        &fixture.ingress.retained_budget
    ));
    fixture
        .manager
        .runtime
        .index
        .channels
        .get_mut(&1)
        .ok_or("missing channel")?
        .ingress = Arc::clone(&replacement);
    replacement.bind_state_store(fixture.ingress.require_state_store()?);
    replacement.on_state(
        &ConnectionState::arc_now(Phase::Connecting, 0),
        &fixture.manager.metrics_hub,
    )?;
    assert!(matches!(
        fixture.ingress.accept(
            old,
            &payload(vec![sample(
                7,
                NGValue::Binary(BinaryValue::from(vec![2; 128]))
            )])
        ),
        Err(IngressError::ObsoleteGeneration)
    ));
    replacement.accept(
        replacement.generation()?,
        &payload(vec![sample(
            7,
            NGValue::Binary(BinaryValue::from(vec![2; 128])),
        )]),
    )?;
    assert_eq!(
        replacement.retained_budget.used.load(Ordering::Acquire),
        charge
    );
    assert_eq!(
        fixture
            .manager
            .runtime
            .ingress_bytes
            .load(Ordering::Acquire),
        charge
    );
    fixture.clear_retained_state()?;
    assert_eq!(replacement.retained_budget.used.load(Ordering::Acquire), 0);
    assert_eq!(
        fixture
            .manager
            .runtime
            .ingress_bytes
            .load(Ordering::Acquire),
        0
    );
    Ok(())
}

type FixtureDevice = (DeviceModel, Vec<PointModel>, Vec<ActionModel>);

/// Present the actual staged validation entry with the fixture's planned native inputs.
fn topology_input(channel: &ChannelModel, topology: &[FixtureDevice]) -> ChannelTopologyInput {
    ChannelTopologyInput {
        channel: ChannelInput {
            channel_id: channel.id,
            driver_id: channel.driver_id,
            status: channel.status,
            model: Ok(channel.clone()),
        },
        devices: topology.to_vec(),
    }
}

fn desired_topology(address: u16, status: Status) -> (ChannelModel, Vec<FixtureDevice>) {
    let channel = ChannelModel {
        id: 1,
        driver_id: 1,
        name: "channel".into(),
        collection_type: CollectionType::Report,
        period: None,
        report_type: ReportType::Change,
        status,
        connection_policy: ConnectionPolicy::default(),
        driver_config: serde_json::json!({}),
    };
    let device = DeviceModel {
        id: 10,
        channel_id: 1,
        device_name: "device".into(),
        device_type: "test".into(),
        status: Status::Enabled,
        driver_config: None,
    };
    let point = PointModel {
        id: 7,
        device_id: 10,
        name: "point-7".into(),
        key: "point-7".into(),
        r#type: DataPointType::Telemetry,
        data_type: DataType::Int32,
        access_mode: AccessMode::Read,
        unit: None,
        min_value: None,
        max_value: None,
        transform: Transform::default(),
        driver_config: serde_json::json!({"address": address}),
    };
    (channel, vec![(device, vec![point], Vec::new())])
}

#[test]
fn validation_does_not_initialize_drivers_or_hide_an_invalid_action() -> Result<(), Box<dyn Error>>
{
    let fixture = Fixture::new(DataType::Int32, Southward::default())?;
    fixture.accept(vec![sample(7, NGValue::Int32(1))])?;
    let original_generation = fixture.ingress.generation()?;
    let (channel, mut topology) = desired_topology(9, Status::Enabled);
    topology[0].2.push(ActionModel {
        target: ng_gateway_models::control::method::ActionTarget::Parameters,
        id: 4,
        device_id: 10,
        name: "invalid-action".into(),
        command: "invalid".into(),
        inputs: Vec::new(),
    });
    assert!(matches!(
        fixture
            .manager
            .validate_staged_topology(topology_input(&channel, &topology)),
        Err(NGError::DriverError(_))
    ));
    assert_eq!(fixture.factory_calls.load(Ordering::Acquire), 0);
    assert_eq!(fixture.ingress.generation()?, original_generation);
    assert_eq!(
        fixture
            .manager
            .get_device_snapshot(10)
            .ok_or("missing original state")?
            .telemetry_entries()[&7]
            .sample
            .value,
        Some(NGValue::Int32(1))
    );
    Ok(())
}

#[tokio::test]
async fn changing_only_the_address_revokes_old_frames_and_installs_a_new_generation(
) -> Result<(), Box<dyn Error>> {
    let fixture = Fixture::new(DataType::Int32, Southward::default())?;
    fixture.accept(vec![sample(7, NGValue::Int32(1))])?;
    let old_generation = fixture.ingress.generation()?;
    let (channel, topology) = desired_topology(9, Status::Disabled);
    let validated = fixture
        .manager
        .validate_staged_topology(topology_input(&channel, &topology))?;
    assert_eq!(fixture.factory_calls.load(Ordering::Acquire), 0);
    fixture.manager.revoke_channel_ingress(1)?;
    assert!(matches!(
        fixture.ingress.on_state(
            &ConnectionState::arc_now(Phase::Connecting, 99),
            &fixture.manager.metrics_hub
        ),
        Err(IngressError::ObsoleteGeneration)
    ));
    assert!(matches!(
        fixture.ingress.accept(
            old_generation,
            &payload(vec![sample(7, NGValue::Int32(999))])
        ),
        Err(IngressError::ObsoleteGeneration)
    ));
    fixture.manager.stop_revoked_channel(1).await?;
    let prepared = fixture
        .manager
        .prepare_channel_activation(validated, 2, &fixture.bus)
        .await?;
    assert_eq!(
        fixture
            .manager
            .install_channel_activations(
                fixture
                    .manager
                    .validate_install_batch(vec![prepared])
                    .map_err(|rejected| rejected.error)?
            )
            .map_err(|rejected| rejected.error)?,
        vec![1]
    );
    assert!(
        fixture.manager.get_device_snapshot(10).is_none(),
        "the previous address's values cannot become the new baseline"
    );
    let channel = fixture
        .manager
        .get_channel(1)
        .ok_or("missing installed channel")?;
    assert_eq!(channel.configuration_revision, 2);
    let ingress = Arc::clone(&channel.ingress);
    let actual_address = fixture
        .manager
        .get_runtime_point(7)
        .and_then(|point| point.downcast_ref::<Point>().map(|point| point.address));
    assert_eq!(actual_address, Some(9));
    assert_eq!(fixture.factory_calls.load(Ordering::Acquire), 1);
    drop(channel);
    assert_eq!(
        fixture.manager.start_activated_channel(1, 10).await?,
        ChannelActivationState::Disabled
    );
    assert!(matches!(ingress.generation(), Err(IngressError::Inactive)));
    Ok(())
}

#[tokio::test]
async fn failed_activation_is_fenced_against_a_late_connected_callback(
) -> Result<(), Box<dyn Error>> {
    let fixture = Fixture::new(DataType::Int32, Southward::default())?;
    let (channel, topology) = desired_topology(9, Status::Enabled);
    let validated = fixture
        .manager
        .validate_staged_topology(topology_input(&channel, &topology))?;
    fixture.manager.revoke_channel_ingress(1)?;
    fixture.manager.stop_revoked_channel(1).await?;
    let prepared = fixture
        .manager
        .prepare_channel_activation(validated, 2, &fixture.bus)
        .await?;
    fixture
        .manager
        .install_channel_activations(
            fixture
                .manager
                .validate_install_batch(vec![prepared])
                .map_err(|rejected| rejected.error)?,
        )
        .map_err(|rejected| rejected.error)?;
    assert!(matches!(
        fixture.manager.start_activated_channel(1, 1).await,
        Err(NGError::DriverError(_))
    ));
    let ingress = fixture
        .manager
        .get_channel(1)
        .map(|channel| Arc::clone(&channel.ingress))
        .ok_or("missing failed channel")?;
    assert!(matches!(
        ingress.on_state(
            &ConnectionState::arc_now(Phase::Connected, 1),
            &fixture.manager.metrics_hub
        ),
        Err(IngressError::ObsoleteGeneration)
    ));
    assert!(fixture
        .manager
        .get_channel(1)
        .ok_or("missing failed channel")?
        .state
        .phase
        .is_failed());
    Ok(())
}

#[tokio::test]
async fn rejected_install_keeps_candidate_owned_until_confirmed_cleanup(
) -> Result<(), Box<dyn Error>> {
    let fixture = Fixture::new(DataType::Int32, Southward::default())?;
    let (channel, topology) = desired_topology(9, Status::Disabled);
    fixture.manager.revoke_channel_ingress(1)?;
    let validated = fixture
        .manager
        .validate_staged_topology(topology_input(&channel, &topology))?;
    let prepared = fixture
        .manager
        .prepare_channel_activation(validated, 2, &fixture.bus)
        .await?;
    let rejected = match fixture.manager.validate_install_batch(vec![prepared]) {
        Err(rejected) => rejected,
        Ok(_) => {
            return Err("unconfirmed old-source shutdown unexpectedly passed preflight".into())
        }
    };
    assert!(matches!(rejected.error, NGError::ConfigurationError(_)));
    assert_eq!(rejected.prepared.len(), 1);
    fixture
        .manager
        .discard_prepared_channel_activations(rejected.prepared)
        .await?;
    assert_eq!(fixture.factory_stops.load(Ordering::Acquire), 1);
    assert!(fixture.manager.runtime.candidates.is_empty());
    assert!(matches!(
        fixture.ingress.generation(),
        Err(IngressError::ObsoleteGeneration)
    ));
    Ok(())
}

#[tokio::test]
async fn failed_candidate_cleanup_retains_unique_owner_and_blocks_new_preparation(
) -> Result<(), Box<dyn Error>> {
    let fixture = Fixture::new(DataType::Int32, Southward::default())?;
    let (channel, topology) = desired_topology(9, Status::Disabled);
    fixture.manager.revoke_channel_ingress(1)?;
    fixture.manager.stop_revoked_channel(1).await?;
    let validated = fixture
        .manager
        .validate_staged_topology(topology_input(&channel, &topology))?;
    let prepared = fixture
        .manager
        .prepare_channel_activation(validated, 2, &fixture.bus)
        .await?;
    let validated = fixture
        .manager
        .validate_staged_topology(topology_input(&channel, &topology))?;
    assert!(matches!(
        fixture
            .manager
            .prepare_channel_activation(validated, 3, &fixture.bus)
            .await,
        Err(NGError::ShutdownError(_))
    ));
    assert_eq!(fixture.factory_calls.load(Ordering::Acquire), 1);
    fixture.factory_fail_stops.store(1, Ordering::Release);
    assert!(matches!(
        fixture
            .manager
            .discard_prepared_channel_activations(vec![prepared])
            .await,
        Err(NGError::ShutdownError(_))
    ));
    assert_eq!(fixture.manager.runtime.candidates.len(), 1);
    let validated = fixture
        .manager
        .validate_staged_topology(topology_input(&channel, &topology))?;
    assert!(matches!(
        fixture
            .manager
            .prepare_channel_activation(validated, 3, &fixture.bus)
            .await,
        Err(NGError::ShutdownError(_))
    ));
    assert!(matches!(
        fixture.manager.remove_revoked_channels(&[1]),
        Err(NGError::ShutdownError(_))
    ));
    assert!(fixture.manager.get_channel(1).is_some());
    fixture
        .manager
        .shutdown(TimeInstant::now() + Duration::from_secs(10))
        .await?;
    assert_eq!(fixture.factory_stops.load(Ordering::Acquire), 2);
    assert!(fixture.manager.runtime.candidates.is_empty());
    assert!(fixture.manager.get_channel(1).is_none());
    Ok(())
}

#[tokio::test]
async fn cancelled_candidate_cleanup_is_quarantined_and_retried_by_shutdown(
) -> Result<(), Box<dyn Error>> {
    let fixture = Fixture::new(DataType::Int32, Southward::default())?;
    let (channel, topology) = desired_topology(9, Status::Disabled);
    fixture.manager.revoke_channel_ingress(1)?;
    fixture.manager.stop_revoked_channel(1).await?;
    let validated = fixture
        .manager
        .validate_staged_topology(topology_input(&channel, &topology))?;
    let prepared = fixture
        .manager
        .prepare_channel_activation(validated, 2, &fixture.bus)
        .await?;
    fixture.factory_stop_delay_ms.store(1000, Ordering::Release);
    assert!(time::timeout(
        Duration::from_millis(1),
        fixture
            .manager
            .discard_prepared_channel_activations(vec![prepared])
    )
    .await
    .is_err());
    assert_eq!(fixture.manager.runtime.candidates.len(), 1);
    fixture.factory_stop_delay_ms.store(0, Ordering::Release);
    fixture
        .manager
        .shutdown(TimeInstant::now() + Duration::from_secs(10))
        .await?;
    assert_eq!(fixture.factory_stops.load(Ordering::Acquire), 2);
    assert!(fixture.manager.runtime.candidates.is_empty());
    Ok(())
}

#[tokio::test]
async fn uninstalled_batch_drop_preserves_driver_and_old_stop_failure_retains_index(
) -> Result<(), Box<dyn Error>> {
    let fixture = Fixture::new(DataType::Int32, Southward::default())?;
    let (channel, topology) = desired_topology(9, Status::Disabled);
    fixture.manager.revoke_channel_ingress(1)?;
    fixture.manager.stop_revoked_channel(1).await?;
    let validated = fixture
        .manager
        .validate_staged_topology(topology_input(&channel, &topology))?;
    let prepared = fixture
        .manager
        .prepare_channel_activation(validated, 2, &fixture.bus)
        .await?;
    let batch = fixture
        .manager
        .validate_install_batch(vec![prepared])
        .map_err(|rejected| rejected.error)?;
    drop(batch);
    assert_eq!(fixture.manager.runtime.candidates.len(), 1);
    assert_eq!(fixture.factory_stops.load(Ordering::Acquire), 0);
    fixture
        .manager
        .stop_quarantined_candidates(TimeInstant::now() + Duration::from_secs(10))
        .await?;
    assert_eq!(fixture.factory_stops.load(Ordering::Acquire), 1);
    let validated = fixture
        .manager
        .validate_staged_topology(topology_input(&channel, &topology))?;
    let prepared = fixture
        .manager
        .prepare_channel_activation(validated, 3, &fixture.bus)
        .await?;
    fixture
        .manager
        .install_channel_activations(
            fixture
                .manager
                .validate_install_batch(vec![prepared])
                .map_err(|rejected| rejected.error)?,
        )
        .map_err(|rejected| rejected.error)?;
    fixture.manager.revoke_channel_ingress(1)?;
    fixture.factory_fail_stops.store(2, Ordering::Release);
    assert!(matches!(
        fixture.manager.stop_revoked_channel(1).await,
        Err(NGError::DriverError(_))
    ));
    let old = fixture
        .manager
        .get_channel(1)
        .map(|channel| channel.clone())
        .ok_or("old candidate missing")?;
    assert!(!old.ingress.shutdown_confirmed()?);
    assert!(matches!(
        fixture.manager.remove_revoked_channels(&[1]),
        Err(NGError::ConfigurationError(_))
    ));
    assert!(matches!(
        fixture
            .manager
            .shutdown(TimeInstant::now() + Duration::from_secs(10))
            .await,
        Err(NGError::ShutdownError(_))
    ));
    assert!(fixture
        .manager
        .get_channel(1)
        .is_some_and(|current| { current.driver.same_instance(&old.driver) }));
    assert!(fixture.manager.get_runtime_point(7).is_some());
    fixture
        .manager
        .shutdown(TimeInstant::now() + Duration::from_secs(10))
        .await?;
    assert!(fixture.manager.get_channel(1).is_none());
    Ok(())
}

#[tokio::test]
async fn removing_a_stopped_channel_prunes_registered_state_and_releases_quota(
) -> Result<(), Box<dyn Error>> {
    let fixture = Fixture::new(DataType::Int32, Southward::default())?;
    fixture.accept(vec![sample(7, NGValue::Int32(1))])?;
    let mut events = fixture.manager.runtime.index.runtime_delta_tx.subscribe();
    fixture.manager.revoke_channel_ingress(1)?;
    fixture.manager.stop_revoked_channel(1).await?;
    fixture.manager.remove_revoked_channels(&[1])?;
    assert!(fixture.manager.get_channel(1).is_none());
    assert!(fixture.manager.get_device(10).is_none());
    assert!(fixture.manager.get_runtime_point(7).is_none());
    assert!(fixture.manager.get_device_snapshot(10).is_none());
    assert_eq!(
        fixture
            .manager
            .runtime
            .ingress_bytes
            .load(Ordering::Acquire),
        0
    );
    let mut removed_point = false;
    let mut removed_device = false;
    while let Ok(event) = events.try_recv() {
        match event {
            RuntimeDelta::PointsChanged { removed, .. } => {
                removed_point |= removed.iter().any(|point| point.id() == 7)
            }
            RuntimeDelta::DevicesChanged { removed, .. } => {
                removed_device |= removed.iter().any(|device| device.id() == 10)
            }
            _ => {}
        }
    }
    assert!(removed_point && removed_device);
    Ok(())
}

#[test]
fn rejected_type_stales_only_the_known_planned_source_and_preserves_evidence(
) -> Result<(), Box<dyn Error>> {
    let fixture = Fixture::new(DataType::Int32, Southward::default())?;
    let mut first = sample(7, NGValue::Int32(1));
    first.source_quality.validity = QualityValidity::Good;
    first.source_time = Some(Utc::now());
    first.source_time_status = SourceTimeStatus::Provided;
    first.origin.source_id = Some(Arc::from("source-a"));
    first.origin.source_epoch = Some(2);
    fixture.accept(vec![first.clone(), sample(8, NGValue::Int32(2))])?;
    fixture.manager.take_pending_canonical_batches();
    let before = fixture
        .manager
        .get_device_snapshot(10)
        .ok_or("missing state")?;
    let charged = fixture
        .manager
        .runtime
        .ingress_bytes
        .load(Ordering::Acquire);
    let mut rejected = first.clone();
    rejected.value = Some(NGValue::String(Arc::from("wrong type")));
    rejected.value_type = Some(DataType::String);
    assert!(matches!(
        fixture.accept(vec![rejected]),
        Err(IngressError::TypeMismatch { point_id: 7 })
    ));
    let snapshot = fixture
        .manager
        .get_device_snapshot(10)
        .ok_or("missing state")?;
    let stored = snapshot.telemetry_entries()[&7].clone();
    assert_eq!(stored.sample.freshness, Freshness::Stale);
    assert_eq!(stored.sample.value, first.value);
    assert_eq!(stored.sample.source_quality, first.source_quality);
    assert_eq!(stored.sample.source_time, first.source_time);
    assert_eq!(stored.sample.received_time, first.received_time);
    assert_eq!(
        stored.last_observed_ms,
        before.telemetry_entries()[&7].last_observed_ms
    );
    assert_eq!(stored.observation_revision, 1);
    assert_eq!(
        snapshot.telemetry_entries()[&8].sample.freshness,
        Freshness::Current
    );
    assert_eq!(
        fixture
            .manager
            .runtime
            .ingress_bytes
            .load(Ordering::Acquire),
        charged
    );
    assert!(!fixture.manager.take_pending_canonical_batches().is_empty());
    first.value = Some(NGValue::Int32(3));
    fixture.accept(vec![first])?;
    assert_eq!(
        fixture
            .manager
            .get_device_snapshot(10)
            .ok_or("missing recovery")?
            .telemetry_entries()[&7]
            .sample
            .freshness,
        Freshness::Current
    );
    Ok(())
}

#[test]
fn budget_rejection_marks_stale_even_when_no_state_bytes_remain() -> Result<(), Box<dyn Error>> {
    let first = sample(7, NGValue::Binary(BinaryValue::from(vec![1; 128])));
    let charged = sample_bytes(&first);
    let fixture = Fixture::new(DataType::Binary, limits(charged, charged, charged)?)?;
    fixture.accept(vec![first.clone()])?;
    assert!(matches!(
        fixture.accept(vec![sample(
            7,
            NGValue::Binary(BinaryValue::from(vec![2; 129]))
        )]),
        Err(IngressError::BudgetExceeded {
            scope: "sample",
            ..
        })
    ));
    let snapshot = fixture
        .manager
        .get_device_snapshot(10)
        .ok_or("missing state")?;
    assert_eq!(snapshot.telemetry_entries()[&7].sample.value, first.value);
    assert_eq!(
        snapshot.telemetry_entries()[&7].sample.freshness,
        Freshness::Stale
    );
    assert_eq!(
        fixture
            .manager
            .runtime
            .ingress_bytes
            .load(Ordering::Acquire),
        charged
    );
    assert_eq!(
        fixture.ingress.retained_budget.used.load(Ordering::Acquire),
        charged
    );
    Ok(())
}

#[test]
fn obsolete_unknown_and_conflicting_sources_cannot_invalidate_current_state(
) -> Result<(), Box<dyn Error>> {
    let fixture = Fixture::new(DataType::Int32, Southward::default())?;
    let old_generation = fixture.ingress.generation()?;
    fixture.phase(Phase::Reconnecting);
    fixture.phase(Phase::Connecting);
    let mut current = sample(7, NGValue::Int32(2));
    current.origin.source_id = Some(Arc::from("source-a"));
    current.origin.source_epoch = Some(2);
    fixture.accept(vec![current.clone()])?;
    let mut bad = current.clone();
    bad.value = Some(NGValue::String(Arc::from("wrong type")));
    bad.value_type = Some(DataType::String);
    assert!(matches!(
        fixture
            .ingress
            .accept(old_generation, &payload(vec![bad.clone()])),
        Err(IngressError::ObsoleteGeneration)
    ));
    for (source, epoch) in [("source-b", 2), ("source-a", 1)] {
        let mut foreign = bad.clone();
        foreign.origin.source_id = Some(Arc::from(source));
        foreign.origin.source_epoch = Some(epoch);
        assert!(matches!(
            fixture.accept(vec![foreign]),
            Err(IngressError::TypeMismatch { .. })
        ));
    }
    assert!(matches!(
        fixture.accept(vec![sample(9, NGValue::Int32(3))]),
        Err(IngressError::UnregisteredPoint { point_id: 9 })
    ));
    let snapshot = fixture
        .manager
        .get_device_snapshot(10)
        .ok_or("missing state")?;
    assert_eq!(
        snapshot.telemetry_entries()[&7].sample.freshness,
        Freshness::Current
    );
    assert_eq!(snapshot.telemetry_entries()[&7].sample.value, current.value);
    assert_eq!(snapshot.telemetry_entries()[&7].revision, 1);
    Ok(())
}

#[test]
fn whole_batch_rejection_marks_matching_planned_points_without_committing_values(
) -> Result<(), Box<dyn Error>> {
    let fixture = Fixture::new(DataType::Int32, Southward::default())?;
    fixture.accept(vec![
        sample(7, NGValue::Int32(1)),
        sample(8, NGValue::Int32(2)),
    ])?;
    assert!(matches!(
        fixture.accept(vec![
            sample(7, NGValue::Int32(9)),
            sample(8, NGValue::String(Arc::from("wrong type")))
        ]),
        Err(IngressError::TypeMismatch { point_id: 8 })
    ));
    let snapshot = fixture
        .manager
        .get_device_snapshot(10)
        .ok_or("missing state")?;
    assert_eq!(
        snapshot.telemetry_entries()[&7].sample.value,
        Some(NGValue::Int32(1))
    );
    assert_eq!(
        snapshot.telemetry_entries()[&8].sample.value,
        Some(NGValue::Int32(2))
    );
    assert_eq!(
        snapshot.telemetry_entries()[&7].sample.freshness,
        Freshness::Stale
    );
    assert_eq!(
        snapshot.telemetry_entries()[&8].sample.freshness,
        Freshness::Stale
    );
    Ok(())
}

#[test]
fn wide_point_definitions_are_rejected_before_factory_creation_or_ingress_revocation(
) -> Result<(), Box<dyn Error>> {
    let fixture = Fixture::new(DataType::Int32, Southward::default())?;
    let generation = fixture.ingress.generation()?;
    for kind in [DataType::Int64, DataType::UInt64, DataType::Int128] {
        for transformed in [false, true] {
            for minimum in [false, true] {
                let (channel, mut topology) = desired_topology(9, Status::Enabled);
                let point = &mut topology[0].1[0];
                if transformed {
                    point.transform.transform_data_type = Some(kind);
                } else {
                    point.data_type = kind;
                }
                if minimum {
                    point.min_value = Some(0.0);
                } else {
                    point.max_value = Some(100.0);
                }
                assert!(matches!(
                    fixture
                        .manager
                        .validate_staged_topology(topology_input(&channel, &topology)),
                    Err(NGError::ConfigurationError(_))
                ));
                assert_eq!(fixture.factory_calls.load(Ordering::Acquire), 0);
                assert_eq!(fixture.ingress.generation()?, generation);
            }
        }
    }
    Ok(())
}

#[test]
fn wide_action_definitions_require_exact_bounds_before_the_candidate_can_be_published(
) -> Result<(), Box<dyn Error>> {
    let fixture = Fixture::new(DataType::Int32, Southward::default())?;
    let generation = fixture.ingress.generation()?;
    for kind in [DataType::Int64, DataType::UInt64, DataType::Int128] {
        for transformed in [false, true] {
            let (channel, mut topology) = desired_topology(9, Status::Enabled);
            let parameter = Parameter {
                name: "setpoint".into(),
                key: "setpoint".into(),
                required: true,
                default_value: None,
                data_type: if transformed { DataType::Int32 } else { kind },
                transform_data_type: transformed.then_some(kind),
                min_value: None,
                max_value: Some(100.0),
                transform_scale: None,
                transform_offset: None,
                transform_negate: false,
                driver_config: serde_json::json!({}),
            };
            topology[0].2.push(ActionModel {
                target: ng_gateway_models::control::method::ActionTarget::Parameters,
                id: 4,
                device_id: 10,
                name: "bounded action".into(),
                command: "bounds-fixture".into(),
                inputs: vec![parameter.into()],
            });
            assert!(matches!(
                fixture
                    .manager
                    .validate_staged_topology(topology_input(&channel, &topology)),
                Err(NGError::ConfigurationError(_))
            ));
            assert_eq!(fixture.factory_calls.load(Ordering::Acquire), 0);
            assert_eq!(fixture.ingress.generation()?, generation);
            // The same wide definition without lossy bounds remains a valid configuration.
            topology[0].2[0].inputs[0].max_value = None;
            fixture
                .manager
                .validate_staged_topology(topology_input(&channel, &topology))?;
        }
    }
    Ok(())
}

#[test]
fn wide_action_defaults_are_validated_before_any_driver_owner_is_created(
) -> Result<(), Box<dyn Error>> {
    let fixture = Fixture::new(DataType::Int32, Southward::default())?;
    for kind in [DataType::Int64, DataType::UInt64, DataType::Int128] {
        let (channel, mut topology) = desired_topology(9, Status::Enabled);
        topology[0].2.push(ActionModel {
            target: ng_gateway_models::control::method::ActionTarget::Parameters,
            id: 4,
            device_id: 10,
            name: "wide default".into(),
            command: "bounds-fixture".into(),
            inputs: vec![Parameter {
                name: "setpoint".into(),
                key: "setpoint".into(),
                data_type: kind,
                required: false,
                default_value: Some(serde_json::json!(9007199254740993_u64)),
                min_value: None,
                max_value: None,
                transform_data_type: None,
                transform_scale: None,
                transform_offset: None,
                transform_negate: false,
                driver_config: serde_json::json!({}),
            }
            .into()],
        });
        assert!(matches!(
            fixture
                .manager
                .validate_staged_topology(topology_input(&channel, &topology)),
            Err(NGError::ConfigurationError(_))
        ));
        assert_eq!(fixture.factory_calls.load(Ordering::Acquire), 0);
        topology[0].2[0].inputs[0].default_value = Some(serde_json::json!("9007199254740993"));
        fixture
            .manager
            .validate_staged_topology(topology_input(&channel, &topology))?;
    }
    Ok(())
}

#[test]
fn current_session_can_mark_the_same_sources_previous_observation_stale_without_restamping_it(
) -> Result<(), Box<dyn Error>> {
    let fixture = Fixture::new(DataType::Int32, Southward::default())?;
    let mut observed = sample(7, NGValue::Int32(27));
    observed.origin.source_id = Some(Arc::from("mms:IED/LD/LN.ST.value"));
    observed.origin.source_epoch = Some(3);
    observed.source_quality.validity = QualityValidity::Questionable;
    observed.source_time = Some(Utc::now());
    observed.source_time_status = SourceTimeStatus::Provided;
    fixture.accept(vec![observed])?;
    let before = fixture
        .manager
        .get_device_snapshot(10)
        .ok_or("missing observation")?
        .telemetry_entries()[&7]
        .clone();
    let previous_generation = fixture.ingress.generation()?;
    fixture.phase(Phase::Reconnecting);
    fixture.phase(Phase::Connecting);
    let mut stale = PointSample::uninitialized(7, Arc::from("point-7"), Utc::now());
    stale.freshness = Freshness::Stale;
    stale.origin.source_id = before.sample.origin.source_id.clone();
    stale.origin.source_epoch = before.sample.origin.source_epoch;
    assert!(matches!(
        fixture
            .ingress
            .accept(previous_generation, &payload(vec![stale.clone()])),
        Err(IngressError::ObsoleteGeneration)
    ));
    fixture.accept(vec![stale.clone()])?;
    let after = fixture
        .manager
        .get_device_snapshot(10)
        .ok_or("missing observation")?
        .telemetry_entries()[&7]
        .clone();
    assert_eq!(after.sample.value, before.sample.value);
    assert_eq!(after.sample.source_time, before.sample.source_time);
    assert_eq!(after.sample.source_quality, before.sample.source_quality);
    assert_eq!(after.sample.origin, before.sample.origin);
    assert_eq!(after.observation_revision, before.observation_revision);
    assert_eq!(after.sample.freshness, Freshness::Stale);
    assert!(after.revision > before.revision);
    stale.freshness = Freshness::Current;
    assert!(matches!(
        fixture.accept(vec![stale]),
        Err(IngressError::InvalidSample { .. })
    ));
    assert_eq!(
        fixture
            .manager
            .get_device_snapshot(10)
            .ok_or("missing state")?
            .telemetry_entries()[&7]
            .sample
            .freshness,
        Freshness::Stale
    );
    Ok(())
}

#[test]
fn reconnect_freshness_cannot_cross_a_source_binding_or_model_epoch() -> Result<(), Box<dyn Error>>
{
    let fixture = Fixture::new(DataType::Int32, Southward::default())?;
    let mut value = sample(7, NGValue::Int32(9));
    value.origin.source_id = Some(Arc::from("source-a"));
    value.origin.source_epoch = Some(3);
    fixture.accept(vec![value])?;
    fixture.phase(Phase::Reconnecting);
    fixture.phase(Phase::Connecting);
    for (source, epoch) in [("source-b", 3), ("source-a", 4)] {
        let mut marker = PointSample::uninitialized(7, Arc::from("point-7"), Utc::now());
        marker.freshness = Freshness::Stale;
        marker.origin.source_id = Some(Arc::from(source));
        marker.origin.source_epoch = Some(epoch);
        assert!(matches!(
            fixture.accept(vec![marker]),
            Err(IngressError::InvalidSample { .. })
        ));
    }
    let state = fixture
        .manager
        .get_device_snapshot(10)
        .ok_or("missing state")?;
    assert_eq!(
        state.telemetry_entries()[&7].sample.value,
        Some(NGValue::Int32(9))
    );
    assert_eq!(
        state.telemetry_entries()[&7].sample.freshness,
        Freshness::Recovering
    );
    Ok(())
}

#[test]
fn collection_expired_before_admission_still_has_a_host_failure_owner() -> Result<(), Box<dyn Error>>
{
    let fixture = Fixture::new(DataType::UInt16, Southward::default())?;
    fixture.accept(vec![
        sample(7, NGValue::UInt16(1)),
        sample(8, NGValue::UInt16(2)),
    ])?;
    let attempt = fixture.ingress.begin_collection(
        fixture.ingress.generation()?,
        fixture.coverage(fixture.manager.runtime.pending_ingress.sdk().clone())?,
        Instant::now(),
        CancellationToken::new(),
    )?;
    assert!(attempt.context().remaining().is_err());
    drop(attempt);
    let snapshot = fixture
        .manager
        .get_device_snapshot(10)
        .ok_or("missing snapshot")?;
    assert_eq!(
        snapshot.telemetry_entries()[&7].sample.value,
        Some(NGValue::UInt16(1))
    );
    assert_eq!(
        snapshot.telemetry_entries()[&7].sample.freshness,
        Freshness::Stale
    );
    assert_eq!(
        snapshot.telemetry_entries()[&8].sample.freshness,
        Freshness::Stale
    );
    Ok(())
}

/// Metadata denial must record freshness without allocating an unadmitted plan,
/// invalidate older attempts, and permit later observations and collection recovery.
#[test]
fn collection_metadata_denial_stales_coverage_fences_old_results_and_recovers(
) -> Result<(), Box<dyn Error>> {
    let fixture = Fixture::new(DataType::UInt16, Southward::default())?;
    fixture.accept(vec![
        sample(7, NGValue::UInt16(1)),
        sample(8, NGValue::UInt16(2)),
    ])?;
    let runtime = &fixture.manager.runtime;
    let budget = runtime.pending_ingress.host().clone();
    let device = runtime
        .index
        .devices
        .get(&10)
        .map(|device| Arc::clone(&device.config))
        .ok_or("missing configured device")?;
    let points = runtime
        .index
        .device_points_slice(10)
        .ok_or("missing configured points")?;
    let items = [(device, points)];
    let old = fixture.ingress.begin_collection(
        fixture.ingress.generation()?,
        fixture.ingress.collection_plan(
            &items,
            #[cfg(ng_measurement)]
            None,
        )?,
        Instant::now() + Duration::from_secs(2),
        CancellationToken::new(),
    )?;
    let mut output = CollectionOutput::new(old.context(), iter::once((10, "device")), 0)?;
    output.project(7, 0, |point| {
        Ok(Some(PointSample::observed(
            point.point_id,
            Arc::clone(&point.point_key),
            NGValue::UInt16(9),
            Utc::now(),
        )))
    })?;
    let old_result = output.finish(Utc::now())?;
    let occupied = budget
        .reserve(budget.limit() - budget.used_bytes())
        .ok_or("remaining metadata capacity denied")?;
    assert!(matches!(
        fixture.ingress.collection_plan(
            &items,
            #[cfg(ng_measurement)]
            None,
        ),
        Err(IngressError::BudgetExceeded {
            scope: "collection metadata",
            ..
        })
    ));
    assert_eq!(budget.used_bytes(), budget.limit());
    {
        let state = fixture
            .manager
            .get_device_snapshot(10)
            .ok_or("missing rejected-plan state")?;
        assert_eq!(
            state.telemetry_entries()[&7].sample.value,
            Some(NGValue::UInt16(1))
        );
        assert_eq!(
            state.telemetry_entries()[&7].sample.freshness,
            Freshness::Stale
        );
        assert_eq!(
            state.telemetry_entries()[&8].sample.freshness,
            Freshness::Stale
        );
    }
    drop(occupied);
    fixture.accept(vec![
        sample(7, NGValue::UInt16(4)),
        sample(8, NGValue::UInt16(5)),
    ])?;
    assert!(matches!(
        old.finish(old_result),
        Err(IngressError::ObsoleteCollection)
    ));
    {
        let state = fixture
            .manager
            .get_device_snapshot(10)
            .ok_or("missing newer observation")?;
        assert_eq!(
            state.telemetry_entries()[&7].sample.value,
            Some(NGValue::UInt16(4))
        );
        assert_eq!(
            state.telemetry_entries()[&7].sample.freshness,
            Freshness::Current
        );
        assert_eq!(
            state.telemetry_entries()[&8].sample.freshness,
            Freshness::Current
        );
    }
    let recovered = fixture.ingress.begin_collection(
        fixture.ingress.generation()?,
        fixture.ingress.collection_plan(
            &items,
            #[cfg(ng_measurement)]
            None,
        )?,
        Instant::now() + Duration::from_secs(2),
        CancellationToken::new(),
    )?;
    let mut output = CollectionOutput::new(recovered.context(), iter::once((10, "device")), 0)?;
    for id in [7, 8] {
        output.project(id, 0, |point| {
            Ok(Some(PointSample::observed(
                point.point_id,
                Arc::clone(&point.point_key),
                NGValue::UInt16(6),
                Utc::now(),
            )))
        })?;
    }
    assert_eq!(
        recovered
            .finish(output.finish(Utc::now())?)?
            .accepted_samples,
        2
    );
    {
        let state = fixture
            .manager
            .get_device_snapshot(10)
            .ok_or("missing recovered collection state")?;
        for id in [7, 8] {
            assert_eq!(
                state.telemetry_entries()[&id].sample.value,
                Some(NGValue::UInt16(6))
            );
            assert_eq!(
                state.telemetry_entries()[&id].sample.freshness,
                Freshness::Current
            );
        }
    }
    assert!(
        budget.used_bytes() > fixture.retained_baseline_bytes(),
        "session lost retained registry admission"
    );
    fixture
        .ingress
        .retire_generation(fixture.ingress.generation()?)?;
    assert_eq!(budget.used_bytes(), fixture.retained_baseline_bytes());
    Ok(())
}

#[test]
fn collection_plan_from_another_gateway_budget_cannot_register_an_attempt(
) -> Result<(), Box<dyn Error>> {
    let fixture = Fixture::new(DataType::UInt16, Southward::default())?;
    let root27 = AdmissionByteBudget::control_bytes().expect("test root layout");
    let foreign = AdmissionByteBudget::try_new(root27.checked_add(8192).expect("test quota total"))
        .expect("test budget admission");
    let plan = fixture.coverage(foreign.clone())?;
    assert!(matches!(
        fixture.ingress.begin_collection(
            fixture.ingress.generation()?,
            plan,
            Instant::now() + Duration::from_secs(1),
            CancellationToken::new(),
        ),
        Err(IngressError::Unavailable)
    ));
    assert_eq!(foreign.used_bytes(), root27);
    assert_eq!(
        fixture.manager.runtime.pending_ingress.host().used_bytes(),
        fixture.retained_baseline_bytes()
    );
    Ok(())
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[path = "iec61850_native.rs"]
mod iec61850_native_tests;

/// Repeated successful reads update reception and exported data time without inventing state changes.
#[test]
fn repeated_collection_retains_state_clock_and_refreshes_observation_clock(
) -> Result<(), Box<dyn Error>> {
    let fixture = Fixture::new(DataType::Int32, Southward::default())?;
    let mut feed = fixture.manager.subscribe_observations(1, 2, 64 * 1024)?;
    let first = sample(7, NGValue::Int32(51));
    fixture.accept(vec![first.clone()])?;
    let before = fixture
        .manager
        .get_device_snapshot(10)
        .ok_or("missing first observation")?;
    let mut next = first.clone();
    let received = first.received_time.ok_or("missing receipt")? + ChronoDuration::seconds(10);
    next.received_time = Some(received);
    next.state_changed_at = received;
    fixture.accept(vec![next])?;
    let after = fixture
        .manager
        .get_device_snapshot(10)
        .ok_or("missing repeated observation")?;
    let mut versions = Vec::new();
    for _ in 0..2 {
        let Some(ObservationEvent::Batch(frame)) = block_on(feed.recv()) else {
            return Err("accepted observation missing".into());
        };
        versions.push(frame.version);
        assert_eq!(
            frame.samples().next().map(|(_, _, sample)| sample.value),
            Some(Some(NGValue::Int32(51)))
        );
    }
    assert!(versions[0] < versions[1]);
    let old = before.telemetry_entries()[&7].clone();
    let new = after.telemetry_entries()[&7].clone();
    assert_eq!(new.sample.value, old.sample.value);
    assert_eq!(new.sample.source_time, None);
    assert_eq!(new.sample.received_time, Some(received));
    assert_eq!(new.sample.state_changed_at, old.sample.state_changed_at);
    assert_eq!(new.revision, old.revision);
    assert!(new.observation_revision > old.observation_revision);
    let wire = serde_json::to_value(&new.sample)?;
    assert_eq!(wire["dataTime"]["origin"], "gatewayReceived");
    assert_eq!(wire["dataTime"]["time"], serde_json::to_value(received)?);
    assert_eq!(wire["sourceTimeStatus"], "notProvided");
    Ok(())
}

#[test]
fn activation_replacement_pins_the_old_view_and_fences_its_pending_send(
) -> Result<(), Box<dyn Error>> {
    let fixture = Fixture::new(DataType::Int32, Southward::default())?;
    fixture.accept(vec![sample(7, NGValue::Int32(19))])?;
    let manager = &fixture.manager;
    let Some(DeviceObservation::Snapshot(before)) = manager.observe_device(10, None) else {
        return Err("missing activated snapshot".into());
    };
    let old = ObservationBinding::Device {
        id: 10,
        generation: before.activation_generation(),
    };
    let mut sends = 0;
    assert!(manager.admit_current(&[old], &mut || sends += 1));
    fixture.sync_state_store()?;
    let Some(DeviceObservation::Snapshot(after)) = manager.observe_device(10, None) else {
        return Err("missing replacement generation".into());
    };
    assert!(after.activation_generation() > before.activation_generation());
    assert_eq!(before.scope_count(SnapshotScope::Telemetry), 1);
    assert!(!manager.admit_current(&[old], &mut || sends += 1));
    assert!(manager.admit_current(
        &[ObservationBinding::Device {
            id: 10,
            generation: after.activation_generation()
        }],
        &mut || sends += 1
    ));
    assert_eq!(sends, 2);
    Ok(())
}

#[test]
fn observation_gap_follows_its_accepted_prefix_and_held_frames_consume_capacity(
) -> Result<(), Box<dyn Error>> {
    let fixture = Fixture::new(DataType::Int32, Southward::default())?;
    let mut feed = fixture.manager.subscribe_observations(1, 1, 64 * 1024)?;
    fixture.accept(vec![sample(7, NGValue::Int32(1))])?;
    fixture.accept(vec![sample(7, NGValue::Int32(2))])?;
    let Some(ObservationEvent::Batch(held)) = block_on(feed.recv()) else {
        return Err("missing prefix".into());
    };
    assert!(matches!(
        block_on(feed.recv()),
        Some(ObservationEvent::CoverageGap(1))
    ));
    fixture.accept(vec![sample(7, NGValue::Int32(3))])?;
    assert!(matches!(
        block_on(feed.recv()),
        Some(ObservationEvent::CoverageGap(2))
    ));
    drop(held);
    fixture.accept(vec![sample(7, NGValue::Int32(4))])?;
    assert!(matches!(
        block_on(feed.recv()),
        Some(ObservationEvent::Batch(_))
    ));
    Ok(())
}

/// Partial reports can explicitly clear old source time, and malformed replacements never publish.
#[test]
fn partial_source_time_unavailability_is_explicit_and_invalid_evidence_is_rejected(
) -> Result<(), Box<dyn Error>> {
    let fixture = Fixture::new(DataType::Int32, Southward::default())?;
    let generation = fixture.ingress.generation()?;
    let mut first = sample(7, NGValue::Int32(51))
        .with_source_time(Some(Utc::now() - ChronoDuration::seconds(10)));
    first.origin = source_origin(generation);
    fixture.accept(vec![first.clone()])?;
    let mut patch = point_patch(7, generation);
    patch.source_time = Some(SourceTimeUpdate::Unavailable(
        SourceTimeStatus::Uninterpreted,
    ));
    fixture
        .ingress
        .accept_patches(generation, &[patch.clone()])?;
    let before = fixture
        .manager
        .get_device_snapshot(10)
        .ok_or("missing cleared timestamp")?;
    assert_eq!(before.telemetry_entries()[&7].sample.source_time, None);
    assert_eq!(
        before.telemetry_entries()[&7].sample.source_time_status,
        SourceTimeStatus::Uninterpreted
    );
    assert_eq!(before.telemetry_entries()[&7].sample.value, first.value);
    patch.source_time = Some(SourceTimeUpdate::Unavailable(SourceTimeStatus::Provided));
    assert!(matches!(
        fixture.ingress.accept_patches(generation, &[patch]),
        Err(IngressError::InvalidSample { point_id: 7, .. })
    ));
    let after = fixture
        .manager
        .get_device_snapshot(10)
        .ok_or("missing retained timestamp")?;
    assert_eq!(
        after.telemetry_entries()[&7].sample.received_time,
        before.telemetry_entries()[&7].sample.received_time
    );
    assert_eq!(
        after.telemetry_entries()[&7].sample.source_time_status,
        before.telemetry_entries()[&7].sample.source_time_status
    );
    Ok(())
}

/// A producer cannot replace the host publication clock with an arbitrary processing timestamp.
#[test]
fn host_publication_owns_state_change_time_without_replacing_reception(
) -> Result<(), Box<dyn Error>> {
    let fixture = Fixture::new(DataType::Int32, Southward::default())?;
    let received = DateTime::UNIX_EPOCH + ChronoDuration::days(20_000);
    let forged = received + ChronoDuration::days(100_000);
    let mut observation =
        PointSample::observed(7, Arc::from("point-7"), NGValue::Int32(51), received);
    observation.state_changed_at = forged;
    let before = Utc::now() - ChronoDuration::seconds(1);
    fixture.accept(vec![observation])?;
    let after = Utc::now() + ChronoDuration::seconds(1);
    let snapshot = fixture
        .manager
        .get_device_snapshot(10)
        .ok_or("missing publication")?;
    let sample = snapshot.telemetry_entries()[&7].sample.clone();
    assert_eq!(sample.received_time, Some(received));
    assert!(sample.state_changed_at >= before && sample.state_changed_at <= after);
    assert_ne!(sample.state_changed_at, forged);
    assert_ne!(sample.state_changed_at, received);
    Ok(())
}

/// A persistent source must size the complete binary working footprint from
/// its first baseline, so an identical next observation needs no additional credit.
#[test]
fn source_work_reuses_its_binary_working_bound_after_the_first_baseline(
) -> Result<(), Box<dyn Error>> {
    let fixture = Fixture::new(DataType::Binary, Southward::default())?;
    let budget = fixture.manager.runtime.pending_ingress.sdk().clone();
    let generation = fixture.ingress.generation()?;
    let mut work = IngressWork::new(generation, &budget);
    let data = payload(vec![sample(
        7,
        NGValue::Binary(BinaryValue::from(vec![4u8, 2])),
    )]);
    fixture
        .ingress
        .accept_with_work(generation, &data, None, &mut work)?;
    let first_bound = work.reserved_bytes();
    assert!(first_bound > 0);
    assert_eq!(
        budget.used_bytes(),
        first_bound + fixture.retained_baseline_bytes()
    );
    let occupied = budget
        .reserve(budget.limit() - budget.used_bytes())
        .ok_or("remaining work quota")?;
    let result = fixture
        .ingress
        .accept_with_work(generation, &data, None, &mut work);
    assert!(
        result.is_ok(),
        "unchanged binary source required new host working credit: {result:?}"
    );
    assert_eq!(work.reserved_bytes(), first_bound);
    assert_eq!(budget.used_bytes(), budget.limit());
    let snapshot = fixture
        .manager
        .get_device_snapshot(10)
        .ok_or("missing binary source baseline")?;
    assert_eq!(
        snapshot.telemetry_entries()[&7].sample.value,
        Some(NGValue::Binary(BinaryValue::from(vec![4u8, 2])))
    );
    assert_eq!(
        snapshot.telemetry_entries()[&7].sample.freshness,
        Freshness::Current
    );
    drop(occupied);
    drop(work);
    assert_eq!(budget.used_bytes(), fixture.retained_baseline_bytes());
    Ok(())
}

/// An admitted expected plan does not authorize an unadmitted attempt registry.
#[test]
fn collection_fence_registration_requires_its_own_admission() -> Result<(), Box<dyn Error>> {
    let fixture = Fixture::new(DataType::UInt16, Southward::default())?;
    fixture.accept(vec![
        sample(7, NGValue::UInt16(1)),
        sample(8, NGValue::UInt16(2)),
    ])?;
    let budget = fixture.manager.runtime.pending_ingress.sdk().clone();
    let plan = fixture.coverage(budget.clone())?;
    let occupied = budget
        .reserve(budget.limit() - budget.used_bytes())
        .ok_or("remaining fence capacity denied")?;
    let result = fixture.ingress.begin_collection(
        fixture.ingress.generation()?,
        plan,
        Instant::now() + Duration::from_secs(1),
        CancellationToken::new(),
    );
    assert!(
        matches!(
            result,
            Err(IngressError::BudgetExceeded {
                scope: "collection fences",
                ..
            })
        ),
        "collection registered point attempt fences without any pending byte admission"
    );
    assert_eq!(
        budget.used_bytes(),
        occupied.bytes() + fixture.retained_baseline_bytes()
    );
    drop(occupied);
    assert_eq!(budget.used_bytes(), fixture.retained_baseline_bytes());
    let state = fixture
        .manager
        .get_device_snapshot(10)
        .ok_or("missing failed fence state")?;
    assert_eq!(
        state.telemetry_entries()[&7].sample.value,
        Some(NGValue::UInt16(1))
    );
    assert_eq!(
        state.telemetry_entries()[&7].sample.freshness,
        Freshness::Stale
    );
    assert_eq!(
        state.telemetry_entries()[&8].sample.freshness,
        Freshness::Stale
    );
    Ok(())
}

/// Registry descriptor capacity stays charged while the real session retains it.
#[test]
fn collection_fence_capacity_stays_owned_until_session_reset() -> Result<(), Box<dyn Error>> {
    let fixture = Fixture::new(DataType::UInt16, Southward::default())?;
    let budget = fixture.manager.runtime.pending_ingress.sdk().clone();
    let plan = fixture.coverage(budget.clone())?;
    let metadata = plan.retained_bytes();
    let attempt = fixture.ingress.begin_collection(
        fixture.ingress.generation()?,
        plan,
        Instant::now() + Duration::from_secs(1),
        CancellationToken::new(),
    )?;
    assert!(
        budget.used_bytes() > metadata + fixture.retained_baseline_bytes(),
        "live collection fence descriptors had no admitted byte owner"
    );
    drop(attempt);
    assert!(
        budget.used_bytes() > fixture.retained_baseline_bytes(),
        "session retained registry capacity after returning all its credit"
    );
    fixture.phase(Phase::Reconnecting);
    fixture.phase(Phase::Connecting);
    assert_eq!(budget.used_bytes(), fixture.retained_baseline_bytes());
    Ok(())
}

/// An existing plan and fence table do not admit another cancellation owner.
#[test]
fn collection_cancellation_requires_admission_after_fences_are_prepared(
) -> Result<(), Box<dyn Error>> {
    let fixture = Fixture::new(DataType::UInt16, Southward::default())?;
    fixture.accept(vec![
        sample(7, NGValue::UInt16(1)),
        sample(8, NGValue::UInt16(2)),
    ])?;
    let budget = fixture.manager.runtime.pending_ingress.sdk().clone();
    let plan = fixture.coverage(budget.clone())?;
    let first = fixture.ingress.begin_collection(
        fixture.ingress.generation()?,
        Arc::clone(&plan),
        Instant::now() + Duration::from_secs(1),
        CancellationToken::new(),
    )?;
    drop(first);
    let occupied = budget
        .reserve(budget.limit() - budget.used_bytes())
        .ok_or("remaining cancellation capacity denied")?;
    let result = fixture.ingress.begin_collection(
        fixture.ingress.generation()?,
        Arc::clone(&plan),
        Instant::now() + Duration::from_secs(1),
        CancellationToken::new(),
    );
    assert!(
        matches!(result, Err(IngressError::BudgetExceeded { .. })),
        "a new cancellation owner was created without any byte admission"
    );
    drop(result);
    drop(occupied);
    let state = fixture
        .manager
        .get_device_snapshot(10)
        .ok_or("missing rejected cancellation state")?;
    assert_eq!(
        state.telemetry_entries()[&7].sample.value,
        Some(NGValue::UInt16(1))
    );
    assert_eq!(
        state.telemetry_entries()[&7].sample.freshness,
        Freshness::Stale
    );
    assert_eq!(
        state.telemetry_entries()[&8].sample.freshness,
        Freshness::Stale
    );
    drop(state);
    let recovered = fixture.ingress.begin_collection(
        fixture.ingress.generation()?,
        plan,
        Instant::now() + Duration::from_secs(1),
        CancellationToken::new(),
    )?;
    let mut output = CollectionOutput::new(recovered.context(), iter::once((10, "device")), 0)?;
    for id in [7, 8] {
        output.project(id, 0, |point| {
            Ok(Some(PointSample::observed(
                point.point_id,
                Arc::clone(&point.point_key),
                NGValue::UInt16(9),
                Utc::now(),
            )))
        })?;
    }
    let receipt = recovered.finish(output.finish(Utc::now())?)?;
    assert_eq!(receipt.accepted_samples, 2);
    assert_eq!(receipt.failed_points, 0);
    let state = fixture
        .manager
        .get_device_snapshot(10)
        .ok_or("missing recovered cancellation state")?;
    for id in [7, 8] {
        assert_eq!(
            state.telemetry_entries()[&id].sample.value,
            Some(NGValue::UInt16(9))
        );
        assert_eq!(
            state.telemetry_entries()[&id].sample.freshness,
            Freshness::Current
        );
    }
    Ok(())
}

/// Native work can retain cancellation after host disposition and session reset.
#[test]
fn collection_cancellation_credit_survives_the_last_native_signal() -> Result<(), Box<dyn Error>> {
    let fixture = Fixture::new(DataType::UInt16, Southward::default())?;
    let budget = fixture.manager.runtime.pending_ingress.host().clone();
    let attempt = fixture.ingress.begin_collection(
        fixture.ingress.generation()?,
        fixture.coverage(fixture.manager.runtime.pending_ingress.sdk().clone())?,
        Instant::now() + Duration::from_secs(1),
        CancellationToken::new(),
    )?;
    let native_signal = attempt.context().cancellation().clone();
    drop(attempt);
    assert!(native_signal.is_cancelled());
    fixture.phase(Phase::Reconnecting);
    fixture.phase(Phase::Connecting);
    assert!(
        budget.used_bytes() > fixture.retained_baseline_bytes(),
        "native cancellation allocation outlived all its admission credit"
    );
    drop(native_signal);
    assert_eq!(budget.used_bytes(), fixture.retained_baseline_bytes());
    Ok(())
}

/// Metrics count one device once across multiple envelopes/patches, including
/// rejected observations while all remaining transient credit is occupied.
#[test]
fn channel_snapshot_uses_the_installed_name_and_registered_counters() -> Result<(), Box<dyn Error>>
{
    let fixture = Fixture::new(DataType::Int32, Southward::default())?;
    fixture.ingress.prom.record_collect_success(7, 0.3);
    let channel = fixture
        .manager
        .get_channel_snapshot(1)
        .ok_or("missing channel")?;
    assert_eq!(channel.driver_name, "Fixture driver");
    assert_eq!(channel.metrics.point_read_success_total, 7);
    Ok(())
}

#[test]
fn configured_report_metrics_deduplicate_full_patch_and_dropped_batches(
) -> Result<(), Box<dyn Error>> {
    let fixture = Fixture::new(DataType::Int32, Southward::default())?;
    let generation = fixture.ingress.generation()?;
    assert!(fixture.ingress.prom.snapshot_device_metrics(10).is_none());
    let make = |id, value| {
        let mut value = sample(id, NGValue::Int32(value));
        value.origin = source_origin(generation);
        NorthwardData::Telemetry(TelemetryData::new(10, "device", vec![value]))
    };
    let data = [make(7, 1), make(8, 2)];
    fixture.ingress.accept(generation, &data)?;
    assert_eq!(
        fixture
            .ingress
            .prom
            .snapshot_device_metrics(10)
            .ok_or("missing successful report metrics")?
            .report_success_total,
        1
    );
    let mut first = point_patch(7, generation);
    first.value = Some(NGValue::Int32(3));
    let mut second = point_patch(8, generation);
    second.value = Some(NGValue::Int32(4));
    fixture
        .ingress
        .accept_patches(generation, &[first, second])?;
    assert_eq!(
        fixture
            .ingress
            .prom
            .snapshot_device_metrics(10)
            .ok_or("missing patch metrics")?
            .report_success_total,
        2
    );
    let budget = fixture.manager.runtime.pending_ingress.host().clone();
    let occupied = budget
        .reserve(budget.limit() - budget.used_bytes())
        .ok_or("remaining report quota")?;
    assert!(matches!(
        fixture
            .ingress
            .accept(generation, &[make(7, 5), make(8, 6)]),
        Err(IngressError::BudgetExceeded { .. })
    ));
    assert_eq!(budget.used_bytes(), budget.limit());
    let failed = fixture
        .ingress
        .prom
        .snapshot_device_metrics(10)
        .ok_or("missing failed report metrics")?;
    assert_eq!(failed.report_fail_total, 1);
    assert_eq!(failed.report_dropped_total, 1);
    drop(occupied);
    assert_eq!(budget.used_bytes(), fixture.retained_baseline_bytes());
    fixture
        .ingress
        .accept(generation, &[make(7, 7), make(8, 8)])?;
    assert_eq!(
        fixture
            .ingress
            .prom
            .snapshot_device_metrics(10)
            .ok_or("missing recovered report metrics")?
            .report_success_total,
        3
    );
    assert_eq!(budget.used_bytes(), fixture.retained_baseline_bytes());
    Ok(())
}

/// Pressure on one source cannot withdraw an independent source sharing its channel.
#[test]
fn partial_quota_rejection_stales_only_the_matching_source() -> Result<(), Box<dyn Error>> {
    let fixture = Fixture::new(DataType::Int32, Southward::default())?;
    let generation = fixture.ingress.generation()?;
    let mut first = sample(7, NGValue::Int32(7));
    first.origin = source_origin(generation);
    let mut other = sample(8, NGValue::Int32(8));
    other.origin = source_origin(generation);
    other.origin.source_id = Some(Arc::from("independent-report-source"));
    other.origin.source_epoch = Some(2);
    fixture.accept(vec![first, other])?;
    let before = fixture
        .manager
        .get_device_snapshot(10)
        .ok_or("missing independent baseline")?;
    let budget = fixture.manager.runtime.pending_ingress.host().clone();
    let occupied = budget
        .reserve(budget.limit() - budget.used_bytes())
        .ok_or("remaining patch quota")?;
    let mut patch = point_patch(7, generation);
    patch.value = Some(NGValue::Int32(70));
    assert!(matches!(
        fixture
            .ingress
            .accept_patches(generation, slice::from_ref(&patch)),
        Err(IngressError::BudgetExceeded { .. })
    ));
    let after = fixture
        .manager
        .get_device_snapshot(10)
        .ok_or("missing rejected patch state")?;
    assert_eq!(
        after.telemetry_entries()[&7].sample.value,
        Some(NGValue::Int32(7))
    );
    assert_eq!(
        after.telemetry_entries()[&7].sample.freshness,
        Freshness::Stale
    );
    assert_eq!(
        after.telemetry_entries()[&8].sample.freshness,
        Freshness::Current,
        "one source patch quota rejection invalidated an unrelated active source"
    );
    assert_eq!(
        after.telemetry_entries()[&8].sample,
        before.telemetry_entries()[&8].sample
    );
    drop(occupied);
    assert_eq!(budget.used_bytes(), fixture.retained_baseline_bytes());
    let mut recovered = sample(7, NGValue::Int32(71));
    recovered.origin = source_origin(generation);
    fixture.accept(vec![recovered])?;
    fixture
        .ingress
        .accept_patches(generation, slice::from_ref(&patch))?;
    let recovered = fixture
        .manager
        .get_device_snapshot(10)
        .ok_or("missing patch recovery")?;
    assert_eq!(
        recovered.telemetry_entries()[&7].sample.value,
        Some(NGValue::Int32(70))
    );
    assert_eq!(
        recovered.telemetry_entries()[&8].sample,
        before.telemetry_entries()[&8].sample
    );
    assert_eq!(budget.used_bytes(), fixture.retained_baseline_bytes());
    Ok(())
}

/// A foreign source epoch never gains freshness authority by exhausting admission.
#[test]
fn partial_quota_rejection_never_invalidates_a_foreign_source_epoch() -> Result<(), Box<dyn Error>>
{
    let fixture = Fixture::new(DataType::Int32, Southward::default())?;
    let generation = fixture.ingress.generation()?;
    let mut baseline = sample(7, NGValue::Int32(7));
    baseline.origin = source_origin(generation);
    fixture.accept(vec![baseline])?;
    let before = fixture
        .manager
        .get_device_snapshot(10)
        .ok_or("missing source baseline")?;
    let budget = fixture.manager.runtime.pending_ingress.host().clone();
    let occupied = budget
        .reserve(budget.limit() - budget.used_bytes())
        .ok_or("remaining foreign patch quota")?;
    let mut patch = point_patch(7, generation);
    patch.origin.source_epoch = Some(99);
    patch.value = Some(NGValue::Int32(99));
    assert!(fixture
        .ingress
        .accept_patches(generation, slice::from_ref(&patch))
        .is_err());
    let after = fixture
        .manager
        .get_device_snapshot(10)
        .ok_or("missing refused source state")?;
    assert_eq!(
        after.telemetry_entries()[&7].sample.freshness,
        Freshness::Current,
        "a foreign source epoch invalidated the current source under quota pressure"
    );
    assert_eq!(
        after.telemetry_entries()[&7].sample,
        before.telemetry_entries()[&7].sample
    );
    drop(occupied);
    assert_eq!(budget.used_bytes(), fixture.retained_baseline_bytes());
    Ok(())
}

/// A patch updates its established attribute namespace without creating a duplicate point.
#[test]
fn partial_projection_preserves_each_existing_attribute_namespace() -> Result<(), Box<dyn Error>> {
    for namespace in [
        SnapshotScope::ClientAttribute,
        SnapshotScope::SharedAttribute,
        SnapshotScope::ServerAttribute,
    ] {
        let fixture = Fixture::new(DataType::Int32, Southward::default())?;
        let index = &fixture.manager.runtime.index;
        let original = index
            .point_entries_by_id
            .get(&7)
            .map(|entry| Arc::clone(entry.value()))
            .ok_or("missing attribute point")?;
        let mut meta = (*original.meta).clone();
        meta.point_type = DataPointType::Attribute;
        let point: Arc<dyn RuntimePoint> = Arc::new(Point {
            address: 1,
            id: 7,
            device_id: 10,
            key: "point-7".into(),
            kind: DataType::Int32,
            point_type: DataPointType::Attribute,
            scope: namespace,
            transform: Transform::default(),
            minimum: None,
            maximum: None,
        });
        index.point_entries_by_id.insert(
            7,
            Arc::new(PointEntry::new(Arc::clone(&point), Arc::new(meta))),
        );
        let other = index
            .point_entries_by_id
            .get(&8)
            .map(|entry| Arc::clone(&entry.point))
            .ok_or("missing second point")?;
        index.set_device_points(10, vec![point, other]);
        fixture.sync_state_store()?;
        let generation = fixture.ingress.generation()?;
        let mut baseline = sample(7, NGValue::Int32(22));
        baseline.origin = source_origin(generation);
        let mut attributes = AttributeData {
            device_id: 10,
            device_name: "device".into(),
            timestamp: Utc::now(),
            client_attributes: Vec::new(),
            shared_attributes: Vec::new(),
            server_attributes: Vec::new(),
        };
        match namespace {
            SnapshotScope::ClientAttribute => attributes.client_attributes.push(baseline),
            SnapshotScope::SharedAttribute => attributes.shared_attributes.push(baseline),
            SnapshotScope::ServerAttribute => attributes.server_attributes.push(baseline),
            SnapshotScope::Telemetry => return Err("attribute namespace fixture changed".into()),
        }
        fixture
            .ingress
            .accept(generation, &[NorthwardData::Attributes(attributes)])?;
        let mut patch = point_patch(7, generation);
        patch.value = Some(NGValue::Int32(33));
        fixture.ingress.accept_patches(generation, &[patch])?;
        let snapshot = fixture
            .manager
            .get_device_snapshot(10)
            .ok_or("missing patched attributes")?;
        for (scope, entries) in [
            (
                SnapshotScope::ClientAttribute,
                snapshot.scope_entries(SnapshotScope::ClientAttribute),
            ),
            (
                SnapshotScope::SharedAttribute,
                snapshot.scope_entries(SnapshotScope::SharedAttribute),
            ),
            (
                SnapshotScope::ServerAttribute,
                snapshot.scope_entries(SnapshotScope::ServerAttribute),
            ),
        ] {
            if scope == namespace {
                assert_eq!(
                    entries
                        .get(&7)
                        .ok_or("patch left its original namespace")?
                        .sample
                        .value,
                    Some(NGValue::Int32(33))
                );
            } else {
                assert!(
                    !entries.contains_key(&7),
                    "patch created a duplicate point in a different namespace"
                );
            }
        }
        // Writing to a mismatched attribute scope must fail closed without mutating the slot.
        let wrong_scope = match namespace {
            SnapshotScope::ClientAttribute => SnapshotScope::SharedAttribute,
            SnapshotScope::SharedAttribute => SnapshotScope::ServerAttribute,
            SnapshotScope::ServerAttribute => SnapshotScope::ClientAttribute,
            SnapshotScope::Telemetry => SnapshotScope::ClientAttribute,
        };
        let mut wrong_attrs = AttributeData {
            device_id: 10,
            device_name: "device".into(),
            timestamp: Utc::now(),
            client_attributes: Vec::new(),
            shared_attributes: Vec::new(),
            server_attributes: Vec::new(),
        };
        let mut wrong_sample = sample(7, NGValue::Int32(99));
        wrong_sample.origin = source_origin(generation);
        match wrong_scope {
            SnapshotScope::ClientAttribute => wrong_attrs.client_attributes.push(wrong_sample),
            SnapshotScope::SharedAttribute => wrong_attrs.shared_attributes.push(wrong_sample),
            SnapshotScope::ServerAttribute => wrong_attrs.server_attributes.push(wrong_sample),
            SnapshotScope::Telemetry => {}
        }
        assert!(matches!(
            fixture
                .ingress
                .accept(generation, &[NorthwardData::Attributes(wrong_attrs)]),
            Err(IngressError::InvalidSample { point_id: 7, .. })
        ));
        assert_eq!(
            fixture.manager.runtime.pending_ingress.host().used_bytes(),
            fixture.retained_baseline_bytes()
        );
    }
    Ok(())
}

/// Source epoch `Some(0)` is distinct from `None` through ingress, CoW storage, and snapshot readback.
#[test]
fn origin_epochs_distinguish_none_from_some_zero_through_ingress_and_state(
) -> Result<(), Box<dyn Error>> {
    let fixture = Fixture::new(DataType::Int32, Southward::default())?;
    let generation = fixture.ingress.generation()?;

    let mut no_source = sample(7, NGValue::Int32(10));
    no_source.origin.config_epoch = Some(generation.config_epoch);
    no_source.origin.session_epoch = Some(generation.session_epoch);
    no_source.origin.source_epoch = None;
    fixture
        .ingress
        .accept(generation, &payload(vec![no_source]))?;
    let snap_none = fixture
        .manager
        .get_device_snapshot(10)
        .ok_or("missing snapshot for None source_epoch")?;
    assert_eq!(
        snap_none.telemetry_entries()[&7].sample.origin.source_epoch,
        None
    );

    let mut zero_source = sample(7, NGValue::Int32(20));
    zero_source.origin.config_epoch = Some(generation.config_epoch);
    zero_source.origin.session_epoch = Some(generation.session_epoch);
    zero_source.origin.source_epoch = Some(0);
    fixture
        .ingress
        .accept(generation, &payload(vec![zero_source]))?;
    let snap_zero = fixture
        .manager
        .get_device_snapshot(10)
        .ok_or("missing snapshot for Some(0) source_epoch")?;
    assert_eq!(
        snap_zero.telemetry_entries()[&7].sample.origin.source_epoch,
        Some(0)
    );
    assert_eq!(
        snap_zero.telemetry_entries()[&7].sample.value,
        Some(NGValue::Int32(20))
    );

    // Regressing from Some(0) back to None must fail closed as ObsoleteGeneration.
    let mut regressed = sample(7, NGValue::Int32(30));
    regressed.origin.config_epoch = Some(generation.config_epoch);
    regressed.origin.session_epoch = Some(generation.session_epoch);
    regressed.origin.source_epoch = None;
    assert!(matches!(
        fixture
            .ingress
            .accept(generation, &payload(vec![regressed])),
        Err(IngressError::ObsoleteGeneration)
    ));
    Ok(())
}

/// Empty staged batches still run the final deadline/cancellation authority check in `commit_updates`.
#[test]
fn empty_batch_enforces_deadline_and_cancellation() -> Result<(), Box<dyn Error>> {
    let fixture = Fixture::new(DataType::Int32, Southward::default())?;
    let generation = fixture.ingress.generation()?;

    // Push path explicitly rejects empty observation arrays.
    assert!(matches!(
        fixture
            .ingress
            .accept_before(generation, &[], Instant::now()),
        Err(IngressError::InvalidSample { .. })
    ));

    // Polling collection with no observed/missing transitions produces `updates.is_empty()` in
    // `ChannelStateStore::commit_updates`; expired and cancelled attempts MUST still fail closed.
    let plan = fixture.coverage(fixture.manager.runtime.pending_ingress.sdk().clone())?;
    let cancel = CancellationToken::new();
    let attempt = fixture.ingress.begin_collection(
        fixture.ingress.generation()?,
        plan,
        Instant::now() + Duration::from_secs(5),
        cancel.clone(),
    )?;
    let output = CollectionOutput::new(attempt.context(), [(10, "device")].into_iter(), 0)?;
    let outcome = output.finish(Utc::now())?;
    cancel.cancel();
    assert!(matches!(
        attempt.finish(outcome),
        Err(IngressError::CollectionExpired)
    ));

    // Direct empty commit on `ChannelStateStore` also invokes `admit_check` before returning Ok.
    let store = fixture.ingress.require_state_store()?;
    assert!(matches!(
        store.commit_updates(
            &fixture.manager.runtime.retained_state_quota,
            Vec::new(),
            || Err(IngressError::AdmissionExpired),
            #[cfg(ng_measurement)]
            false,
        ),
        Err(IngressError::AdmissionExpired)
    ));
    let receipt = store.commit_updates(
        &fixture.manager.runtime.retained_state_quota,
        Vec::new(),
        || Ok(()),
        #[cfg(ng_measurement)]
        false,
    )?;
    assert_eq!(receipt.accepted_samples, 0);
    assert_eq!(receipt.changed_samples, 0);
    Ok(())
}
