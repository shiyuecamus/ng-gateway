use super::{sample_bytes, ChannelSampleIngress, CommitPause};
use crate::southward::{
    bus::SouthwardDataBus, index::PointEntry, observer::SouthwardChannelObserverFactory,
    topology::ChannelActivationState, ChannelInstance, DeviceInitTriple, DeviceInstance,
    NGSouthwardManager,
};
use async_trait::async_trait;
use bytes::Bytes;
use chrono::Utc;
use dashmap::DashMap;
use ng_gateway_common::metrics::NGMetricsHub;
use ng_gateway_error::NGError;
use ng_gateway_models::{
    entities::{action, channel, device, point},
    settings::Southward,
};
use ng_gateway_sdk::ingress::SourceTimeUpdate;
use ng_gateway_sdk::sample::time::{ProtocolTimeKind, ProtocolTimestamp, SourceTimeStatus};
use ng_gateway_sdk::{
    collection::{CollectionContext, CollectionIdentity, CollectionOutcome, CollectionPoint},
    control::{ControlBindingRequest, ControlContext, ControlOutcome},
    control_binding::{ControlBinding, PhysicalAuthorityId},
    error::{DriverError, DriverResult},
    ingress::{IngressError, IngressGeneration, PointPatch, SampleIngress, SourceTimestamp},
    northward::{
        model::{PointMeta, TelemetryData},
        NorthwardData,
    },
    sample::{Freshness, PointSample, QualityValidity, SampleOrigin, SourceQuality},
    southward::{
        model::{
            ActionModel, ChannelModel, ConnectionPolicy, DeviceModel, PointModel,
            SouthwardInitContext,
        },
        types::{
            AccessMode, CollectionType, DataPointType, DataType, DeviceState, ReportType, Status,
        },
        CollectItem, Driver, DriverConfig, DriverFactory, RuntimeAction, RuntimeChannel,
        RuntimeDevice, RuntimeParameter, RuntimePoint,
    },
    supervision::{
        observer::{Observer, ObserverFactory, SouthwardObserverLabels},
        state::{ConnectionState, Phase},
    },
    transform::Transform,
    value::NGValue,
};
use std::{
    collections::HashMap,
    error::Error,
    sync::{
        atomic::{AtomicUsize, Ordering},
        Arc,
    },
    time::{Duration, Instant},
};
use tokio::sync::watch;
use tokio_util::sync::CancellationToken;

