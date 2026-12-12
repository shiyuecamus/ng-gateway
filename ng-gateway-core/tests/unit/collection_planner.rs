//! Capability-fenced compiled collection plan caching, invalidation, and lease-lifetime tests.

use super::plan::{ChannelCollectionPlanner, CollectionPlanRequest, CompiledGroupBackend};
use crate::{
    capability::InstalledDefinitions,
    collector::NGCollector,
    southward::{
        bus::SouthwardDataBus,
        index::PointEntry,
        ingress::ChannelSampleIngress,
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
    sample::PointSample,
    value::{data_type::DataType, NGValue},
};
use ng_gateway_native::budget::HostBudgetProvider;
use ng_gateway_runtime::{admission::ByteBudget, allocation::Shared};
use ng_gateway_sdk::{
    admission::{ByteBudget as AdmissionByteBudget, ByteLease},
    allocation::Shared as AllocationShared,
    collection::{
        compiled::CompiledProtocolPlan, output::CollectionOutput, plan::CollectionPlan,
        CollectionContext, CollectionOutcome,
    },
    control::{ControlBindingRequest, ControlContext, ControlOutcome},
    engineering,
    error::{DriverError, DriverResult},
    ingress::{IngressError, IngressGeneration, SampleIngress},
    northward::model::PointMeta,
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
    error::Error,
    iter,
    sync::{
        atomic::{AtomicUsize, Ordering},
        Arc,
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
struct PlannerDevice;
impl RuntimeDevice for PlannerDevice {
    fn id(&self) -> i32 {
        10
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
    id: i32,
    key: String,
    transform: Transform,
}
impl RuntimePoint for PlannerPoint {
    fn id(&self) -> i32 {
        self.id
    }
    fn device_id(&self) -> i32 {
        10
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
        AccessMode::Read
    }
    fn unit(&self) -> Option<&str> {
        None
    }
    fn min_value(&self) -> Option<f64> {
        None
    }
    fn max_value(&self) -> Option<f64> {
        None
    }
    fn transform(&self) -> &Transform {
        &self.transform
    }
}

#[derive(Debug)]
struct MeteredCompiledPlan {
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
        _expected: &Arc<CollectionPlan>,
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
            cache_key: plan_key,
            lease,
        }))
    }

    async fn execute_compiled_plan(
        &self,
        _plan: &Arc<dyn CompiledProtocolPlan>,
        context: CollectionContext,
    ) -> DriverResult<CollectionOutcome> {
        let tick = self.execute_calls.fetch_add(1, Ordering::AcqRel) + 1;
        if let Some(next) = self.change_on_attempt.lock().take() {
            *self.capabilities.lock() = Some(next);
            return Err(DriverError::ServiceUnavailable);
        }
        let now = Utc::now();
        let mut output = CollectionOutput::new(&context, [(10, "planner-device")].into_iter(), 0)?;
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

    fn convert_runtime_device(&self, _model: DeviceModel) -> DriverResult<Arc<dyn RuntimeDevice>> {
        Ok(Arc::new(PlannerDevice))
    }

    fn convert_runtime_point(&self, model: PointModel) -> DriverResult<Arc<dyn RuntimePoint>> {
        Ok(Arc::new(PlannerPoint {
            id: model.id,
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
    ingress: Arc<ChannelSampleIngress>,
    _observer: Arc<dyn Observer>,
    runtime: Runtime,
}

impl Harness {
    fn new() -> Result<Self, Box<dyn Error>> {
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
            iter::once(10),
            manager.runtime.pending_ingress.host().clone(),
        )?;
        prom.install_devices(metric_plan);

        let capabilities = Arc::new(Mutex::new(Some(SessionCapabilities::static_default())));
        let compile_calls = Arc::new(AtomicUsize::new(0));
        let execute_calls = Arc::new(AtomicUsize::new(0));
        let change_on_attempt = Arc::new(Mutex::new(None));
        let original_driver_budget = HostBudgetProvider::retained_sdk(&manager.allocation_budget)?;
        let fixture_driver: AllocationShared<dyn Driver> =
            AllocationShared::try_new(&original_driver_budget, || PlannerTestDriver {
                capabilities: Arc::clone(&capabilities),
                compile_calls: Arc::clone(&compile_calls),
                execute_calls: Arc::clone(&execute_calls),
                change_on_attempt: Arc::clone(&change_on_attempt),
            })?
            .map(|value| value as &dyn Driver);
        let driver = RuntimeDriver::fixture(fixture_driver);

        let factory: Shared<dyn DriverFactory> =
            Shared::try_new(&manager.allocation_budget, || PlannerTestFactory)?
                .map(|value| value as &dyn DriverFactory);
        let artifact = DriverArtifactIdentity {
            checksum: "a".repeat(64),
            driver_type: "planner-fixture".into(),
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

        let device_config: Arc<dyn RuntimeDevice> = Arc::new(PlannerDevice);
        let points: Vec<Arc<dyn RuntimePoint>> = vec![
            Arc::new(PlannerPoint {
                id: 7,
                key: "p7".into(),
                transform: Transform::default(),
            }),
            Arc::new(PlannerPoint {
                id: 8,
                key: "p8".into(),
                transform: Transform::default(),
            }),
        ];
        manager
            .runtime
            .index
            .channel_devices
            .insert(1, Arc::from([10]));
        manager.runtime.index.devices.insert(
            10,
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
                device_id: 10,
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
                Arc::new(PointEntry {
                    point: Arc::clone(point),
                    meta,
                }),
            );
        }
        manager.runtime.index.set_device_points(10, points.clone());

        let mut outcome = manager.runtime.slot_directory.activate_channels_atomic(
            vec![ChannelActivationInput {
                channel_id: 1,
                channel_name: "planner-channel",
                report_type: ReportType::Change,
                devices: vec![DeviceActivationInput {
                    device: device_config.as_ref(),
                    points: points.as_slice(),
                }],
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
            ingress,
            _observer: observer,
            runtime,
        })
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

    let first = harness.planner.get_or_compile(CollectionPlanRequest {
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
        let reused = harness.planner.get_or_compile(CollectionPlanRequest {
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
    let plan = harness.planner.get_or_compile(CollectionPlanRequest {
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
    let _rebuilt = harness.planner.get_or_compile(CollectionPlanRequest {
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
    let request = |epoch| CollectionPlanRequest {
        channel_id: 1,
        cache_key: Harness::key(epoch, 1, caps, 1),
        max_in_flight: 1,
        generation,
        driver: &harness.driver,
        ingress: &harness.ingress,
        southward_manager: &harness.manager,
    };
    let inflight = harness.planner.get_or_compile(request(1))?;
    // Keep working room for one device's sorted descriptors while leaving less than
    // a second protocol plan available until the original in-flight lease retires.
    let pressure = budget
        .reserve(budget.limit() - budget.used_bytes() - PLAN_LEASE_BYTES / 2)
        .ok_or("admit pressure")?;
    assert!(harness.planner.get_or_compile(request(2)).is_err());
    assert_eq!(harness.planner.invalidation_count(), 1);
    drop(inflight);
    drop(harness.planner.get_or_compile(request(2))?);
    drop(harness.planner.get_or_compile(request(3))?);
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
    let inflight_old = harness.planner.get_or_compile(CollectionPlanRequest {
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
    let after_reconnect = harness.planner.get_or_compile(CollectionPlanRequest {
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
    let _after_cap = harness.planner.get_or_compile(CollectionPlanRequest {
        channel_id: 1,
        cache_key: Harness::key(1, 2, caps_v2, 1),
        max_in_flight: 1,
        generation,
        driver: &harness.driver,
        ingress: &harness.ingress,
        southward_manager: &harness.manager,
    })?;

    // 3. Activation change (config reload bumps ActivationGeneration).
    let _after_activation = harness.planner.get_or_compile(CollectionPlanRequest {
        channel_id: 1,
        cache_key: Harness::key(2, 2, caps_v2, 1),
        max_in_flight: 1,
        generation,
        driver: &harness.driver,
        ingress: &harness.ingress,
        southward_manager: &harness.manager,
    })?;

    // 4. Concurrency profile change (1 -> 4).
    let after_concurrency = harness.planner.get_or_compile(CollectionPlanRequest {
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
        for _ in 0..5 {
            collector.collect_channel_once(1, "planner-channel").await?;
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
    let generation = harness.ingress.generation()?;
    let stale = IngressGeneration {
        session_epoch: generation.session_epoch.saturating_sub(1),
        ..generation
    };
    let caps = (*harness.capabilities.lock()).ok_or("capabilities")?;
    let expected = harness.planner.get_or_compile(CollectionPlanRequest {
        channel_id: 1,
        cache_key: Harness::key(1, generation.session_epoch, caps, 1),
        max_in_flight: 1,
        generation,
        driver: &harness.driver,
        ingress: &harness.ingress,
        southward_manager: &harness.manager,
    })?;
    let next = harness.ingress.peek_next_attempt()?;
    let rejected = harness.ingress.begin_collection(
        stale,
        Arc::clone(&expected.groups[0].expected),
        Instant::now() + Duration::from_secs(1),
        CancellationToken::new(),
    );
    assert!(matches!(rejected, Err(IngressError::ObsoleteGeneration)));
    assert_eq!(harness.ingress.peek_next_attempt()?, next);
    Ok(())
}
