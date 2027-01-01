//! Protocol adapters for benchmark harness.
//!
//! This module provides a unified way to create driver instances, build runtime
//! device/point topologies, and run collection operations across different
//! southward protocols (e.g. Modbus, OPC UA) using the exact same capability-fenced
//! compiled plan invalidation rules as the production collector.

#[cfg(feature = "modbus")]
pub mod modbus;
#[cfg(feature = "opcua")]
pub mod opcua;

use crate::ingress::ReadBenchmarkIngress;
use ng_gateway_models::{
    collection::CollectionPlanCacheKey,
    generation::{ActivationGeneration, SessionGeneration},
};
use ng_gateway_sdk::{
    admission::ByteBudget,
    allocation::Shared,
    collection::{
        compiled::CompiledProtocolPlan, plan::CollectionPlan, CollectionContext,
        CollectionIdentity, CollectionOutcome,
    },
    error::{DriverError, DriverResult},
    ingress::SampleIngress,
    southward::{Driver, RuntimeDevice, RuntimePoint},
};
use std::{
    fmt::{Debug, Formatter, Result as FmtResult},
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc, Mutex,
    },
    time::{Duration, Instant},
};
use tokio_util::sync::CancellationToken;

/// A pre-built grouping item for compiled collection: (device, points_of_device).
///
/// # Rationale
/// This type alias keeps signatures readable and avoids `clippy::type_complexity`
/// in the benchmark harness code.
pub type PointsByDeviceItem = (Arc<dyn RuntimeDevice>, Arc<[Arc<dyn RuntimePoint>]>);

/// Points grouped by device for efficient compiled collection calls.
pub type PointsByDevice = Vec<PointsByDeviceItem>;

/// Cached compiled protocol plan bound to one exact [`CollectionPlanCacheKey`].
struct CachedBenchmarkPlan {
    cache_key: CollectionPlanCacheKey,
    expected: Arc<CollectionPlan>,
    compiled: Arc<dyn CompiledProtocolPlan>,
}

/// A single channel runtime unit under test: driver + runtime objects.
pub struct ChannelRuntime {
    /// Channel index in the benchmark scenario (0-based).
    pub channel_idx: usize,
    /// The driver instance for this channel.
    pub driver: Shared<dyn Driver>,
    /// Live session-epoch ingress tracker bound to the driver's supervision observer.
    ingress: Arc<ReadBenchmarkIngress>,
    /// Business devices attached to this channel.
    pub devices: Vec<Arc<dyn RuntimeDevice>>,
    /// Points grouped by device id, pre-built as Arc slices for collect calls.
    pub points_by_device: PointsByDevice,
    /// Cached compiled protocol plan and expected coverage keyed by [`CollectionPlanCacheKey`].
    cached_plan: Mutex<Option<CachedBenchmarkPlan>>,
    /// Monotonic collection attempt counter matching production collector identity.
    next_attempt: AtomicU64,
    /// Number of full protocol plan compilations performed on this runtime.
    compile_count: AtomicU64,
}

impl Debug for ChannelRuntime {
    fn fmt(&self, f: &mut Formatter<'_>) -> FmtResult {
        f.debug_struct("ChannelRuntime")
            .field("channel_idx", &self.channel_idx)
            .field("devices", &self.devices.len())
            .field("points_by_device", &self.points_by_device.len())
            .field("compile_count", &self.compile_count.load(Ordering::Acquire))
            .finish()
    }
}

impl ChannelRuntime {
    /// Construct a benchmark channel runtime with an empty capability-fenced plan cache.
    pub fn new(
        channel_idx: usize,
        driver: Shared<dyn Driver>,
        ingress: Arc<ReadBenchmarkIngress>,
        devices: Vec<Arc<dyn RuntimeDevice>>,
        points_by_device: PointsByDevice,
    ) -> Self {
        Self {
            channel_idx,
            driver,
            ingress,
            devices,
            points_by_device,
            cached_plan: Mutex::new(None),
            next_attempt: AtomicU64::new(0),
            compile_count: AtomicU64::new(0),
        }
    }

    /// Return the total number of compiled protocol plans built for this channel.
    #[cfg(test)]
    pub fn compile_count(&self) -> u64 {
        self.compile_count.load(Ordering::Acquire)
    }

    /// Drop any cached compiled plan immediately.
    fn invalidate_plan(&self) {
        if let Ok(mut guard) = self.cached_plan.lock() {
            *guard = None;
        }
    }

    /// Start the driver.
    pub async fn start(&self) -> DriverResult<()> {
        self.driver.start().await
    }

    /// Stop the driver and clear any cached compiled plan.
    pub async fn stop(&self) -> DriverResult<()> {
        self.invalidate_plan();
        self.driver.stop().await
    }

