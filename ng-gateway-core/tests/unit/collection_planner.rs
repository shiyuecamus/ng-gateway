//! Capability-fenced compiled collection plan caching, invalidation, and lease-lifetime tests.

use super::plan::{
    ChannelCollectionPlanner, CollectionPlanRequest, CompiledChannelPlan, CompiledGroupBackend,
};
use crate::{
    capability::InstalledDefinitions,
    collector::NGCollector,
    southward::{
        bus::SouthwardDataBus,
        index::PointEntry,
        ingress::{collection::CollectionAttempt, ChannelSampleIngress},
        loader::SouthwardRegistration,
        native_driver::RuntimeDriver,
        native_models::RuntimeChannelView,
        observer::SouthwardChannelObserverFactory,
        state::{
            slots::{ChannelActivationInput, DeviceActivationInput},
            ChannelStateStore,
        },
        ChannelInstance, DeviceInstance, NGSouthwardManager,
    },
};
use async_trait::async_trait;
use chrono::Utc;
use dashmap::DashMap;
use ng_gateway_common::metrics::{southward::devices::PreparedDeviceMetrics, NGMetricsHub};
use ng_gateway_domain::{
    domain::driver::DriverArtifactIdentity,
    enums::common::{OsArch, OsType},
    settings::{Collector, Southward},
};
use ng_gateway_models::{
    collection::{CollectionPlanCacheKey, SessionCapabilities},
    control::binding::{ControlBinding, PhysicalAuthorityId},
    generation::{ActivationGeneration, CapabilityVersion, SessionGeneration},
    sample::{Freshness, PointSample},
    value::{data_type::DataType, range::NumericBound, NGValue},
};
use ng_gateway_native::budget::HostBudgetProvider;
use ng_gateway_runtime::{admission::ByteBudget, allocation::Shared};
use ng_gateway_sdk::{
    admission::{ByteBudget as AdmissionByteBudget, ByteLease},
    allocation::Shared as AllocationShared,
    cancellation::Cancellation,
    collection::{
        compiled::CompiledProtocolPlan, output::CollectionOutput, plan::CollectionPlan,
        CollectionContext, CollectionOutcome,
    },
    control::{ControlBindingRequest, ControlContext, ControlOutcome},
    engineering,
    error::{DriverError, DriverResult},
    ingress::{IngressError, IngressGeneration, SampleIngress},
    northward::{
        model::{PointMeta, TelemetryData},
        NorthwardData,
    },
    retry::RetryPolicy,
    revocation, sdk,
    southward::{
        model::{
            ActionModel, ChannelModel, ConnectionPolicy, DeviceModel, PointModel,
            SouthwardInitContext,
        },
        types::{AccessMode, CollectionType, DataPointType, DeviceState, ReportType, Status},
        CollectItem, Driver, DriverConfig, DriverFactory, RuntimeAction, RuntimeChannel,
        RuntimeDevice, RuntimeParameter, RuntimePoint,
    },
    supervision::{
        observer::{Observer, ObserverFactory, SouthwardObserverLabels},
        state::{ConnectionState, Phase},
    },
    transform::Transform,
};
use parking_lot::Mutex;
use std::{
    alloc::Layout,
    error::Error,
    sync::{
        atomic::{AtomicUsize, Ordering},
        Arc, Weak,
    },
    time::{Duration, Instant},
};
use tokio::{
    runtime::{Builder, Runtime},
    sync::watch::{self, Receiver},
    time::timeout,
};
use tokio_util::sync::CancellationToken;

type TestResult = Result<(), Box<dyn Error>>;

const PLAN_LEASE_BYTES: usize = 4096;

#[derive(Debug)]
struct PlannerChannel;
impl DriverConfig for PlannerChannel {}
impl RuntimeChannel for PlannerChannel {
    fn id(&self) -> i32 {
        1
    }
    fn name(&self) -> &str {
        "planner-channel"
    }
    fn driver_id(&self) -> i32 {
        1
    }
    fn collection_type(&self) -> CollectionType {
        CollectionType::Collection
    }
    fn report_type(&self) -> ReportType {
        ReportType::Change
    }
    fn period(&self) -> Option<u32> {
        Some(1000)
    }
    fn status(&self) -> Status {
        Status::Enabled
    }
    fn connection_policy(&self) -> &ConnectionPolicy {
        static POLICY: ConnectionPolicy = ConnectionPolicy {
            connect_timeout_ms: 1000,
            read_timeout_ms: 1000,
            write_timeout_ms: 1000,
            backoff: RetryPolicy {
                max_attempts: Some(3),
                initial_interval_ms: 100,
                max_interval_ms: 1000,
                randomization_factor: 0.0,
                multiplier: 1.5,
                max_elapsed_time_ms: None,
            },
        };
        &POLICY
    }
    fn config(&self) -> &dyn DriverConfig {
        self
    }
}

#[derive(Debug)]
struct PlannerDevice(i32);
impl RuntimeDevice for PlannerDevice {
    fn id(&self) -> i32 {
        self.0
    }
    fn device_name(&self) -> &str {
        "planner-device"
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
struct PlannerPoint {
    access: AccessMode,
    device_id: i32,
    id: i32,
    key: String,
    transform: Transform,
}
impl RuntimePoint for PlannerPoint {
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
        DataPointType::Telemetry
    }
    fn data_type(&self) -> DataType {
        DataType::Int32
    }
    fn access_mode(&self) -> AccessMode {
        self.access
    }
    fn unit(&self) -> Option<&str> {
        None
    }
    fn min_value(&self) -> Option<NumericBound> {
        None
    }
    fn max_value(&self) -> Option<NumericBound> {
        None
    }
    fn transform(&self) -> &Transform {
        &self.transform
    }
}

#[derive(Debug)]
struct MeteredCompiledPlan {
    expected: Weak<CollectionPlan>,
    cache_key: CollectionPlanCacheKey,
    lease: ByteLease,
}

impl CompiledProtocolPlan for MeteredCompiledPlan {
    fn cache_key(&self) -> CollectionPlanCacheKey {
        self.cache_key
    }