#[path = "ingress/goose_tests.rs"]
pub(crate) mod goose;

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
        DataPointType::Telemetry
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
            tokio::time::sleep(Duration::from_millis(u64::try_from(delay).map_err(
                |_| DriverError::ConfigurationError("fixture delay overflow".into()),
            )?))
            .await;
        }
        if self
            .fail_stops
            .fetch_update(Ordering::AcqRel, Ordering::Acquire, |remaining| {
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
    async fn collect_data(
        &self,
        _: &[CollectItem],
        context: ng_gateway_sdk::collection::CollectionContext,
    ) -> DriverResult<ng_gateway_sdk::collection::CollectionOutcome> {
        let data = context
            .run(async {
                Err(DriverError::ExecutionError(
                    "fixture does not collect".into(),
                ))
            })
            .await?;
        ng_gateway_sdk::collection::CollectionOutcome::from_data(&context, data)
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
    fn subscribe_connection_state(&self) -> watch::Receiver<Arc<ConnectionState>> {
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
    async fn create_driver(&self, _: SouthwardInitContext) -> DriverResult<Box<dyn Driver>> {
        self.creations.fetch_add(1, Ordering::AcqRel);
        Ok(Box::new(TestDriver {
            stops: Arc::clone(&self.stops),
            fail_stops: Arc::clone(&self.fail_stops),
            stop_delay_ms: Arc::clone(&self.stop_delay_ms),
        }))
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
        let inputs = std::mem::take(&mut model.inputs)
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
    model: ng_gateway_sdk::southward::model::Parameter,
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
    fn default_value(&self) -> Option<&serde_json::Value> {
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
    factory_calls: Arc<AtomicUsize>,
    factory_stops: Arc<AtomicUsize>,
    factory_fail_stops: Arc<AtomicUsize>,
    factory_stop_delay_ms: Arc<AtomicUsize>,
    manager: NGSouthwardManager,
    ingress: Arc<ChannelSampleIngress>,
    observer: Arc<dyn Observer>,
    bus: Arc<SouthwardDataBus>,
}
impl Fixture {
    fn new(kind: DataType, config: Southward) -> Result<Self, Box<dyn Error>> {
        let metrics = Arc::new(NGMetricsHub::new()?);
        let manager = NGSouthwardManager::new(
            Arc::new(DashMap::new()),
            Arc::clone(&metrics),
            Arc::new(config),
            Arc::new(ng_gateway_sdk::revocation::Unavailable),
            Arc::new(ng_gateway_sdk::engineering::Unavailable),
        )?;
        let bus = Arc::new(SouthwardDataBus::new());
        let prom = metrics.register_southward_channel_metrics(1, Arc::from("test"))?;
        let ingress =
            ChannelSampleIngress::new(&manager.runtime, Arc::clone(&bus), Arc::clone(&prom), 1)?;
        let driver: Arc<dyn Driver> = Arc::new(TestDriver::default());
        let factory_calls = Arc::new(AtomicUsize::new(0));
        let factory_stops = Arc::new(AtomicUsize::new(0));
        let factory_fail_stops = Arc::new(AtomicUsize::new(0));
        let factory_stop_delay_ms = Arc::new(AtomicUsize::new(0));
        let factory: Arc<dyn DriverFactory + Send + Sync> = Arc::new(TestFactory {
            creations: Arc::clone(&factory_calls),
            stops: Arc::clone(&factory_stops),
            fail_stops: Arc::clone(&factory_fail_stops),
            stop_delay_ms: Arc::clone(&factory_stop_delay_ms),
        });
        let artifact = ng_gateway_models::domain::driver::DriverArtifactIdentity {
            checksum: "a".repeat(64),
            driver_type: "fixture".into(),
            version: "1.0.0".into(),
            boot_contract: ng_gateway_sdk::sdk::SDK_BOOT_CONTRACT.into(),
            sdk_version: ng_gateway_sdk::sdk::SDK_VERSION.into(),
            os_type: ng_gateway_models::enums::common::OsType::Mac,
            os_arch: ng_gateway_models::enums::common::OsArch::X86_64,
            size: 1,
        };
        manager.southward_registry.insert(
            1,
            super::super::loader::SouthwardRegistration::fixture(
                Arc::clone(&factory),
                artifact.clone(),
            ),
        );
        manager.runtime.index.channels.insert(
            1,
            ChannelInstance {
                configuration_revision: 1,
                ingress: Arc::clone(&ingress),
                driver: Arc::clone(&driver),
                driver_factory: factory,
                driver_artifact: artifact,
                config: Arc::new(Channel::default()),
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
                driver,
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
                transform: Transform::default(),
                minimum: None,
                maximum: None,
            });
            let meta = Arc::new(PointMeta {
                point_id: id,
                channel_id: 1,
                channel_name: Arc::from("channel"),
                device_id: 10,
                device_name: Arc::from("device"),
                point_name: Arc::from(key.as_str()),
                point_key: Arc::from(key),
                data_type: kind,
                point_type: DataPointType::Telemetry,
                access_mode: AccessMode::Read,
                unit: None,
                min_value: None,
                max_value: None,
                transform: Transform::default(),
                description: None,
            });
            manager.runtime.index.point_entries_by_id.insert(
                id,
                Arc::new(PointEntry {
                    point: Arc::clone(&point),
                    meta,
                }),
            );
            points.push(point);
        }
        manager.runtime.index.set_device_points(10, points);
        let observer = SouthwardChannelObserverFactory::new(1, prom, metrics, Arc::clone(&ingress))
            .create_southward(SouthwardObserverLabels {
                channel_id: 1,
                driver_kind: Arc::from("test"),
            });
        let fixture = Self {
            factory_calls,
            factory_stops,
            factory_fail_stops,
            factory_stop_delay_ms,
            manager,
            ingress,
            observer,
            bus,
        };
        fixture.phase(Phase::Connecting);
        Ok(fixture)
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
        let driver = Arc::clone(
            &self
                .manager
                .runtime
                .index
                .channels
                .get(&1)
                .ok_or("missing channel")?
                .driver,
        );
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
            transform: Transform::default(),
            minimum: None,
            maximum: None,
        });
        let meta = Arc::new(PointMeta {
            point_id: 9,
            channel_id: 1,
            channel_name: Arc::from("channel"),
            device_id: 11,
            device_name: Arc::from("other"),
            point_name: Arc::from("point-9"),
            point_key: Arc::from("point-9"),
            data_type: DataType::Int32,
            point_type: DataPointType::Telemetry,
            access_mode: AccessMode::Read,
            unit: None,
            min_value: None,
            max_value: None,
            transform: Transform::default(),
            description: None,
        });
        self.manager.runtime.index.point_entries_by_id.insert(
            9,
            Arc::new(PointEntry {
                point: Arc::clone(&point),
                meta,
            }),
        );
        self.manager
            .runtime
            .index
            .set_device_points(11, vec![point]);
        Ok(())
    }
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
            .accept_patches(generation, std::slice::from_ref(&quality)),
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
    assert!(admitted.admitted_at < deadline);
    assert_eq!(admitted.receipt.accepted_samples, 1);
    let receipt = fixture
        .ingress
        .accept_patches(generation, std::slice::from_ref(&quality))?;
    assert_eq!(receipt.accepted_samples, 1);
    assert_eq!(receipt.changed_samples, 1);
    let snapshot = fixture
        .manager
        .get_device_snapshot(10)
        .ok_or("missing patched snapshot")?;
    let current = &snapshot.telemetry[&7].sample;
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
        .accept_patches(generation, std::slice::from_ref(&value))?;
    let snapshot = fixture
        .manager
        .get_device_snapshot(10)
        .ok_or("missing updated snapshot")?;
    let current = &snapshot.telemetry[&7].sample;
    assert_eq!(current.value, Some(NGValue::Int32(20)));
    assert_eq!(
        current.source_quality.validity,
        QualityValidity::Questionable
    );
    assert_eq!(current.source_time, None);
    assert_eq!(current.source_time_status, SourceTimeStatus::NotProvided);
    assert_eq!(current.protocol_time, None);
    let updated_time = source_time + chrono::Duration::seconds(1);
    let mut timestamp = point_patch(7, generation);
    timestamp.source_time = Some(SourceTimeUpdate::Provided(SourceTimestamp {
        time: updated_time,
        quality: None,
    }));
    fixture
        .ingress
        .accept_patches(generation, std::slice::from_ref(&timestamp))?;
    let snapshot = fixture
        .manager
        .get_device_snapshot(10)
        .ok_or("missing timestamp update")?;
    let current = &snapshot.telemetry[&7].sample;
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
            .accept_patches(generation, std::slice::from_ref(&wrong_source)),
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
    assert_eq!(snapshot.telemetry[&7].sample.value, Some(NGValue::Int32(7)));
    assert_eq!(snapshot.telemetry[&8].sample.value, Some(NGValue::Int32(8)));
    assert_eq!(snapshot.telemetry[&7].sample.freshness, Freshness::Stale);
    assert_eq!(snapshot.telemetry[&8].sample.freshness, Freshness::Stale);
    fixture.phase(Phase::Reconnecting);
    assert!(matches!(
        fixture
            .ingress
            .accept_patches(generation, std::slice::from_ref(&first)),
        Err(IngressError::Inactive)
    ));
    fixture.phase(Phase::Connecting);
    let new_generation = fixture.ingress.generation()?;
    let mut next = point_patch(7, new_generation);
    next.value = Some(NGValue::Int32(71));
    assert!(matches!(
        fixture
            .ingress
            .accept_patches(new_generation, std::slice::from_ref(&next)),
        Err(IngressError::MissingBaseline { point_id: 7 })
    ));
    Ok(())
}

#[test]
fn oversized_partial_report_preserves_value_and_invalidates_matching_freshness(
) -> Result<(), Box<dyn Error>> {
    let mut fixture_sample = sample(7, NGValue::Binary(Bytes::from(vec![1; 16])));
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
    patch.value = Some(NGValue::Binary(Bytes::from(vec![2; 64])));
    assert!(matches!(
        fixture
            .ingress
            .accept_patches(generation, std::slice::from_ref(&patch)),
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
        snapshot.telemetry[&7].sample.value,
        Some(NGValue::Binary(Bytes::from(vec![1; 16])))
    );
    assert_eq!(snapshot.telemetry[&7].sample.freshness, Freshness::Stale);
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
    let budget = Arc::clone(&fixture.manager.runtime.pending_ingress_budget);
    let collection = CollectionContext::new(
        CollectionIdentity {
            generation,
            attempt: 1,
        },
        coverage(),
        Instant::now() + Duration::from_secs(1),
        CancellationToken::new(),
        Arc::clone(&budget),
    )?;
    let pending = CollectionOutcome::from_data(
        &collection,
        vec![NorthwardData::Telemetry(TelemetryData::new(
            10,
            "device",
            vec![sample(7, NGValue::Int32(7))],
        ))],
    )?;
    assert!(budget.used_bytes() > 0);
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
            .accept_patches(generation, std::slice::from_ref(&patch)),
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
    assert_eq!(snapshot.telemetry[&7].sample.value, Some(NGValue::Int32(7)));
    assert_eq!(snapshot.telemetry[&7].sample.freshness, Freshness::Stale);
    drop(occupied);
    drop(pending);
    assert_eq!(budget.used_bytes(), 0);
    Ok(())
}

fn coverage() -> Arc<[CollectionPoint]> {
    [7, 8]
        .into_iter()
        .map(|point_id| CollectionPoint {
            device_id: 10,
            point_id,
            point_key: Arc::from(format!("point-{point_id}")),
            kind: DataPointType::Telemetry,
        })
        .collect::<Vec<_>>()
        .into()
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
        coverage(),
        Instant::now() + Duration::from_secs(1),
        CancellationToken::new(),
    )?;
    let data = NorthwardData::Telemetry(TelemetryData::new(
        10,
        "device",
        vec![sample(7, NGValue::UInt16(3))],
    ));
    let outcome = CollectionOutcome::from_data(attempt.context(), vec![data])?;
    let receipt = attempt.finish(outcome)?;
    assert_eq!(receipt.accepted_samples, 1);
    assert_eq!(receipt.failed_points, 1);
    let snapshot = fixture
        .manager
        .runtime
        .device_snapshots
        .get(&10)
        .ok_or("missing snapshot")?;
    assert_eq!(
        snapshot.telemetry[&7].sample.value,
        Some(NGValue::UInt16(3))
    );
    assert_eq!(snapshot.telemetry[&7].sample.freshness, Freshness::Current);
    assert_eq!(
        snapshot.telemetry[&8].sample.value,
        Some(NGValue::UInt16(2))
    );
    assert_eq!(snapshot.telemetry[&8].sample.freshness, Freshness::Stale);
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
        coverage(),
        Instant::now() + Duration::from_secs(1),
        CancellationToken::new(),
    )?;
    let old_result = CollectionOutcome::from_data(
        old.context(),
        vec![NorthwardData::Telemetry(TelemetryData::new(
            10,
            "device",
            vec![sample(7, NGValue::UInt16(9))],
        ))],
    )?;
    let newer = fixture.ingress.begin_collection(
        coverage(),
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
        .runtime
        .device_snapshots
        .get(&10)
        .ok_or("missing snapshot")?;
    assert_eq!(
        snapshot.telemetry[&7].sample.value,
        Some(NGValue::UInt16(4))
    );
    assert_eq!(
        snapshot.telemetry[&8].sample.value,
        Some(NGValue::UInt16(5))
    );
    assert_eq!(snapshot.telemetry[&7].sample.freshness, Freshness::Current);
    assert_eq!(snapshot.telemetry[&8].sample.freshness, Freshness::Current);
    Ok(())
}

#[test]
fn collection_valid_prefix_is_not_committed_when_later_envelope_is_invalid(
) -> Result<(), Box<dyn Error>> {
    let fixture = Fixture::new(DataType::UInt16, Southward::default())?;
    fixture.accept(vec![
        sample(7, NGValue::UInt16(1)),
        sample(8, NGValue::UInt16(2)),
    ])?;
    let attempt = fixture.ingress.begin_collection(
        coverage(),
        Instant::now() + Duration::from_secs(1),
        CancellationToken::new(),
    )?;
    let outcome = CollectionOutcome::from_data(
        attempt.context(),
        vec![
            NorthwardData::Telemetry(TelemetryData::new(
                10,
                "device",
                vec![sample(7, NGValue::UInt16(3))],
            )),
            NorthwardData::Telemetry(TelemetryData::new(
                10,
                "device",
                vec![sample(8, NGValue::Boolean(true))],
            )),
        ],
    )?;
    assert!(matches!(
        attempt.finish(outcome),
        Err(IngressError::TypeMismatch { point_id: 8 })
    ));
    let snapshot = fixture
        .manager
        .runtime
        .device_snapshots
        .get(&10)
        .ok_or("missing snapshot")?;
    assert_eq!(
        snapshot.telemetry[&7].sample.value,
        Some(NGValue::UInt16(1))
    );
    assert_eq!(
        snapshot.telemetry[&8].sample.value,
        Some(NGValue::UInt16(2))
    );
    assert_eq!(snapshot.telemetry[&7].sample.freshness, Freshness::Stale);
    assert_eq!(snapshot.telemetry[&8].sample.freshness, Freshness::Stale);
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
    assert_eq!(retained.telemetry[&7].sample.value, Some(NGValue::Int32(1)));
    assert_eq!(retained.telemetry[&7].sample.freshness, Freshness::Stale);
    Ok(())
}

#[test]
fn baseline_waiting_for_publication_gate_expires_without_a_partial_commit(
) -> Result<(), Box<dyn Error>> {
    let fixture = Fixture::new(DataType::Int32, Southward::default())?;
    fixture.register_second_device()?;
    let generation = fixture.ingress.generation()?;
    let publication_guard = fixture.ingress.snapshot_group_gate.read();
    let deadline = Instant::now() + Duration::from_millis(500);
    let ingress = Arc::clone(&fixture.ingress);
    let (started_tx, started_rx) = std::sync::mpsc::channel();
    let (result_tx, result_rx) = std::sync::mpsc::channel();
    let writer = std::thread::spawn(move || {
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
        Err(std::sync::mpsc::RecvTimeoutError::Timeout)
    ));
    std::thread::sleep(deadline.saturating_duration_since(Instant::now()));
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
    let first = NorthwardData::Telemetry(TelemetryData::new(
        10,
        "device",
        vec![sample(7, NGValue::Int32(7))],
    ));
    let rejected = NorthwardData::Telemetry(TelemetryData::new(
        11,
        "other",
        vec![sample(9, NGValue::Boolean(true))],
    ));
    assert!(matches!(
        fixture
            .ingress
            .accept(generation, &[first.clone(), rejected]),
        Err(IngressError::TypeMismatch { point_id: 9 })
    ));
    assert!(fixture.manager.get_device_snapshot(10).is_none());
    assert!(fixture.manager.get_device_snapshot(11).is_none());
    let second = NorthwardData::Telemetry(TelemetryData::new(
        11,
        "other",
        vec![sample(9, NGValue::Int32(9))],
    ));
    let receipt = fixture.ingress.accept(generation, &[first, second])?;
    assert_eq!(receipt.accepted_samples, 2);
    assert_eq!(receipt.changed_samples, 2);
    assert_eq!(
        fixture
            .manager
            .get_device_snapshot(10)
            .ok_or("missing first device")?
            .telemetry[&7]
            .sample
            .freshness,
        Freshness::Current
    );
    assert_eq!(
        fixture
            .manager
            .get_device_snapshot(11)
            .ok_or("missing second device")?
            .telemetry[&9]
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
        first_snapshot.telemetry[&7].sample.value,
        Some(NGValue::Int32(7))
    );
    assert_eq!(
        second_snapshot.telemetry[&9].sample.value,
        Some(NGValue::Int32(9))
    );
    assert_eq!(
        first_snapshot.telemetry[&7].sample.freshness,
        Freshness::Stale
    );
    assert_eq!(
        second_snapshot.telemetry[&9].sample.freshness,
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
    let pause = Arc::new(CommitPause {
        entered: std::sync::Barrier::new(2),
        release: std::sync::Barrier::new(2),
    });
    *fixture
        .ingress
        .commit_pause
        .lock()
        .map_err(|_| "commit pause lock poisoned")? = Some(Arc::clone(&pause));
    let ingress = Arc::clone(&fixture.ingress);
    let writer = std::thread::spawn(move || {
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
    let (ready_tx, ready_rx) = std::sync::mpsc::channel();
    let (result_tx, result_rx) = std::sync::mpsc::channel();
    std::thread::scope(|scope| {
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
        let before_release = result_rx.recv_timeout(Duration::from_millis(30));
        pause.release.wait();
        assert!(matches!(
            before_release,
            Err(std::sync::mpsc::RecvTimeoutError::Timeout)
        ));
        let (first, second) = result_rx.recv_timeout(Duration::from_secs(1))?;
        let first = first.ok_or("missing first device snapshot")?;
        let second = second.ok_or("missing second device snapshot")?;
        assert_eq!(first.telemetry[&7].sample.value, Some(NGValue::Int32(7)));
        assert_eq!(second.telemetry[&9].sample.value, Some(NGValue::Int32(9)));
        Ok::<(), Box<dyn Error>>(())
    })?;
    assert_eq!(
        writer
            .join()
            .map_err(|_| "batch writer panicked")??
            .accepted_samples,
        2
    );
    Ok(())
}

#[test]
fn baseline_receipt_records_admission_before_a_slow_publication_returns(
) -> Result<(), Box<dyn Error>> {
    let fixture = Fixture::new(DataType::Int32, Southward::default())?;
    fixture.register_second_device()?;
    let generation = fixture.ingress.generation()?;
    let pause = Arc::new(CommitPause {
        entered: std::sync::Barrier::new(2),
        release: std::sync::Barrier::new(2),
    });
    *fixture
        .ingress
        .commit_pause
        .lock()
        .map_err(|_| "commit pause lock poisoned")? = Some(Arc::clone(&pause));
    let deadline = Instant::now() + Duration::from_secs(1);
    let ingress = Arc::clone(&fixture.ingress);
    let writer = std::thread::spawn(move || {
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
    std::thread::sleep(deadline.saturating_duration_since(Instant::now()));
    pause.release.wait();
    let accepted = writer.join().map_err(|_| "baseline writer panicked")??;
    assert!(accepted.admitted_at < deadline);
    assert_eq!(accepted.receipt.accepted_samples, 2);
    assert_eq!(
        fixture
            .manager
            .get_device_snapshot(10)
            .ok_or("missing first device")?
            .telemetry[&7]
            .sample
            .freshness,
        Freshness::Current
    );
    assert_eq!(
        fixture
            .manager
            .get_device_snapshot(11)
            .ok_or("missing second device")?
            .telemetry[&9]
            .sample
            .freshness,
        Freshness::Current
    );
    Ok(())
}
fn limits(sample: usize, channel: usize, gateway: usize) -> Result<Southward, serde_json::Error> {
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
    assert_eq!(snapshot.device_name.as_ref(), "device");
    assert_eq!(
        snapshot.telemetry[&7].sample.value,
        Some(NGValue::Int32(99))
    );
    assert_eq!(snapshot.telemetry[&7].revision, 100);
    tokio::time::timeout(Duration::from_millis(100), fixture.bus.notified()).await?;
    assert!(
        tokio::time::timeout(Duration::from_millis(2), fixture.bus.notified())
            .await
            .is_err()
    );
    let dispatch = fixture.manager.take_pending_snapshot_dispatches();
    assert_eq!(dispatch.len(), 1);
    assert_eq!(dispatch[0].revisions[0].revision, 100);
    assert!(fixture
        .manager
        .take_pending_snapshot_dispatches()
        .is_empty());
    fixture.manager.retry_snapshot_dispatch(10);
    assert_eq!(fixture.manager.take_pending_snapshot_dispatches().len(), 1);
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
    assert_eq!(snapshot.telemetry[&7].sample.freshness, Freshness::Stale);
    assert_eq!(
        snapshot.telemetry[&7].sample.source_time,
        observed.source_time
    );
    assert_eq!(
        snapshot.telemetry[&7].sample.source_quality,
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
    assert_eq!(snapshot.telemetry.len(), 1);
    assert_eq!(snapshot.telemetry[&7].sample.value, Some(NGValue::Int32(1)));
    Ok(())
}

#[test]
fn byte_reservations_use_replacement_deltas_and_release_on_store_removal(
) -> Result<(), Box<dyn Error>> {
    let original = sample(7, NGValue::Binary(Bytes::from(vec![1; 128])));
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
    fixture.accept(vec![sample(7, NGValue::Binary(Bytes::from(vec![2; 128])))])?;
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
        fixture.accept(vec![sample(8, NGValue::Binary(Bytes::from(vec![3; 128])))]),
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
            .telemetry
            .len(),
        1
    );
    fixture.manager.runtime.device_snapshots.remove(&10);
    assert_eq!(
        fixture
            .manager
            .runtime
            .ingress_bytes
            .load(Ordering::Acquire),
        0
    );
    assert_eq!(fixture.ingress.retained_bytes.load(Ordering::Acquire), 0);
    assert_eq!(
        before.telemetry.len(),
        1,
        "detached snapshots do not own state accounting"
    );
    Ok(())
}

#[test]
fn channel_budget_failure_rolls_back_the_global_reservation() -> Result<(), Box<dyn Error>> {
    let observed = sample(7, NGValue::Binary(Bytes::from(vec![1; 128])));
    let charge = sample_bytes(&observed);
    let fixture = Fixture::new(DataType::Binary, limits(charge, charge, charge * 3)?)?;
    fixture.accept(vec![observed])?;
    assert!(matches!(
        fixture.accept(vec![sample(8, NGValue::Binary(Bytes::from(vec![2; 128])))]),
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
        fixture.ingress.retained_bytes.load(Ordering::Acquire),
        charge
    );
    Ok(())
}

#[test]
fn stored_binary_does_not_retain_a_large_backing_frame() -> Result<(), Box<dyn Error>> {
    let fixture = Fixture::new(DataType::Binary, Southward::default())?;
    let frame = Bytes::from(vec![9; 1024 * 1024]);
    let slice = frame.slice(400..401);
    fixture.accept(vec![sample(7, NGValue::Binary(slice.clone()))])?;
    let snapshot = fixture
        .manager
        .get_device_snapshot(10)
        .ok_or("missing state")?;
    let Some(NGValue::Binary(value)) = &snapshot.telemetry[&7].sample.value else {
        return Err("wrong stored type".into());
    };
    assert_eq!(value.as_ref(), &[9]);
    assert_ne!(value.as_ptr(), slice.as_ptr());
    Ok(())
}

#[test]
fn freshness_cannot_undercharge_the_value_retained_in_the_store() -> Result<(), Box<dyn Error>> {
    let fixture = Fixture::new(DataType::Binary, Southward::default())?;
    fixture.accept(vec![sample(7, NGValue::Binary(Bytes::from(vec![1; 128])))])?;
    let snapshot = fixture
        .manager
        .get_device_snapshot(10)
        .ok_or("missing state")?;
    let charged = fixture
        .manager
        .runtime
        .ingress_bytes
        .load(Ordering::Acquire);
    let mut stale = snapshot.telemetry[&7]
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
        .telemetry[&7]
        .sample
        .value
        .is_some());
    Ok(())
}

#[test]
fn configuration_replacement_reuses_retained_channel_budget_and_revokes_old_binding(
) -> Result<(), Box<dyn Error>> {
    let observed = sample(7, NGValue::Binary(Bytes::from(vec![1; 128])));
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
        &replacement.retained_bytes,
        &fixture.ingress.retained_bytes
    ));
    fixture
        .manager
        .runtime
        .index
        .channels
        .get_mut(&1)
        .ok_or("missing channel")?
        .ingress = Arc::clone(&replacement);
    replacement.on_state(&ConnectionState::arc_now(Phase::Connecting, 0))?;
    assert!(matches!(
        fixture.ingress.accept(
            old,
            &payload(vec![sample(7, NGValue::Binary(Bytes::from(vec![2; 128])))])
        ),
        Err(IngressError::ObsoleteGeneration)
    ));
    replacement.accept(
        replacement.generation()?,
        &payload(vec![sample(7, NGValue::Binary(Bytes::from(vec![2; 128])))]),
    )?;
    assert_eq!(replacement.retained_bytes.load(Ordering::Acquire), charge);
    assert_eq!(
        fixture
            .manager
            .runtime
            .ingress_bytes
            .load(Ordering::Acquire),
        charge
    );
    fixture.manager.runtime.device_snapshots.remove(&10);
    assert_eq!(replacement.retained_bytes.load(Ordering::Acquire), 0);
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

fn desired_topology(address: u16, status: Status) -> (channel::Model, Vec<DeviceInitTriple>) {
    let channel = channel::Model {
        id: 1,
        driver_id: 1,
        name: "channel".into(),
        collection_type: ng_gateway_models::enums::common::CollectionType::Report,
        period: None,
        report_type: ng_gateway_models::enums::common::ReportType::Change,
        status: status.into(),
        connection_policy: ConnectionPolicy::default(),
        driver_config: serde_json::json!({}),
    };
    let device = device::Model {
        id: 10,
        channel_id: 1,
        device_name: "device".into(),
        device_type: "test".into(),
        status: ng_gateway_models::enums::common::Status::Enabled,
        driver_config: None,
    };
    let point = point::Model {
        id: 7,
        device_id: 10,
        name: "point-7".into(),
        key: "point-7".into(),
        r#type: ng_gateway_models::enums::common::DataPointType::Telemetry,
        data_type: ng_gateway_models::enums::common::DataType::Int32,
        access_mode: ng_gateway_models::enums::common::AccessMode::Read,
        unit: None,
        min_value: None,
        max_value: None,
        transform_data_type: None,
        transform_scale: None,
        transform_offset: None,
        transform_negate: false,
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
    topology[0].2.push(action::Model {
        id: 4,
        device_id: 10,
        name: "invalid-action".into(),
        command: "invalid".into(),
        inputs: action::Parameters(Vec::new()),
    });
    assert!(matches!(
        fixture
            .manager
            .validate_channel_configuration(&channel, &topology),
        Err(NGError::DriverError(_))
    ));
    assert_eq!(fixture.factory_calls.load(Ordering::Acquire), 0);
    assert_eq!(fixture.ingress.generation()?, original_generation);
    assert_eq!(
        fixture
            .manager
            .get_device_snapshot(10)
            .ok_or("missing original state")?
            .telemetry[&7]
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
        .validate_channel_configuration(&channel, &topology)?;
    assert_eq!(fixture.factory_calls.load(Ordering::Acquire), 0);
    fixture.manager.revoke_channel_ingress(1)?;
    assert!(matches!(
        fixture
            .ingress
            .on_state(&ConnectionState::arc_now(Phase::Connecting, 99)),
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
        fixture.manager.install_channel_activations(
            fixture
                .manager
                .validate_install_batch(vec![prepared])
                .map_err(|rejected| rejected.error)?
        ),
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
        .validate_channel_configuration(&channel, &topology)?;
    fixture.manager.revoke_channel_ingress(1)?;
    fixture.manager.stop_revoked_channel(1).await?;
    let prepared = fixture
        .manager
        .prepare_channel_activation(validated, 2, &fixture.bus)
        .await?;
    fixture.manager.install_channel_activations(
        fixture
            .manager
            .validate_install_batch(vec![prepared])
            .map_err(|rejected| rejected.error)?,
    );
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
        ingress.on_state(&ConnectionState::arc_now(Phase::Connected, 1)),
        Err(IngressError::ObsoleteGeneration)
    ));
    assert!(fixture
        .manager
        .get_channel(1)
        .ok_or("missing failed channel")?
        .state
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
        .validate_channel_configuration(&channel, &topology)?;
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
        .validate_channel_configuration(&channel, &topology)?;
    let prepared = fixture
        .manager
        .prepare_channel_activation(validated, 2, &fixture.bus)
        .await?;
    let validated = fixture
        .manager
        .validate_channel_configuration(&channel, &topology)?;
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
        .validate_channel_configuration(&channel, &topology)?;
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
    fixture.manager.shutdown().await?;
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
        .validate_channel_configuration(&channel, &topology)?;
    let prepared = fixture
        .manager
        .prepare_channel_activation(validated, 2, &fixture.bus)
        .await?;
    fixture.factory_stop_delay_ms.store(1000, Ordering::Release);
    assert!(tokio::time::timeout(
        Duration::from_millis(1),
        fixture
            .manager
            .discard_prepared_channel_activations(vec![prepared])
    )
    .await
    .is_err());
    assert_eq!(fixture.manager.runtime.candidates.len(), 1);
    fixture.factory_stop_delay_ms.store(0, Ordering::Release);
    fixture.manager.shutdown().await?;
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
        .validate_channel_configuration(&channel, &topology)?;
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
    fixture.manager.stop_quarantined_candidates().await?;
    assert_eq!(fixture.factory_stops.load(Ordering::Acquire), 1);
    let validated = fixture
        .manager
        .validate_channel_configuration(&channel, &topology)?;
    let prepared = fixture
        .manager
        .prepare_channel_activation(validated, 3, &fixture.bus)
        .await?;
    fixture.manager.install_channel_activations(
        fixture
            .manager
            .validate_install_batch(vec![prepared])
            .map_err(|rejected| rejected.error)?,
    );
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
        fixture.manager.shutdown().await,
        Err(NGError::ShutdownError(_))
    ));
    assert!(fixture
        .manager
        .get_channel(1)
        .is_some_and(|current| Arc::ptr_eq(&current.driver, &old.driver)));
    assert!(fixture.manager.get_runtime_point(7).is_some());
    fixture.manager.shutdown().await?;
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
            ng_gateway_sdk::southward::RuntimeDelta::PointsChanged { removed, .. } => {
                removed_point |= removed.iter().any(|point| point.id() == 7)
            }
            ng_gateway_sdk::southward::RuntimeDelta::DevicesChanged { removed, .. } => {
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
    fixture.manager.take_pending_snapshot_dispatches();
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
    let stored = &snapshot.telemetry[&7];
    assert_eq!(stored.sample.freshness, Freshness::Stale);
    assert_eq!(stored.sample.value, first.value);
    assert_eq!(stored.sample.source_quality, first.source_quality);
    assert_eq!(stored.sample.source_time, first.source_time);
    assert_eq!(stored.sample.received_time, first.received_time);
    assert_eq!(
        stored.last_observed_ms,
        before.telemetry[&7].last_observed_ms
    );
    assert_eq!(stored.observation_revision, 1);
    assert_eq!(snapshot.telemetry[&8].sample.freshness, Freshness::Current);
    assert_eq!(
        fixture
            .manager
            .runtime
            .ingress_bytes
            .load(Ordering::Acquire),
        charged
    );
    assert!(!fixture
        .manager
        .take_pending_snapshot_dispatches()
        .is_empty());
    first.value = Some(NGValue::Int32(3));
    fixture.accept(vec![first])?;
    assert_eq!(
        fixture
            .manager
            .get_device_snapshot(10)
            .ok_or("missing recovery")?
            .telemetry[&7]
            .sample
            .freshness,
        Freshness::Current
    );
    Ok(())
}

#[test]
fn budget_rejection_marks_stale_even_when_no_state_bytes_remain() -> Result<(), Box<dyn Error>> {
    let first = sample(7, NGValue::Binary(Bytes::from(vec![1; 128])));
    let charged = sample_bytes(&first);
    let fixture = Fixture::new(DataType::Binary, limits(charged, charged, charged)?)?;
    fixture.accept(vec![first.clone()])?;
    assert!(matches!(
        fixture.accept(vec![sample(7, NGValue::Binary(Bytes::from(vec![2; 129])))]),
        Err(IngressError::BudgetExceeded {
            scope: "sample",
            ..
        })
    ));
    let snapshot = fixture
        .manager
        .get_device_snapshot(10)
        .ok_or("missing state")?;
    assert_eq!(snapshot.telemetry[&7].sample.value, first.value);
    assert_eq!(snapshot.telemetry[&7].sample.freshness, Freshness::Stale);
    assert_eq!(
        fixture
            .manager
            .runtime
            .ingress_bytes
            .load(Ordering::Acquire),
        charged
    );
    assert_eq!(
        fixture.ingress.retained_bytes.load(Ordering::Acquire),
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
    assert_eq!(snapshot.telemetry[&7].sample.freshness, Freshness::Current);
    assert_eq!(snapshot.telemetry[&7].sample.value, current.value);
    assert_eq!(snapshot.telemetry[&7].revision, 1);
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
    assert_eq!(snapshot.telemetry[&7].sample.value, Some(NGValue::Int32(1)));
    assert_eq!(snapshot.telemetry[&8].sample.value, Some(NGValue::Int32(2)));
    assert_eq!(snapshot.telemetry[&7].sample.freshness, Freshness::Stale);
    assert_eq!(snapshot.telemetry[&8].sample.freshness, Freshness::Stale);
    Ok(())
}

#[test]
fn wide_point_definitions_are_rejected_before_factory_creation_or_ingress_revocation(
) -> Result<(), Box<dyn Error>> {
    let fixture = Fixture::new(DataType::Int32, Southward::default())?;
    let generation = fixture.ingress.generation()?;
    for kind in [
        ng_gateway_models::enums::common::DataType::Int64,
        ng_gateway_models::enums::common::DataType::UInt64,
        ng_gateway_models::enums::common::DataType::Int128,
    ] {
        for transformed in [false, true] {
            for minimum in [false, true] {
                let (channel, mut topology) = desired_topology(9, Status::Enabled);
                let point = &mut topology[0].1[0];
                if transformed {
                    point.transform_data_type = Some(kind);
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
                        .validate_channel_configuration(&channel, &topology),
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
    for kind in [
        ng_gateway_models::enums::common::DataType::Int64,
        ng_gateway_models::enums::common::DataType::UInt64,
        ng_gateway_models::enums::common::DataType::Int128,
    ] {
        for transformed in [false, true] {
            let (channel, mut topology) = desired_topology(9, Status::Enabled);
            let parameter = action::Parameter {
                name: "setpoint".into(),
                key: "setpoint".into(),
                required: true,
                default_value: None,
                data_type: if transformed {
                    ng_gateway_models::enums::common::DataType::Int32
                } else {
                    kind
                },
                transform_data_type: transformed.then_some(kind),
                min_value: None,
                max_value: Some(100.0),
                transform_scale: None,
                transform_offset: None,
                transform_negate: false,
                driver_config: serde_json::json!({}),
            };
            topology[0].2.push(action::Model {
                id: 4,
                device_id: 10,
                name: "bounded action".into(),
                command: "bounds-fixture".into(),
                inputs: action::Parameters(vec![parameter]),
            });
            assert!(matches!(
                fixture
                    .manager
                    .validate_channel_configuration(&channel, &topology),
                Err(NGError::ConfigurationError(_))
            ));
            assert_eq!(fixture.factory_calls.load(Ordering::Acquire), 0);
            assert_eq!(fixture.ingress.generation()?, generation);
            // The same wide definition without lossy bounds remains a valid configuration.
            topology[0].2[0].inputs.0[0].max_value = None;
            fixture
                .manager
                .validate_channel_configuration(&channel, &topology)?;
        }
    }
    Ok(())
}

#[test]
fn wide_action_defaults_are_validated_before_any_driver_owner_is_created(
) -> Result<(), Box<dyn Error>> {
    let fixture = Fixture::new(DataType::Int32, Southward::default())?;
    for kind in [
        ng_gateway_models::enums::common::DataType::Int64,
        ng_gateway_models::enums::common::DataType::UInt64,
        ng_gateway_models::enums::common::DataType::Int128,
    ] {
        let (channel, mut topology) = desired_topology(9, Status::Enabled);
        topology[0].2.push(action::Model {
            id: 4,
            device_id: 10,
            name: "wide default".into(),
            command: "bounds-fixture".into(),
            inputs: action::Parameters(vec![action::Parameter {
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
            }]),
        });
        assert!(matches!(
            fixture
                .manager
                .validate_channel_configuration(&channel, &topology),
            Err(NGError::ConfigurationError(_))
        ));
        assert_eq!(fixture.factory_calls.load(Ordering::Acquire), 0);
        topology[0].2[0].inputs.0[0].default_value = Some(serde_json::json!("9007199254740993"));
        fixture
            .manager
            .validate_channel_configuration(&channel, &topology)?;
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
        .telemetry[&7]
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
        .telemetry[&7]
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
            .telemetry[&7]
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
    assert_eq!(state.telemetry[&7].sample.value, Some(NGValue::Int32(9)));
    assert_eq!(state.telemetry[&7].sample.freshness, Freshness::Recovering);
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
    let attempt =
        fixture
            .ingress
            .begin_collection(coverage(), Instant::now(), CancellationToken::new())?;
    assert!(attempt.context().remaining().is_err());
    drop(attempt);
    let snapshot = fixture
        .manager
        .runtime
        .device_snapshots
        .get(&10)
        .ok_or("missing snapshot")?;
    assert_eq!(
        snapshot.telemetry[&7].sample.value,
        Some(NGValue::UInt16(1))
    );
    assert_eq!(snapshot.telemetry[&7].sample.freshness, Freshness::Stale);
    assert_eq!(snapshot.telemetry[&8].sample.freshness, Freshness::Stale);
    Ok(())
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[path = "ingress/iec61850_native_tests.rs"]
mod iec61850_native_tests;

/// Repeated successful reads update reception and exported data time without inventing state changes.
#[test]
fn repeated_collection_retains_state_clock_and_refreshes_observation_clock(
) -> Result<(), Box<dyn Error>> {
    let fixture = Fixture::new(DataType::Int32, Southward::default())?;
    let first = sample(7, NGValue::Int32(51));
    fixture.accept(vec![first.clone()])?;
    let before = fixture
        .manager
        .get_device_snapshot(10)
        .ok_or("missing first observation")?;
    let mut next = first.clone();
    let received = first.received_time.ok_or("missing receipt")? + chrono::Duration::seconds(10);
    next.received_time = Some(received);
    next.state_changed_at = received;
    fixture.accept(vec![next])?;
    let after = fixture
        .manager
        .get_device_snapshot(10)
        .ok_or("missing repeated observation")?;
    let old = &before.telemetry[&7];
    let new = &after.telemetry[&7];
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

/// Partial reports can explicitly clear old source time, and malformed replacements never publish.
#[test]
fn partial_source_time_unavailability_is_explicit_and_invalid_evidence_is_rejected(
) -> Result<(), Box<dyn Error>> {
    let fixture = Fixture::new(DataType::Int32, Southward::default())?;
    let generation = fixture.ingress.generation()?;
    let mut first = sample(7, NGValue::Int32(51))
        .with_source_time(Some(Utc::now() - chrono::Duration::seconds(10)));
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
    assert_eq!(before.telemetry[&7].sample.source_time, None);
    assert_eq!(
        before.telemetry[&7].sample.source_time_status,
        SourceTimeStatus::Uninterpreted
    );
    assert_eq!(before.telemetry[&7].sample.value, first.value);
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
        after.telemetry[&7].sample.received_time,
        before.telemetry[&7].sample.received_time
    );
    assert_eq!(
        after.telemetry[&7].sample.source_time_status,
        before.telemetry[&7].sample.source_time_status
    );
    Ok(())
}

/// A producer cannot replace the host publication clock with an arbitrary processing timestamp.
#[test]
fn host_publication_owns_state_change_time_without_replacing_reception(
) -> Result<(), Box<dyn Error>> {
    let fixture = Fixture::new(DataType::Int32, Southward::default())?;
    let received = chrono::DateTime::UNIX_EPOCH + chrono::Duration::days(20_000);
    let forged = received + chrono::Duration::days(100_000);
    let mut observation =
        PointSample::observed(7, Arc::from("point-7"), NGValue::Int32(51), received);
    observation.state_changed_at = forged;
    let before = Utc::now() - chrono::Duration::seconds(1);
    fixture.accept(vec![observation])?;
    let after = Utc::now() + chrono::Duration::seconds(1);
    let snapshot = fixture
        .manager
        .get_device_snapshot(10)
        .ok_or("missing publication")?;
    let sample = &snapshot.telemetry[&7].sample;
    assert_eq!(sample.received_time, Some(received));
    assert!(sample.state_changed_at >= before && sample.state_changed_at <= after);
    assert_ne!(sample.state_changed_at, forged);
    assert_ne!(sample.state_changed_at, received);
    Ok(())
}