    /// Perform one collection cycle using production capability-fenced plan caching rules.
    ///
    /// Invalidates the cached plan and refuses collection whenever the session is inactive,
    /// `session_capabilities` returns `None`, or any field of [`CollectionPlanCacheKey`]
    /// (`activation_generation`, `session_generation`, `capabilities`, `concurrency_profile`)
    /// diverges from the cached plan.
    pub async fn collect_once(&self) -> DriverResult<CollectionOutcome> {
        let generation = match self.ingress.generation() {
            Ok(gen) => gen,
            Err(_) => {
                self.invalidate_plan();
                return Err(DriverError::ServiceUnavailable);
            }
        };
        let Some(session_generation) = SessionGeneration::from_raw(generation.session_epoch.get())
        else {
            self.invalidate_plan();
            return Err(DriverError::ServiceUnavailable);
        };

        // Parity with production collector: never fabricate or reuse a plan while capabilities are None.
        let Some(capabilities) = self.driver.session_capabilities(generation)? else {
            self.invalidate_plan();
            return Err(DriverError::ServiceUnavailable);
        };

        let profile = self.driver.collector_concurrency_profile();
        let plan_key = CollectionPlanCacheKey {
            activation_generation: ActivationGeneration::initial(),
            session_generation,
            capabilities,
            concurrency_profile: u16::try_from(profile.get()).unwrap_or(u16::MAX),
        };

        let (expected, compiled) = {
            let mut guard = self
                .cached_plan
                .lock()
                .map_err(|_| DriverError::ServiceUnavailable)?;
            if let Some(cached) = guard.as_ref().filter(|item| item.cache_key == plan_key) {
                (Arc::clone(&cached.expected), Arc::clone(&cached.compiled))
            } else {
                let budget = ByteBudget::try_new(16 * 1024 * 1024)
                    .map_err(|_| DriverError::ServiceUnavailable)?;
                let expected = CollectionPlan::from_items(&self.points_by_device, budget.clone())?;
                let compiled = self.driver.compile_collection_plan(
                    generation,
                    &self.points_by_device,
                    &expected,
                    plan_key,
                    &budget,
                )?;
                self.compile_count.fetch_add(1, Ordering::AcqRel);
                *guard = Some(CachedBenchmarkPlan {
                    cache_key: plan_key,
                    expected: Arc::clone(&expected),
                    compiled: Arc::clone(&compiled),
                });
                (expected, compiled)
            }
        };

        let attempt = self
            .next_attempt
            .fetch_add(1, Ordering::AcqRel)
            .checked_add(1)
            .ok_or(DriverError::ServiceUnavailable)?;
        let context = CollectionContext::new(
            CollectionIdentity {
                generation,
                attempt,
            },
            expected,
            Instant::now() + Duration::from_secs(30),
            CancellationToken::new(),
        )?;
        self.driver.execute_compiled_plan(&compiled, context).await
    }
}

#[cfg(test)]
mod tests {
    use super::{ChannelRuntime, PointsByDevice};
    use crate::ingress::ReadBenchmarkIngress;
    use ng_gateway_models::{
        collection::{CollectionPlanCacheKey, SessionCapabilities},
        control::binding::{ControlBinding, PhysicalAuthorityId},
        generation::CapabilityVersion,
        value::{data_type::DataType, NGValue},
    };
    use ng_gateway_sdk::{
        admission::ByteBudget,
        allocation::Shared,
        collection::{
            compiled::CompiledProtocolPlan, output::CollectionOutput, plan::CollectionPlan,
            CollectionContext, CollectionOutcome,
        },
        control::{ControlBindingRequest, ControlContext, ControlOutcome},
        error::{DriverError, DriverResult},
        ingress::IngressGeneration,
        southward::{
            concurrency::CollectorConcurrencyProfile,
            types::{AccessMode, DataPointType, Status},
            CollectItem, Driver, RuntimeAction, RuntimeDevice, RuntimeParameter, RuntimePoint,
        },
        supervision::state::{ConnectionState, Phase},
        transform::Transform,
    };
    use std::{
        future::Future,
        pin::Pin,
        sync::{
            atomic::{AtomicU64, Ordering},
            Arc, Mutex,
        },
        time::SystemTime,
    };
    use tokio::sync::watch;

    #[derive(Debug)]
    struct BenchStubDevice;
    impl RuntimeDevice for BenchStubDevice {
        fn id(&self) -> i32 {
            1
        }
        fn channel_id(&self) -> i32 {
            1
        }
        fn device_name(&self) -> &str {
            "bench-dev"
        }
        fn device_type(&self) -> &str {
            "bench"
        }
        fn status(&self) -> Status {
            Status::Enabled
        }
    }