    fn retained_bytes(&self) -> usize {
        self.lease.bytes()
    }
}

struct PlannerTestDriver {
    capabilities: Arc<Mutex<Option<SessionCapabilities>>>,
    compile_calls: Arc<AtomicUsize>,
    execute_calls: Arc<AtomicUsize>,
    change_on_attempt: Arc<Mutex<Option<SessionCapabilities>>>,
    change_on_success: Arc<Mutex<Option<SessionCapabilities>>>,
}

impl PlannerTestDriver {
    fn observations(context: &CollectionContext, tick: usize) -> DriverResult<CollectionOutcome> {
        let now = Utc::now();
        let device = context
            .expected()
            .first()
            .ok_or(DriverError::ServiceUnavailable)?
            .device_id;
        let mut output =
            CollectionOutput::new(context, [(device, "planner-device")].into_iter(), 0)?;
        for point in context.expected() {
            let value = NGValue::Int32(i32::try_from(tick).unwrap_or(i32::MAX));
            output.project(point.point_id, 0, |spec| {
                Ok(Some(PointSample::observed(
                    spec.point_id,
                    Arc::clone(&spec.point_key),
                    value.clone(),
                    now,
                )))
            })?;
        }
        output.finish(now)
    }
}

#[async_trait]
impl Driver for PlannerTestDriver {
    fn resolve_control_binding(
        &self,
        _: PhysicalAuthorityId,
        _: ControlBindingRequest<'_>,
    ) -> DriverResult<ControlBinding> {
        Err(DriverError::ConfigurationError(
            "planner test driver does not resolve controls".into(),
        ))
    }

    async fn start(&self) -> DriverResult<()> {
        Ok(())
    }

    async fn stop(&self) -> DriverResult<()> {
        Ok(())
    }

    fn session_capabilities(
        &self,
        _: IngressGeneration,
    ) -> DriverResult<Option<SessionCapabilities>> {
        Ok(*self.capabilities.lock())
    }

    fn compile_collection_plan(
        &self,
        _: IngressGeneration,
        _items: &[CollectItem],
        expected: &Arc<CollectionPlan>,
        plan_key: CollectionPlanCacheKey,
        budget: &AdmissionByteBudget,
    ) -> DriverResult<Arc<dyn CompiledProtocolPlan>> {
        self.compile_calls.fetch_add(1, Ordering::AcqRel);
        let mut lease = ByteLease::new(budget.clone());
        if !lease.grow(PLAN_LEASE_BYTES) {
            return Err(DriverError::ResourceExhausted {
                resource: "planner test compiled plan".into(),
            });
        }
        Ok(Arc::new(MeteredCompiledPlan {
            expected: Arc::downgrade(expected),
            cache_key: plan_key,
            lease,
        }))
    }

    async fn execute_compiled_plan(
        &self,
        plan: &Arc<dyn CompiledProtocolPlan>,
        context: CollectionContext,
    ) -> DriverResult<CollectionOutcome> {
        let compiled = plan
            .downcast_ref::<MeteredCompiledPlan>()
            .ok_or(DriverError::ServiceUnavailable)?;
        let expected = compiled
            .expected
            .upgrade()
            .ok_or(DriverError::ServiceUnavailable)?;
        assert!(
            Arc::ptr_eq(&expected, context.plan()),
            "execution replaced the compiled point bindings"
        );
        let tick = self.execute_calls.fetch_add(1, Ordering::AcqRel) + 1;
        if let Some(next) = self.change_on_attempt.lock().take() {
            *self.capabilities.lock() = Some(next);
            return Err(DriverError::ServiceUnavailable);
        }
        let result = Self::observations(&context, tick)?;
        if let Some(next) = self.change_on_success.lock().take() {
            *self.capabilities.lock() = Some(next);
        }
        Ok(result)
    }

    async fn execute_action(
        &self,
        _: Arc<dyn RuntimeDevice>,
        _: Arc<dyn RuntimeAction>,
        _: Vec<(Arc<dyn RuntimeParameter>, NGValue)>,
        _: ControlContext,
    ) -> DriverResult<ControlOutcome> {
        Err(DriverError::ExecutionError("not used".into()))
    }

    async fn write_point(
        &self,
        _: Arc<dyn RuntimeDevice>,
        _: Arc<dyn RuntimePoint>,
        _: &NGValue,
        _: ControlContext,
    ) -> DriverResult<ControlOutcome> {
        Err(DriverError::ExecutionError("not used".into()))
    }

    fn subscribe_connection_state(&self) -> Receiver<Arc<ConnectionState>> {
        watch::channel(ConnectionState::arc_now(Phase::Connected, 1)).1
    }
}

struct PlannerTestFactory;

#[async_trait]
impl DriverFactory for PlannerTestFactory {
    async fn create_driver(
        &self,
        _context: SouthwardInitContext,
    ) -> DriverResult<AllocationShared<dyn Driver>> {
        Err(DriverError::ExecutionError(
            "planner test injects prebuilt driver".into(),
        ))
    }

    fn convert_runtime_channel(
        &self,
        _model: ChannelModel,
    ) -> DriverResult<Arc<dyn RuntimeChannel>> {
        Ok(Arc::new(PlannerChannel))
    }

    fn convert_runtime_device(&self, model: DeviceModel) -> DriverResult<Arc<dyn RuntimeDevice>> {
        Ok(Arc::new(PlannerDevice(model.id)))
    }

    fn convert_runtime_point(&self, model: PointModel) -> DriverResult<Arc<dyn RuntimePoint>> {
        Ok(Arc::new(PlannerPoint {
            access: model.access_mode,
            id: model.id,
            device_id: model.device_id,
            key: model.key,
            transform: model.transform,
        }))
    }

    fn convert_runtime_action(&self, _model: ActionModel) -> DriverResult<Arc<dyn RuntimeAction>> {
        Err(DriverError::ConfigurationError("not used".into()))
    }
}

struct Harness {
    manager: Arc<NGSouthwardManager>,
    metrics: Arc<NGMetricsHub>,
    driver: RuntimeDriver,
    planner: Arc<ChannelCollectionPlanner>,
    capabilities: Arc<Mutex<Option<SessionCapabilities>>>,
    compile_calls: Arc<AtomicUsize>,
    execute_calls: Arc<AtomicUsize>,
    change_on_attempt: Arc<Mutex<Option<SessionCapabilities>>>,
    change_on_success: Arc<Mutex<Option<SessionCapabilities>>>,
    ingress: Arc<ChannelSampleIngress>,
    observer: Arc<dyn Observer>,
    runtime: Runtime,
}

impl Harness {
    fn compile(
        &self,
        request: CollectionPlanRequest<'_>,
    ) -> Result<Arc<CompiledChannelPlan>, Box<dyn Error>> {
        let cycle = self.ingress.collection_cycle(request.generation)?;
        Ok(self.planner.get_or_compile(request, &cycle)?)
    }

    fn new() -> Result<Self, Box<dyn Error>> {
        Self::with_driver("planner-fixture")
    }

    fn with_driver(driver_type: &str) -> Result<Self, Box<dyn Error>> {
        Self::with_devices(driver_type, &[10])
    }

    fn with_devices(driver_type: &str, devices: &[i32]) -> Result<Self, Box<dyn Error>> {
        Self::with_layout(driver_type, devices, 2, None)
    }