    #[derive(Debug)]
    struct BenchStubPoint;
    impl RuntimePoint for BenchStubPoint {
        fn id(&self) -> i32 {
            10
        }
        fn device_id(&self) -> i32 {
            1
        }
        fn name(&self) -> &str {
            "p10"
        }
        fn key(&self) -> &str {
            "p10"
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
        fn min_value(&self) -> Option<ng_gateway_models::value::range::NumericBound> {
            None
        }
        fn max_value(&self) -> Option<ng_gateway_models::value::range::NumericBound> {
            None
        }
        fn transform(&self) -> &Transform {
            static DEFAULT: Transform = Transform {
                transform_data_type: None,
                transform_scale: None,
                transform_offset: None,
                transform_negate: false,
            };
            &DEFAULT
        }
    }

    #[derive(Debug)]
    struct BenchStubPlan {
        key: CollectionPlanCacheKey,
    }
    impl CompiledProtocolPlan for BenchStubPlan {
        fn cache_key(&self) -> CollectionPlanCacheKey {
            self.key
        }
        fn retained_bytes(&self) -> usize {
            64
        }
    }

    struct CapabilityDriver {
        capabilities: Mutex<Option<SessionCapabilities>>,
        compiles: AtomicU64,
        executions: AtomicU64,
        last_attempt: AtomicU64,
        state_rx: watch::Receiver<Arc<ConnectionState>>,
    }

    impl CapabilityDriver {
        fn new(initial: Option<SessionCapabilities>) -> Self {
            let (_, state_rx) = watch::channel(ConnectionState::arc_now(Phase::Connected, 1));
            Self {
                capabilities: Mutex::new(initial),
                compiles: AtomicU64::new(0),
                executions: AtomicU64::new(0),
                last_attempt: AtomicU64::new(0),
                state_rx,
            }
        }
    }

    impl Driver for CapabilityDriver {
        fn start<'life0, 'async_trait>(
            &'life0 self,
        ) -> Pin<Box<dyn Future<Output = DriverResult<()>> + Send + 'async_trait>>
        where
            'life0: 'async_trait,
            Self: 'async_trait,
        {
            Box::pin(async { Ok(()) })
        }

        fn stop<'life0, 'async_trait>(
            &'life0 self,
        ) -> Pin<Box<dyn Future<Output = DriverResult<()>> + Send + 'async_trait>>
        where
            'life0: 'async_trait,
            Self: 'async_trait,
        {
            Box::pin(async { Ok(()) })
        }

        fn subscribe_connection_state(&self) -> watch::Receiver<Arc<ConnectionState>> {
            self.state_rx.clone()
        }

        fn collector_concurrency_profile(&self) -> CollectorConcurrencyProfile {
            CollectorConcurrencyProfile::serial()
        }

        fn session_capabilities(
            &self,
            _: IngressGeneration,
        ) -> DriverResult<Option<SessionCapabilities>> {
            Ok(*self
                .capabilities
                .lock()
                .map_err(|_| DriverError::ServiceUnavailable)?)
        }

        fn compile_collection_plan(
            &self,
            _: IngressGeneration,
            _: &[CollectItem],
            _: &Arc<CollectionPlan>,
            plan_key: CollectionPlanCacheKey,
            _: &ByteBudget,
        ) -> DriverResult<Arc<dyn CompiledProtocolPlan>> {
            self.compiles.fetch_add(1, Ordering::AcqRel);
            Ok(Arc::new(BenchStubPlan { key: plan_key }))
        }

        fn execute_compiled_plan<'life0, 'life1, 'async_trait>(
            &'life0 self,
            _: &'life1 Arc<dyn CompiledProtocolPlan>,
            context: CollectionContext,
        ) -> Pin<Box<dyn Future<Output = DriverResult<CollectionOutcome>> + Send + 'async_trait>>
        where
            'life0: 'async_trait,
            'life1: 'async_trait,
            Self: 'async_trait,
        {
            let attempt = context.identity().attempt;
            self.last_attempt.store(attempt, Ordering::Release);
            self.executions.fetch_add(1, Ordering::AcqRel);
            Box::pin(async move {
                let output = CollectionOutput::new(&context, [(1, "bench-dev")].into_iter(), 0)?;
                output.finish(SystemTime::now().into())
            })
        }

        fn resolve_control_binding(
            &self,
            _: PhysicalAuthorityId,
            _: ControlBindingRequest<'_>,
        ) -> DriverResult<ControlBinding> {
            Err(DriverError::ServiceUnavailable)
        }

        fn write_point<'life0, 'life1, 'async_trait>(
            &'life0 self,
            _: Arc<dyn RuntimeDevice>,
            _: Arc<dyn RuntimePoint>,
            _: &'life1 NGValue,
            _: ControlContext,
        ) -> Pin<Box<dyn Future<Output = DriverResult<ControlOutcome>> + Send + 'async_trait>>
        where
            'life0: 'async_trait,
            'life1: 'async_trait,
            Self: 'async_trait,
        {
            Box::pin(async { Err(DriverError::ServiceUnavailable) })
        }

        fn execute_action<'life0, 'async_trait>(
            &'life0 self,
            _: Arc<dyn RuntimeDevice>,
            _: Arc<dyn RuntimeAction>,
            _: Vec<(Arc<dyn RuntimeParameter>, NGValue)>,
            _: ControlContext,
        ) -> Pin<Box<dyn Future<Output = DriverResult<ControlOutcome>> + Send + 'async_trait>>
        where
            'life0: 'async_trait,
            Self: 'async_trait,
        {
            Box::pin(async { Err(DriverError::ServiceUnavailable) })
        }
    }

    #[tokio::test]
    async fn bench_plan_cache_matches_production_capability_and_session_invalidation() {
        let budget = ByteBudget::try_new(8 * 1024 * 1024).expect("budget");
        let cap_v1 = SessionCapabilities {
            version: CapabilityVersion::initial(),
            pdu_bytes: 240,
            namespace_version: 11,
            max_items_per_request: 64,
            max_in_flight_requests: 1,
        };
        let cap_v2 = SessionCapabilities {
            version: CapabilityVersion::initial()
                .checked_next()
                .expect("next capability version"),
            pdu_bytes: 480,
            namespace_version: 22,
            max_items_per_request: 128,
            max_in_flight_requests: 2,
        };
        let driver_shared =
            Shared::try_new(&budget, || CapabilityDriver::new(Some(cap_v1))).expect("driver");
        let driver_inspect = Shared::clone(&driver_shared);
        let driver: Shared<dyn Driver> = driver_shared.map(|d| d as &dyn Driver);

        let ingress = Arc::new(ReadBenchmarkIngress::new());
        let dev: Arc<dyn RuntimeDevice> = Arc::new(BenchStubDevice);
        let pts: Arc<[Arc<dyn RuntimePoint>]> =
            Arc::from([Arc::new(BenchStubPoint) as Arc<dyn RuntimePoint>]);
        let items: PointsByDevice = vec![(Arc::clone(&dev), pts)];
        let runtime = ChannelRuntime::new(0, driver, Arc::clone(&ingress), vec![dev], items);

        // Before session activation, collection fails closed.
        assert!(matches!(
            runtime.collect_once().await,
            Err(DriverError::ServiceUnavailable)
        ));
        assert_eq!(runtime.compile_count(), 0);

        // Session 1: steady-state compiles once and increments attempt monotonically.
        ingress.on_connection_phase(Phase::Connecting);
        runtime.collect_once().await.expect("tick 1");
        runtime.collect_once().await.expect("tick 2");
        assert_eq!(runtime.compile_count(), 1);
        assert_eq!(driver_inspect.compiles.load(Ordering::Acquire), 1);
        assert_eq!(driver_inspect.executions.load(Ordering::Acquire), 2);
        assert_eq!(driver_inspect.last_attempt.load(Ordering::Acquire), 2);

        // Capability unknown (`None`): invalidates cache and refuses reuse (no static_default fallback).
        *driver_inspect.capabilities.lock().expect("lock") = None;
        assert!(matches!(
            runtime.collect_once().await,
            Err(DriverError::ServiceUnavailable)
        ));
        assert_eq!(runtime.compile_count(), 1);

        // Capability restored with updated negotiated parameters: triggers exact recompile.
        *driver_inspect.capabilities.lock().expect("lock") = Some(cap_v2);
        runtime.collect_once().await.expect("tick 3");
        runtime.collect_once().await.expect("tick 4");
        assert_eq!(runtime.compile_count(), 2);
        assert_eq!(driver_inspect.last_attempt.load(Ordering::Acquire), 4);

        // Reconnect bumps session_epoch: invalidates cache and recompiles once for session 2.
        ingress.on_connection_phase(Phase::Disconnected);
        assert!(matches!(
            runtime.collect_once().await,
            Err(DriverError::ServiceUnavailable)
        ));
        ingress.on_connection_phase(Phase::Connecting);
        runtime.collect_once().await.expect("tick 5");
        assert_eq!(runtime.compile_count(), 3);
        assert_eq!(driver_inspect.last_attempt.load(Ordering::Acquire), 5);
    }
}