    fn with_layout(
        driver_type: &str,
        devices: &[i32],
        width: i32,
        write_slot: Option<i32>,
    ) -> Result<Self, Box<dyn Error>> {
        let runtime = Builder::new_current_thread().enable_all().build()?;
        let metrics = Arc::new(NGMetricsHub::new()?);
        let root = ByteBudget::control_bytes()?;
        let budget = ByteBudget::try_new(
            root.checked_add(128 * 1024 * 1024)
                .ok_or("test quota overflow")?,
        )?;
        let manager = NGSouthwardManager::new(
            Arc::new(DashMap::new()),
            Arc::clone(&metrics),
            Arc::new(Southward::default()),
            Arc::new(revocation::Unavailable),
            Arc::new(engineering::Unavailable),
            budget.into(),
            runtime.handle().clone(),
        )?;
        let bus = Arc::new(SouthwardDataBus::default());
        let prom = metrics.register_southward_channel_metrics(1, Arc::from("test"))?;
        let metric_plan = PreparedDeviceMetrics::new(
            devices.iter().copied(),
            manager.runtime.pending_ingress.host().clone(),
        )?;
        prom.install_devices(metric_plan);

        let capabilities = Arc::new(Mutex::new(Some(SessionCapabilities::static_default())));
        let compile_calls = Arc::new(AtomicUsize::new(0));
        let execute_calls = Arc::new(AtomicUsize::new(0));
        let change_on_attempt = Arc::new(Mutex::new(None));
        let change_on_success = Arc::new(Mutex::new(None));
        let original_driver_budget = HostBudgetProvider::retained_sdk(&manager.allocation_budget)?;
        let fixture_driver: AllocationShared<dyn Driver> =
            AllocationShared::try_new(&original_driver_budget, || PlannerTestDriver {
                capabilities: Arc::clone(&capabilities),
                compile_calls: Arc::clone(&compile_calls),
                execute_calls: Arc::clone(&execute_calls),
                change_on_attempt: Arc::clone(&change_on_attempt),
                change_on_success: Arc::clone(&change_on_success),
            })?
            .map(|value| value as &dyn Driver);
        let driver = RuntimeDriver::fixture(fixture_driver);

        let factory: Shared<dyn DriverFactory> =
            Shared::try_new(&manager.allocation_budget, || PlannerTestFactory)?
                .map(|value| value as &dyn DriverFactory);
        let artifact = DriverArtifactIdentity {
            checksum: "a".repeat(64),
            driver_type: driver_type.into(),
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

        let ingress =
            ChannelSampleIngress::new(&manager.runtime, Arc::clone(&bus), Arc::clone(&prom), 1)?;
        let planner = Arc::new(ChannelCollectionPlanner::new());
        manager.runtime.index.channels.insert(
            1,
            ChannelInstance {
                confirmation: None,
                configuration_revision: 1,
                ingress: Arc::clone(&ingress),
                collection_planner: Arc::clone(&planner),
                driver: driver.clone(),
                definitions: InstalledDefinitions::Linked(factory.capabilities()),
                boot_certificate: None,
                registration,
                config: RuntimeChannelView::from_linked(Arc::new(PlannerChannel)),
                state: ConnectionState::arc_now(Phase::Connected, 1),
                status: Status::Enabled,
                prom: Arc::clone(&prom),
                driver_label: Arc::from("test"),
                created_at: Utc::now(),
                last_activity: Utc::now(),
            },
        );

        manager
            .runtime
            .index
            .channel_devices
            .insert(1, Arc::from(devices));
        let mut topology = Vec::new();
        for &device_id in devices {
            let device_config: Arc<dyn RuntimeDevice> = Arc::new(PlannerDevice(device_id));
            let first = 7 + (device_id - 10) * width;
            let points: Vec<Arc<dyn RuntimePoint>> = (first..first + width)
                .map(|id| {
                    Arc::new(PlannerPoint {
                        access: if write_slot == Some(id - first) {
                            AccessMode::Write
                        } else {
                            AccessMode::Read
                        },
                        id,
                        device_id,
                        key: format!("p{id}"),
                        transform: Transform::default(),
                    }) as Arc<dyn RuntimePoint>
                })
                .collect();
            manager.runtime.index.devices.insert(
                device_id,
                DeviceInstance {
                    config: Arc::clone(&device_config),
                    state: DeviceState::Active,
                    status: Status::Enabled,
                    driver: driver.clone(),
                    last_collection: None,
                    last_data_change: None,
                    created_at: Utc::now(),
                },
            );
            for point in &points {
                let meta = Arc::new(PointMeta {
                    point_id: point.id(),
                    channel_id: 1,
                    channel_name: "planner-channel".into(),
                    device_id,
                    device_name: "planner-device".into(),
                    point_name: point.key().into(),
                    point_key: point.key().into(),
                    data_type: point.data_type(),
                    point_type: point.r#type(),
                    access_mode: point.access_mode(),
                    unit: None,
                    min_value: None,
                    max_value: None,
                    transform: Transform::default(),
                    description: None,
                });
                manager.runtime.index.point_entries_by_id.insert(
                    point.id(),
                    Arc::new(PointEntry::new(Arc::clone(point), meta)),
                );
            }
            manager
                .runtime
                .index
                .set_device_points(device_id, points.clone());
            topology.push((device_config, points));
        }
        Self::activate(
            &manager,
            &ingress,
            topology
                .iter()
                .map(|(device, points)| DeviceActivationInput {
                    device: device.as_ref(),
                    points,
                })
                .collect(),
        )?;

        let observer = SouthwardChannelObserverFactory::new(
            1,
            prom,
            Arc::clone(&metrics),
            Arc::clone(&ingress),
        )
        .create_southward(SouthwardObserverLabels {
            channel_id: 1,
            driver_kind: Arc::from("test"),
        });
        observer.on_state(&ConnectionState::arc_now(Phase::Connecting, 0));
        observer.on_state(&ConnectionState::arc_now(Phase::Connected, 1));

        Ok(Self {
            manager: Arc::new(manager),
            metrics,
            driver,
            planner,
            capabilities,
            compile_calls,
            execute_calls,
            change_on_attempt,
            change_on_success,
            ingress,
            observer,
            runtime,
        })
    }

    fn activate(
        manager: &NGSouthwardManager,
        ingress: &ChannelSampleIngress,
        devices: Vec<DeviceActivationInput<'_>>,
    ) -> TestResult {
        let mut outcome = manager.runtime.slot_directory.activate_channels_atomic(
            vec![ChannelActivationInput {
                channel_id: 1,
                channel_name: "planner-channel",
                report_type: ReportType::Change,
                devices,
            }],
            |_, topology| {
                ChannelStateStore::try_new(
                    Arc::clone(topology),
                    manager.runtime.retained_memory.clone(),
                    Arc::clone(&manager.runtime.dirty_queue),
                    Arc::clone(&manager.runtime.ingress_bytes),
                    Arc::clone(ingress.retained_budget()),
                )
                .map(Arc::new)
                .map_err(Box::<dyn Error>::from)
            },
        )?;
        let (topology, store) = outcome.outcomes.pop().ok_or("missing channel activation")?;
        manager.runtime.dirty_queue.activate_channel(
            &topology,
            &outcome.retired_devices,
            outcome.device_slot_capacity,
        );
        ingress.bind_state_store(store);

        Ok(())
    }

    fn reconnect(&self) -> Result<IngressGeneration, IngressError> {
        for phase in [Phase::Reconnecting, Phase::Connecting, Phase::Connected] {
            self.observer.on_state(&ConnectionState::arc_now(phase, 2));
        }
        self.ingress.generation()
    }

    fn key(
        activation: u64,
        session: u64,
        capabilities: SessionCapabilities,
        concurrency: u16,
    ) -> CollectionPlanCacheKey {
        CollectionPlanCacheKey {
            activation_generation: ActivationGeneration::from_raw(activation)
                .unwrap_or_else(ActivationGeneration::initial),
            session_generation: SessionGeneration::from_raw(session)
                .unwrap_or_else(SessionGeneration::initial),
            capabilities,
            concurrency_profile: concurrency,
        }
    }
}

#[test]
fn steady_state_ticks_compile_once_and_reuse_cached_plan() -> TestResult {
    let harness = Harness::new()?;
    let generation = harness.ingress.generation()?;
    let caps = harness
        .driver
        .session_capabilities(generation)?
        .ok_or("expected initial capabilities")?;
    let key = Harness::key(1, 1, caps, 1);

    let first = harness.compile(CollectionPlanRequest {
        channel_id: 1,
        cache_key: key,
        max_in_flight: 1,
        generation,
        driver: &harness.driver,
        ingress: &harness.ingress,
        southward_manager: &harness.manager,
    })?;
    assert_eq!(first.groups.len(), 1);
    assert_eq!(first.backend_bytes, PLAN_LEASE_BYTES);

    for _ in 0..100 {
        let reused = harness.compile(CollectionPlanRequest {
            channel_id: 1,
            cache_key: key,
            max_in_flight: 1,
            generation,
            driver: &harness.driver,
            ingress: &harness.ingress,
            southward_manager: &harness.manager,
        })?;
        assert!(Arc::ptr_eq(&first, &reused));
    }

    assert_eq!(harness.planner.compile_count(), 1);
    assert_eq!(harness.planner.invalidation_count(), 0);
    assert_eq!(harness.compile_calls.load(Ordering::Acquire), 1);
    Ok(())
}

#[test]
fn unknown_capabilities_invalidate_cached_plan_and_release_budget() -> TestResult {
    let harness = Harness::new()?;
    let generation = harness.ingress.generation()?;
    let baseline = harness.manager.runtime.pending_ingress.sdk().used_bytes();

    let caps = harness
        .driver
        .session_capabilities(generation)?
        .ok_or("expected capabilities")?;
    let key = Harness::key(1, 1, caps, 1);
    let plan = harness.compile(CollectionPlanRequest {
        channel_id: 1,
        cache_key: key,
        max_in_flight: 1,
        generation,
        driver: &harness.driver,
        ingress: &harness.ingress,
        southward_manager: &harness.manager,
    })?;
    assert!(
        harness.manager.runtime.pending_ingress.sdk().used_bytes() >= baseline + PLAN_LEASE_BYTES
    );
    drop(plan);

    // Capabilities become unknown (e.g. handshake reset / reconnect before negotiation).
    *harness.capabilities.lock() = None;
    assert!(harness.driver.session_capabilities(generation)?.is_none());
    harness.planner.invalidate();
    assert_eq!(harness.planner.invalidation_count(), 1);
    assert_eq!(
        harness.manager.runtime.pending_ingress.sdk().used_bytes(),
        baseline,
        "invalidating cached plan with no in-flight ticks must return SDK ByteBudget to baseline"
    );

    // Capabilities reappear -> next tick compiles a fresh plan.
    *harness.capabilities.lock() = Some(SessionCapabilities::static_default());
    let fresh_caps = harness
        .driver
        .session_capabilities(generation)?
        .ok_or("expected restored capabilities")?;
    let _rebuilt = harness.compile(CollectionPlanRequest {
        channel_id: 1,
        cache_key: Harness::key(1, 1, fresh_caps, 1),
        max_in_flight: 1,
        generation,
        driver: &harness.driver,
        ingress: &harness.ingress,
        southward_manager: &harness.manager,
    })?;
    assert_eq!(harness.planner.compile_count(), 2);
    assert_eq!(harness.compile_calls.load(Ordering::Acquire), 2);
    Ok(())
}

#[test]
fn changed_key_can_replace_a_plan_when_only_one_fits() -> TestResult {
    let harness = Harness::new()?;
    let generation = harness.ingress.generation()?;
    let budget = harness.manager.runtime.pending_ingress.sdk();
    let caps = harness
        .driver
        .session_capabilities(generation)?
        .ok_or("capabilities")?;
    let request = |namespace_version| {
        *harness.capabilities.lock() = Some(SessionCapabilities {
            namespace_version,
            ..caps
        });
        CollectionPlanRequest {
            channel_id: 1,
            cache_key: Harness::key(
                1,
                1,
                SessionCapabilities {
                    namespace_version,
                    ..caps
                },
                1,
            ),
            max_in_flight: 1,
            generation,
            driver: &harness.driver,
            ingress: &harness.ingress,
            southward_manager: &harness.manager,
        }
    };
    let inflight = harness.compile(request(1))?;
    // Keep working room for one device's sorted descriptors while leaving less than
    // a second protocol plan available until the original in-flight lease retires.
    let pressure = budget
        .reserve(budget.limit() - budget.used_bytes() - PLAN_LEASE_BYTES / 2)
        .ok_or("admit pressure")?;
    assert!(harness.compile(request(2)).is_err());
    assert_eq!(harness.planner.invalidation_count(), 1);
    drop(inflight);
    drop(harness.compile(request(2))?);
    drop(harness.compile(request(3))?);
    assert_eq!(harness.planner.compile_count(), 3);
    drop(pressure);
    Ok(())
}

#[test]
fn invalidation_axes_recompile_while_inflight_retains_old_plan_and_lease() -> TestResult {
    let harness = Harness::new()?;
    let generation = harness.ingress.generation()?;
    let baseline = harness.manager.runtime.pending_ingress.sdk().used_bytes();

    let caps_v1 = SessionCapabilities {
        version: CapabilityVersion::initial(),
        pdu_bytes: 960,
        namespace_version: 1,
        max_items_per_request: 20,
        max_in_flight_requests: 2,
    };
    *harness.capabilities.lock() = Some(caps_v1);
    let inflight_old = harness.compile(CollectionPlanRequest {
        channel_id: 1,
        cache_key: Harness::key(1, 1, caps_v1, 1),
        max_in_flight: 1,
        generation,
        driver: &harness.driver,
        ingress: &harness.ingress,
        southward_manager: &harness.manager,
    })?;
    let after_first = harness.manager.runtime.pending_ingress.sdk().used_bytes();
    assert!(after_first >= baseline + PLAN_LEASE_BYTES);

    // 1. Reconnect: session_generation bumps 1 -> 2 while inflight_old is still held.
    let generation = harness.reconnect()?;
    assert_eq!(generation.session_epoch.get(), 2);
    let after_reconnect = harness.compile(CollectionPlanRequest {
        channel_id: 1,
        cache_key: Harness::key(1, 2, caps_v1, 1),
        max_in_flight: 1,
        generation,
        driver: &harness.driver,
        ingress: &harness.ingress,
        southward_manager: &harness.manager,
    })?;
    assert!(!Arc::ptr_eq(&inflight_old, &after_reconnect));
    assert!(
        harness.manager.runtime.pending_ingress.sdk().used_bytes()
            >= baseline + (2 * PLAN_LEASE_BYTES),
        "old in-flight plan and newly compiled plan must both remain billed concurrently"
    );
    assert!(matches!(
        &inflight_old.groups[0].backend,
        CompiledGroupBackend::Fixture(plan) if plan.cache_key().session_generation.get() == 1
    ));
    drop(after_reconnect);

    // 2. Capability change (adaptive chunk / negotiated PDU reduction).
    let caps_v2 = SessionCapabilities {
        version: CapabilityVersion::from_raw(2).unwrap_or_else(CapabilityVersion::initial),
        pdu_bytes: 480,
        namespace_version: 1,
        max_items_per_request: 10,
        max_in_flight_requests: 2,
    };
    *harness.capabilities.lock() = Some(caps_v2);
    let _after_cap = harness.compile(CollectionPlanRequest {
        channel_id: 1,
        cache_key: Harness::key(1, 2, caps_v2, 1),
        max_in_flight: 1,
        generation,
        driver: &harness.driver,
        ingress: &harness.ingress,
        southward_manager: &harness.manager,
    })?;

    // 3. Activation change (config reload bumps ActivationGeneration).
    let points = harness
        .manager
        .runtime
        .index
        .device_points_slice(10)
        .ok_or("points")?;
    Harness::activate(
        &harness.manager,
        &harness.ingress,
        vec![DeviceActivationInput {
            device: &PlannerDevice(10),
            points: &points,
        }],
    )?;
    assert_eq!(
        harness
            .ingress
            .require_state_store()?
            .load()
            .activation_generation
            .get(),
        2
    );
    let _after_activation = harness.compile(CollectionPlanRequest {
        channel_id: 1,
        cache_key: Harness::key(2, 2, caps_v2, 1),
        max_in_flight: 1,
        generation,
        driver: &harness.driver,
        ingress: &harness.ingress,
        southward_manager: &harness.manager,
    })?;

    // 4. Concurrency profile change (1 -> 4).
    let after_concurrency = harness.compile(CollectionPlanRequest {
        channel_id: 1,
        cache_key: Harness::key(2, 2, caps_v2, 4),
        max_in_flight: 4,
        generation,
        driver: &harness.driver,
        ingress: &harness.ingress,
        southward_manager: &harness.manager,
    })?;
    assert_eq!(after_concurrency.max_in_flight, 4);
    assert_eq!(harness.planner.compile_count(), 5);
    assert_eq!(harness.planner.invalidation_count(), 4);
    assert_eq!(harness.compile_calls.load(Ordering::Acquire), 5);

    drop(_after_cap);
    drop(_after_activation);
    drop(after_concurrency);
    // In-flight old plan is still held; budget cannot drop back to baseline yet.
    assert!(
        harness.manager.runtime.pending_ingress.sdk().used_bytes() >= baseline + PLAN_LEASE_BYTES
    );

    drop(inflight_old);
    harness.planner.invalidate();
    assert_eq!(
        harness.manager.runtime.pending_ingress.sdk().used_bytes(),
        baseline,
        "once in-flight ticks and cache invalidate, ByteBudget must return to exact baseline"
    );
    Ok(())
}

/// Real `NGCollector` compiles exactly once across steady-state ticks, invalidates when
/// `session_capabilities` is `None`, and recompiles on legitimate capability changes.
#[test]
fn real_collector_compiles_once_in_steady_state_and_recompiles_on_capability_change() -> TestResult
{
    let harness = Harness::new()?;
    let collector = NGCollector::new(
        Collector::default(),
        Arc::clone(&harness.manager),
        Arc::clone(&harness.metrics),
        CancellationToken::new(),
        harness.runtime.handle().clone(),
    );

    harness.runtime.block_on(async {
        collector.collect_channel_once(1, "planner-channel").await?;
        for tick in 1..=5 {
            if tick > 1 {
                collector.collect_channel_once(1, "planner-channel").await?;
            }
            let view = harness
                .manager
                .get_device_snapshot(10)
                .ok_or("missing reading")?;
            assert_eq!(view.telemetry_entries().len(), 2);
            for id in [7, 8] {
                assert_eq!(
                    view.telemetry_entries()[&id].sample.value,
                    Some(NGValue::Int32(tick))
                );
            }
        }
        Ok::<(), Box<dyn Error>>(())
    })?;
    assert_eq!(harness.planner.compile_count(), 1);
    assert_eq!(harness.compile_calls.load(Ordering::Acquire), 1);
    assert_eq!(harness.execute_calls.load(Ordering::Acquire), 5);
    let snap = harness
        .manager
        .get_device_snapshot(10)
        .ok_or("missing committed snapshot from real collector")?;
    assert_eq!(
        snap.telemetry_entries()[&7].sample.value,
        Some(NGValue::Int32(5))
    );

    // Negotiated capability change (e.g. PDU / chunk limit / namespace version) triggers recompile.
    *harness.capabilities.lock() = Some(SessionCapabilities {
        version: CapabilityVersion::from_raw(2).unwrap_or_else(CapabilityVersion::initial),
        pdu_bytes: 960,
        namespace_version: 2,
        max_items_per_request: 32,
        max_in_flight_requests: 2,
    });
    harness.runtime.block_on(async {
        collector.collect_channel_once(1, "planner-channel").await?;
        collector.collect_channel_once(1, "planner-channel").await?;
        Ok::<(), Box<dyn Error>>(())
    })?;
    assert_eq!(harness.planner.compile_count(), 2);
    assert_eq!(harness.compile_calls.load(Ordering::Acquire), 2);
    assert_eq!(harness.execute_calls.load(Ordering::Acquire), 7);

    // Unknown capabilities (`None`) invalidate cache and skip execution without compiling.
    *harness.capabilities.lock() = None;
    harness
        .runtime
        .block_on(collector.collect_channel_once(1, "planner-channel"))?;
    assert_eq!(harness.planner.compile_count(), 2);
    assert_eq!(harness.execute_calls.load(Ordering::Acquire), 7);

    // Restored capabilities recompile once and resume collection.
    *harness.capabilities.lock() = Some(SessionCapabilities {
        version: CapabilityVersion::from_raw(3).unwrap_or_else(CapabilityVersion::initial),
        pdu_bytes: 480,
        namespace_version: 3,
        max_items_per_request: 16,
        max_in_flight_requests: 2,
    });
    harness
        .runtime
        .block_on(collector.collect_channel_once(1, "planner-channel"))?;
    assert_eq!(harness.planner.compile_count(), 3);
    assert_eq!(harness.execute_calls.load(Ordering::Acquire), 8);
    Ok(())
}

#[test]
fn retry_respects_plan_identity() -> TestResult {
    let harness = Harness::new()?;
    let collector = NGCollector::new(
        Collector::default(),
        Arc::clone(&harness.manager),
        Arc::clone(&harness.metrics),
        CancellationToken::new(),
        harness.runtime.handle().clone(),
    );
    *harness.change_on_attempt.lock() = Some(SessionCapabilities {
        max_items_per_request: 7,
        ..SessionCapabilities::static_default()
    });
    harness.runtime.block_on(async {
        timeout(
            Duration::from_secs(1),
            collector.collect_channel_once(1, "planner-channel"),
        )
        .await??;
        assert_eq!(harness.execute_calls.load(Ordering::Acquire), 1);
        collector.collect_channel_once(1, "planner-channel").await?;
        Ok::<_, Box<dyn Error>>(())
    })?;
    assert_eq!(harness.planner.compile_count(), 2);
    assert_eq!(harness.execute_calls.load(Ordering::Acquire), 2);
    assert_eq!(harness.compile_calls.load(Ordering::Acquire), 2);
    let stale = harness.ingress.generation()?;
    let caps = (*harness.capabilities.lock()).ok_or("capabilities")?;
    let request = |generation: IngressGeneration| CollectionPlanRequest {
        channel_id: 1,
        cache_key: Harness::key(1, generation.session_epoch.get(), caps, 1),
        max_in_flight: 1,
        generation,
        driver: &harness.driver,
        ingress: &harness.ingress,
        southward_manager: &harness.manager,
    };
    let previous = harness.compile(request(stale))?;
    assert_eq!(harness.planner.compile_count(), 2);
    let deadline = Instant::now() + Duration::from_secs(5);
    let late = harness.ingress.begin_collection(
        stale,
        Arc::clone(&previous.groups[0].expected),
        deadline,
        CancellationToken::new(),
    )?;
    let old_result = PlannerTestDriver::observations(late.context(), 17)?;

    let generation = harness.reconnect()?;
    assert_eq!(generation.config_epoch, stale.config_epoch);
    assert_eq!(
        Some(generation.session_epoch),
        stale.session_epoch.checked_next()
    );
    let current = harness.compile(request(generation))?;
    assert_eq!(harness.planner.compile_count(), 3);
    assert_eq!(harness.compile_calls.load(Ordering::Acquire), 3);
    let next = harness.ingress.peek_next_attempt()?;
    for (epoch, plan) in [
        (stale, &current),
        (generation, &previous),
        (stale, &previous),
    ] {
        let rejected = harness.ingress.begin_collection(
            epoch,
            Arc::clone(&plan.groups[0].expected),
            deadline,
            CancellationToken::new(),
        );
        assert!(matches!(rejected, Err(IngressError::ObsoleteGeneration)));
        assert_eq!(harness.ingress.peek_next_attempt()?, next);
    }
    let admitted = harness.ingress.begin_collection(
        generation,
        Arc::clone(&current.groups[0].expected),
        deadline,
        CancellationToken::new(),
    )?;
    assert_eq!(admitted.context().identity().attempt, next);
    let new_result = PlannerTestDriver::observations(admitted.context(), 29)?;
    assert_eq!(admitted.finish(new_result)?.accepted_samples, 2);
    let store = harness.ingress.require_state_store()?;
    let published = store.load_full();
    assert!(matches!(
        late.finish(old_result),
        Err(IngressError::ObsoleteGeneration)
    ));
    assert!(Arc::ptr_eq(&published, &store.load_full()));
    for id in [7, 8] {
        let point = published
            .slot_by_point_id(id)
            .ok_or("missing observation")?;
        assert_eq!(point.to_point_sample().value, Some(NGValue::Int32(29)));
        assert_eq!(
            point.slot.origin_epochs.session_epoch,
            Some(generation.session_epoch)
        );
    }
    assert_eq!(harness.ingress.peek_next_attempt()?, next + 1);
    assert_eq!(harness.execute_calls.load(Ordering::Acquire), 2);
    Ok(())
}

#[test]
fn completed_result_from_previous_namespace_is_not_published_or_retried() -> TestResult {
    let harness = Harness::new()?;
    let collector = NGCollector::new(
        Collector::default(),
        Arc::clone(&harness.manager),
        Arc::clone(&harness.metrics),
        CancellationToken::new(),
        harness.runtime.handle().clone(),
    );
    let store = harness.ingress.require_state_store()?;
    let before = store.load_full();
    *harness.change_on_success.lock() = Some(SessionCapabilities {
        namespace_version: 7,
        ..SessionCapabilities::static_default()
    });
    harness
        .runtime
        .block_on(collector.collect_channel_once(1, "planner-channel"))?;
    assert_eq!(harness.execute_calls.load(Ordering::Acquire), 1);
    assert!(
        Arc::ptr_eq(&before, &store.load_full()),
        "old namespace became visible"
    );
    harness
        .runtime
        .block_on(collector.collect_channel_once(1, "planner-channel"))?;
    assert_eq!(harness.planner.compile_count(), 2);
    assert_eq!(harness.execute_calls.load(Ordering::Acquire), 2);
    let latest = store.load_full();
    assert_eq!(latest.version, before.version + 1);
    assert_eq!(
        latest
            .slot_by_point_id(7)
            .ok_or("new namespace")?
            .to_point_sample()
            .value,
        Some(NGValue::Int32(2))
    );
    Ok(())
}

#[test]
fn revision_replacement_rejects_cached_binding_without_consuming_attempt() -> TestResult {
    let harness = Harness::new()?;
    let generation = harness.ingress.generation()?;
    let caps = harness
        .driver
        .session_capabilities(generation)?
        .ok_or("capabilities")?;
    let request = CollectionPlanRequest {
        channel_id: 1,
        cache_key: Harness::key(1, generation.session_epoch.get(), caps, 1),
        max_in_flight: 1,
        generation,
        driver: &harness.driver,
        ingress: &harness.ingress,
        southward_manager: &harness.manager,
    };
    let old = harness.compile(request)?;
    let deadline = Instant::now() + Duration::from_secs(2);
    let late = harness.ingress.begin_collection(
        generation,
        Arc::clone(&old.groups[0].expected),
        deadline,
        CancellationToken::new(),
    )?;
    let output = PlannerTestDriver::observations(late.context(), 99)?;
    harness
        .manager
        .runtime
        .index
        .channels
        .get_mut(&1)
        .ok_or("live channel")?
        .configuration_revision += 1;
    let next = harness.ingress.peek_next_attempt()?;
    assert!(matches!(
        harness.ingress.begin_collection(
            generation,
            Arc::clone(&old.groups[0].expected),
            deadline,
            CancellationToken::new()
        ),
        Err(IngressError::ObsoleteGeneration)
    ));
    assert_eq!(next, harness.ingress.peek_next_attempt()?);
    assert!(matches!(
        late.finish(output),
        Err(IngressError::ObsoleteGeneration)
    ));
    let fresh = harness.compile(request)?;
    assert!(!Arc::ptr_eq(&old, &fresh));
    assert_eq!(harness.planner.compile_count(), 2);
    let current = harness.ingress.begin_collection(
        generation,
        Arc::clone(&fresh.groups[0].expected),
        deadline,
        CancellationToken::new(),
    )?;
    assert_eq!(current.context().identity().attempt, next);
    let output = PlannerTestDriver::observations(current.context(), 101)?;
    assert_eq!(current.finish(output)?.accepted_samples, 2);
    Ok(())
}

#[test]
fn completed_opcua_read_may_shrink_a_chunk_but_cannot_change_its_mapping() -> TestResult {
    let original = SessionCapabilities {
        namespace_version: 1,
        max_items_per_request: 16,
        ..SessionCapabilities::static_default()
    };
    let reduced = SessionCapabilities {
        version: original.version.checked_next().ok_or("version")?,
        max_items_per_request: 2,
        ..original
    };
    for (driver, latest, allowed) in [
        ("opcua", reduced, true),
        (
            "opcua",
            SessionCapabilities {
                namespace_version: 2,
                ..reduced
            },
            false,
        ),
        (
            "opcua",
            SessionCapabilities {
                max_in_flight_requests: 2,
                ..reduced
            },
            false,
        ),
        (
            "opcua",
            SessionCapabilities {
                max_items_per_request: 32,
                ..reduced
            },
            false,
        ),
        (
            "opcua",
            SessionCapabilities {
                max_items_per_request: 0,
                ..reduced
            },
            false,
        ),
        (
            "opcua",
            SessionCapabilities {
                version: original.version,
                ..reduced
            },
            false,
        ),
        ("planner-fixture", reduced, false),
    ] {
        let harness = Harness::with_driver(driver)?;
        let collector = NGCollector::new(
            Collector::default(),
            Arc::clone(&harness.manager),
            Arc::clone(&harness.metrics),
            CancellationToken::new(),
            harness.runtime.handle().clone(),
        );
        let store = harness.ingress.require_state_store()?;
        *harness.capabilities.lock() = Some(original);
        let tick = || {
            harness
                .runtime
                .block_on(collector.collect_channel_once(1, "planner-channel"))
        };
        tick()?;
        let before = store.load_full();
        *harness.change_on_success.lock() = Some(latest);
        tick()?;
        let after = store.load_full();
        assert_eq!(harness.execute_calls.load(Ordering::Acquire), 2);
        assert_eq!(harness.planner.compile_count(), 1);
        assert_eq!(after.version, before.version + 1);
        for id in [7, 8] {
            let sample = after
                .slot_by_point_id(id)
                .ok_or("last point")?
                .to_point_sample();
            assert_eq!(
                sample.value,
                Some(NGValue::Int32(if allowed { 2 } else { 1 })),
                "{driver} {latest:?}"
            );
            assert_eq!(
                sample.freshness,
                if allowed {
                    Freshness::Current
                } else {
                    Freshness::Stale
                }
            );
        }
        tick()?;
        assert_eq!(harness.planner.compile_count(), 2);
        assert_eq!(harness.execute_calls.load(Ordering::Acquire), 3);
        assert_eq!(
            store
                .load()
                .slot_by_point_id(7)
                .ok_or("rebuilt")?
                .to_point_sample()
                .value,
            Some(NGValue::Int32(3))
        );
    }
    Ok(())
}

#[test]
fn registration_denial_covers_the_unstarted_tail_once() -> TestResult {
    let harness = Harness::with_devices("planner-fixture", &[10, 11, 12])?;
    let collector = NGCollector::new(
        Collector::default(),
        Arc::clone(&harness.manager),
        Arc::clone(&harness.metrics),
        CancellationToken::new(),
        harness.runtime.handle().clone(),
    );
    let tick = || {
        harness
            .runtime
            .block_on(collector.collect_channel_once(1, "planner-channel"))
    };
    tick()?;
    assert_eq!(harness.execute_calls.load(Ordering::Acquire), 3);
    let pending = &harness.manager.runtime.pending_ingress;
    let budget = pending.host();
    let baseline = budget.used_bytes();
    let owner = Cancellation::scope(Some(CancellationToken::new().into()), pending.sdk().clone())?;
    let cancellation = budget.used_bytes() - baseline;
    assert!(cancellation > 0);
    drop(owner);
    let array = Layout::array::<(usize, CollectionAttempt)>(3)?.size();
    let store = harness.ingress.require_state_store()?;
    let states = || {
        let snapshot = store.load();
        (7..=12)
            .map(|id| {
                snapshot
                    .slot_by_point_id(id)
                    .map(|view| view.slot.flags.freshness())
            })
            .collect::<Vec<_>>()
    };
    for failed in [2, 1, 3, 0] {
        assert_eq!(states(), [Some(Freshness::Current); 6]);
        let before = store.load().version;
        let calls = harness.execute_calls.load(Ordering::Acquire);
        let remaining = array + cancellation * failed - 1;
        let pin = budget
            .reserve(budget.limit() - baseline - remaining)
            .ok_or("admission pin")?;
        for _ in 0..2 {
            let error = tick().expect_err("one byte short must reject the entire poll");
            if failed > 0 {
                assert!(
                    error.to_string().contains("collection cancellation"),
                    "{error}"
                );
            }
            assert_eq!(harness.execute_calls.load(Ordering::Acquire), calls);
            assert_eq!(states(), [Some(Freshness::Stale); 6]);
            assert_eq!(store.load().version, before + 1);
            assert_eq!(budget.limit() - budget.used_bytes(), remaining);
        }
        drop(pin);
        assert_eq!(budget.used_bytes(), baseline);
        tick()?;
        assert_eq!(harness.execute_calls.load(Ordering::Acquire), calls + 3);
        assert_eq!(states(), [Some(Freshness::Current); 6]);
        assert_eq!(budget.used_bytes(), baseline);
    }
    Ok(())
}

#[test]
fn empty_slot_rejection_prevents_first_publication_by_a_late_poll() -> TestResult {
    let mut survived = Vec::new();
    for mode in [
        "capacity",
        "type",
        "expired",
        "foreign-key",
        "foreign-device",
        "foreign-source",
        "reconnect",
    ] {
        let harness = Harness::new()?;
        let generation = harness.ingress.generation()?;
        let caps = harness
            .driver
            .session_capabilities(generation)?
            .ok_or("session")?;
        let plan = harness.compile(CollectionPlanRequest {
            channel_id: 1,
            cache_key: Harness::key(1, generation.session_epoch.get(), caps, 1),
            max_in_flight: 1,
            generation,
            driver: &harness.driver,
            ingress: &harness.ingress,
            southward_manager: &harness.manager,
        })?;
        let begin = || {
            harness.ingress.begin_collection(
                generation,
                Arc::clone(&plan.groups[0].expected),
                Instant::now() + Duration::from_secs(4),
                CancellationToken::new(),
            )
        };
        let owner = begin()?;
        let old = PlannerTestDriver::observations(owner.context(), 41)?;
        let store = harness.ingress.require_state_store()?;
        let before = store.load_full();
        assert!(before.slot_by_point_id(7).is_none());
        let mut sample = PointSample::observed(
            7,
            Arc::from(if mode == "foreign-key" { "alien" } else { "p7" }),
            if mode == "type" {
                NGValue::Boolean(true)
            } else {
                NGValue::Int32(2)
            },
            Utc::now(),
        );
        if mode == "foreign-source" {
            sample.origin.source_id = Some(Arc::from("independent"));
            sample.origin.source_epoch = Some(9);
        }
        let data = [NorthwardData::Telemetry(TelemetryData::new(
            if mode == "foreign-device" { 11 } else { 10 },
            "planner-device",
            vec![sample],
        ))];
        let budget = harness.manager.runtime.pending_ingress.host();
        let pin = if mode == "capacity" {
            Some(
                budget
                    .reserve(budget.limit() - budget.used_bytes())
                    .ok_or("pin")?,
            )
        } else {
            None
        };
        match mode {
            "type" => assert!(matches!(
                harness.ingress.accept(generation, &data),
                Err(IngressError::TypeMismatch { point_id: 7 })
            )),
            "capacity" => assert!(matches!(
                harness.ingress.accept(generation, &data),
                Err(IngressError::BudgetExceeded { .. })
            )),
            "reconnect" => {
                harness.reconnect()?;
            }
            _ => assert!(matches!(
                harness
                    .ingress
                    .accept_before(generation, &data, Instant::now()),
                Err(IngressError::AdmissionExpired)
            )),
        }
        drop(pin);
        assert!(store.load().slot_by_point_id(7).is_none());
        assert!(!store.has_pending_loss());
        let result = owner.finish(old);
        let current = store.load_full();
        if mode == "reconnect" {
            assert!(matches!(result, Err(IngressError::ObsoleteGeneration)));
        } else if mode.starts_with("foreign-") {
            assert_eq!(result?.accepted_samples, 2);
        } else {
            if !matches!(result, Err(IngressError::ObsoleteCollection))
                || !Arc::ptr_eq(&current, &before)
                || !harness.manager.take_pending_canonical_batches().is_empty()
            {
                survived.push(mode);
            }
            let next = begin()?;
            let outcome = PlannerTestDriver::observations(next.context(), 52)?;
            assert_eq!(next.finish(outcome)?.accepted_samples, 2);
        }
    }
    assert!(
        survived.is_empty(),
        "rejected observations left first publication open: {survived:?}"
    );
    Ok(())
}

#[test]
#[cfg(not(ng_measurement))]
fn write_only_hole_preserves_sparse_capture_without_comparison_sort() -> TestResult {
    for width in [4, 130] {
        let harness = Harness::with_layout("planner-fixture", &[10], width, Some(2))?;
        let generation = harness.ingress.generation()?;
        let caps = harness
            .driver
            .session_capabilities(generation)?
            .ok_or("caps")?;
        let plan = harness.compile(CollectionPlanRequest {
            channel_id: 1,
            cache_key: Harness::key(1, generation.session_epoch.get(), caps, 1),
            max_in_flight: 1,
            generation,
            driver: &harness.driver,
            ingress: &harness.ingress,
            southward_manager: &harness.manager,
        })?;
        let binding = &plan.groups[0].expected;
        assert_eq!(binding.plan().points().len(), width as usize - 1);
        assert!(binding
            .plan()
            .points()
            .iter()
            .all(|point| point.point_id != 9));
        let store = harness.ingress.require_state_store()?;
        for tick in 1..=3 {
            let pinned = store.load_full();
            let attempt = harness.ingress.begin_collection(
                generation,
                Arc::clone(binding),
                Instant::now() + Duration::from_secs(5),
                CancellationToken::new(),
            )?;
            let mut output =
                CollectionOutput::new(attempt.context(), [(10, "planner-device")].into_iter(), 0)?;
            for i in 0..width {
                if i == 2 || (tick != 1 && i == 1) {
                    continue;
                }
                output.project(7 + i, 0, |p| {
                    Ok(Some(PointSample::observed(
                        p.point_id,
                        Arc::clone(&p.point_key),
                        NGValue::Int32(tick),
                        Utc::now(),
                    )))
                })?;
            }
            let result = output.finish(Utc::now())?;
            let mut slots = binding
                .plan()
                .projected(result.coverage())
                .map(|index| {
                    let point = &binding.plan().points()[index];
                    pinned
                        .topology
                        .local_slot_by_id(point.point_id)
                        .ok_or("missing bound slot")
                })
                .collect::<Result<Vec<_>, _>>()?;
            if tick > 1 {
                slots.push(
                    pinned
                        .topology
                        .local_slot_by_id(8)
                        .ok_or("missing previous slot")?,
                );
            }
            let receipt = attempt.finish(result)?;
            let current = store.load();
            let pages = if width == 4 { 1 } else { 3 };
            current.tree.check_publication(
                &pinned.tree,
                slots,
                if tick == 1 { 0 } else { pages },
            )?;
            assert!(current.slot_by_point_id(9).is_none());
            assert_eq!(receipt.failed_points, usize::from(tick != 1));
            if tick > 1 {
                assert_eq!(
                    current
                        .slot_by_point_id(8)
                        .ok_or("stale")?
                        .slot
                        .flags
                        .freshness(),
                    Freshness::Stale
                );
                assert_eq!(
                    pinned
                        .slot_by_point_id(7)
                        .ok_or("pinned")?
                        .to_point_sample()
                        .value,
                    Some(NGValue::Int32(tick - 1))
                );
            }
        }
    }
    Ok(())
}
