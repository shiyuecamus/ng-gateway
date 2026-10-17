use super::*;
use async_trait::async_trait;
use ng_gateway_common::metrics::NGMetricsHub;
use ng_gateway_models::{
    domain::{
        configuration::ConfigurationState,
        control::{
            ControlRegistration, ControlRouteProposal, ControlTransition, ControlVerification,
            ControlVerificationState,
        },
        prelude::{NewDevice, UpdateChannel, UpdateDevice},
    },
    entities::{channel, device},
    enums::common::{CollectionType as StoredCollectionType, ReportType as StoredReportType},
    settings::{Collector, ControlSettings},
};
use ng_gateway_repository::{
    channel_configuration::ChannelConfigurationRepository,
    control_operation::ControlOperationRepository, ChannelRepository,
};
use ng_gateway_sdk::{
    control::{ControlBindingRequest, ControlContext, ControlOutcome, ControlSendPhase},
    control_binding::{ControlBinding, ControlFootprint, PhysicalAuthorityId},
    control_operation::ControlOperationState,
    error::{DriverError, DriverResult},
    ingress::SampleIngress,
    southward::{
        model::{
            ActionModel, ChannelModel, ConnectionPolicy, DeviceModel, PointModel,
            SouthwardInitContext,
        },
        types::{CollectionType, ReportType},
        CollectItem, Driver, DriverConfig, DriverFactory, RuntimeAction, RuntimeChannel,
        RuntimeDevice, RuntimeParameter, RuntimePoint,
    },
    supervision::{
        observer::{Observer, SouthwardObserverLabels},
        state::{ConnectionState, Phase},
    },
    value::NGValue,
};
use sea_orm::{
    ActiveModelTrait, ConnectOptions, ConnectionTrait, Database, DatabaseBackend, EntityTrait,
    IntoActiveModel, Set, Statement,
};
use std::{sync::atomic::AtomicUsize, time::Instant};
use tokio::{
    runtime::Builder,
    sync::{watch, Notify},
};
use uuid::Uuid;

#[derive(Debug)]
struct TestChannel {
    model: ChannelModel,
}
impl DriverConfig for TestChannel {}
impl RuntimeChannel for TestChannel {
    fn id(&self) -> i32 {
        self.model.id
    }
    fn name(&self) -> &str {
        &self.model.name
    }
    fn driver_id(&self) -> i32 {
        self.model.driver_id
    }
    fn collection_type(&self) -> CollectionType {
        self.model.collection_type
    }
    fn report_type(&self) -> ReportType {
        self.model.report_type
    }
    fn period(&self) -> Option<u32> {
        self.model.period
    }
    fn status(&self) -> ng_gateway_sdk::southward::types::Status {
        self.model.status
    }
    fn connection_policy(&self) -> &ConnectionPolicy {
        &self.model.connection_policy
    }
    fn config(&self) -> &dyn DriverConfig {
        self
    }
}

#[derive(Debug)]
struct TestDevice {
    model: DeviceModel,
}
impl RuntimeDevice for TestDevice {
    fn id(&self) -> i32 {
        self.model.id
    }
    fn channel_id(&self) -> i32 {
        self.model.channel_id
    }
    fn device_name(&self) -> &str {
        &self.model.device_name
    }
    fn device_type(&self) -> &str {
        &self.model.device_type
    }
    fn status(&self) -> ng_gateway_sdk::southward::types::Status {
        self.model.status
    }
}

/// Exact nested immutable source, retained weakly by the fault-injection factory.
#[derive(Clone)]
struct MaterialOriginal {
    owner: std::sync::Weak<dyn ng_gateway_sdk::engineering::Originals>,
    digest: ng_gateway_sdk::engineering::AssetDigest,
}

#[derive(Default)]
struct Controls {
    created: AtomicUsize,
    stopped: AtomicUsize,
    entering_factory: Notify,
    release_factory: Notify,
    unavailable: AtomicBool,
    engineering: AtomicBool,
    invalid_point: AtomicBool,
    fail_stop: AtomicBool,
    pause_factory: AtomicBool,
    capability_calls: AtomicUsize,
    capability_pause: AtomicBool,
    capability_entered: Notify,
    capability_release: Notify,
    material_required: AtomicBool,
    material_invalid: AtomicBool,
    material_calls: AtomicUsize,
    material_pause: AtomicBool,
    material_entered: Notify,
    material_release: Notify,
    /// A real original read can exercise nested host admission without retaining a service cycle.
    material_original: std::sync::Mutex<Option<MaterialOriginal>>,
}

struct TestMaterials {
    controls: Arc<Controls>,
    policy: serde_json::Value,
}
#[async_trait]
impl ng_gateway_sdk::southward::preparation::Resources for TestMaterials {
    fn retained_bytes(&self) -> usize {
        256
    }
    fn accepts(&self, channel: &dyn RuntimeChannel) -> bool {
        channel
            .downcast_ref::<TestChannel>()
            .is_some_and(|channel| channel.model.driver_config == self.policy)
    }
    async fn verify(
        &self,
        context: ng_gateway_sdk::southward::preparation::Context,
    ) -> DriverResult<()> {
        context.check()?;
        if !self.accepts(context.channel.as_ref())
            || self.controls.material_invalid.load(Ordering::Acquire)
        {
            return Err(DriverError::ConfigurationError(
                "fixture material rejected at writer verification".into(),
            ));
        }
        Ok(())
    }
}

struct TestFactory {
    controls: Arc<Controls>,
}
#[async_trait]
impl DriverFactory for TestFactory {
    fn preparation_bytes(&self, channel: &dyn RuntimeChannel) -> DriverResult<usize> {
        let channel = channel
            .downcast_ref::<TestChannel>()
            .ok_or_else(|| DriverError::ConfigurationError("fixture channel".into()))?;
        Ok(
            if channel.model.driver_config["material"] == true
                || self.controls.material_required.load(Ordering::Acquire)
            {
                if channel.model.driver_config["staging"] == true {
                    512
                } else {
                    256
                }
            } else {
                0
            },
        )
    }
    async fn prepare_configuration(
        &self,
        context: ng_gateway_sdk::southward::preparation::Context,
    ) -> DriverResult<Option<Arc<dyn ng_gateway_sdk::southward::preparation::Resources>>> {
        context.check()?;
        self.controls.material_calls.fetch_add(1, Ordering::AcqRel);
        self.controls.material_entered.notify_one();
        if self.controls.material_pause.load(Ordering::Acquire) {
            self.controls.material_release.notified().await;
        }
        context.check()?;
        let channel = context
            .channel
            .downcast_ref::<TestChannel>()
            .ok_or_else(|| DriverError::ConfigurationError("fixture channel".into()))?;
        let read = self
            .controls
            .material_original
            .lock()
            .map_err(|_| DriverError::ServiceUnavailable)?
            .clone();
        if let Some(read) = read {
            let originals = read
                .owner
                .upgrade()
                .ok_or(DriverError::ServiceUnavailable)?;
            let source = originals
                .model(
                    read.digest,
                    ng_gateway_sdk::engineering::ReadContext {
                        deadline: context.deadline,
                        cancel: context.cancel.clone(),
                        max_bytes: 16 * 1024 * 1024,
                        max_model_bytes: 64 * 1024 * 1024,
                    },
                )
                .await?;
            if source.digest != read.digest {
                return Err(DriverError::ConfigurationError(
                    "nested original identity differs".into(),
                ));
            }
        }
        if channel.model.driver_config["materialInvalid"] == true
            || self.controls.material_invalid.load(Ordering::Acquire)
        {
            return Err(DriverError::ConfigurationError(
                "fixture material rejected".into(),
            ));
        }
        Ok(Some(Arc::new(TestMaterials {
            controls: Arc::clone(&self.controls),
            policy: channel.model.driver_config.clone(),
        })))
    }

    fn capabilities(&self) -> &'static [ng_gateway_sdk::southward::capability::Definition] {
        capability_tests::DEFINITIONS
    }
    async fn create_driver(&self, ctx: SouthwardInitContext) -> DriverResult<Box<dyn Driver>> {
        self.controls.created.fetch_add(1, Ordering::AcqRel);
        let channel = ctx
            .runtime_channel
            .config()
            .downcast_ref::<TestChannel>()
            .ok_or_else(|| DriverError::ConfigurationError("unexpected fixture channel".into()))?;
        if channel.model.driver_config["material"] == true
            && !ctx
                .prepared
                .as_ref()
                .is_some_and(|prepared| prepared.resources().accepts(ctx.runtime_channel.as_ref()))
        {
            return Err(DriverError::ConfigurationError(
                "fixture material was not compiled before activation".into(),
            ));
        }
        if channel.model.driver_config["factoryFail"] == true {
            return Err(DriverError::InitializationError(
                "fixture factory failure".into(),
            ));
        }
        if channel.model.driver_config["pauseFactory"] == true
            || self.controls.pause_factory.load(Ordering::Acquire)
        {
            self.controls.entering_factory.notify_one();
            self.controls.release_factory.notified().await;
        }
        let observer = ctx
            .observer_factory
            .create_southward(SouthwardObserverLabels {
                channel_id: ctx.channel_id,
                driver_kind: Arc::from("fixture"),
            });
        let (state, _) = watch::channel(ConnectionState::arc_now(Phase::Disconnected, 0));
        let prepared = ctx.prepared.clone();
        Ok(Box::new(TestDriver {
            _prepared: prepared,
            controls: Arc::clone(&self.controls),
            observer,
            state,
            fail_start: channel.model.driver_config["startFail"] == true,
        }))
    }
    fn convert_runtime_channel(
        &self,
        model: ChannelModel,
    ) -> DriverResult<Arc<dyn RuntimeChannel>> {
        if model.driver_config["invalid"] == true {
            return Err(DriverError::ConfigurationError(
                "invalid fixture configuration".into(),
            ));
        }
        Ok(Arc::new(TestChannel { model }))
    }
    fn convert_runtime_device(&self, model: DeviceModel) -> DriverResult<Arc<dyn RuntimeDevice>> {
        Ok(Arc::new(TestDevice { model }))
    }
    fn convert_runtime_point(&self, model: PointModel) -> DriverResult<Arc<dyn RuntimePoint>> {
        if self.controls.engineering.load(Ordering::Acquire) {
            if self.controls.invalid_point.load(Ordering::Acquire) && model.key == "array-1" {
                return Err(DriverError::ConfigurationError(
                    "rejected final engineering point".into(),
                ));
            }
            return Ok(Arc::new(TestPoint { model }));
        }
        Err(DriverError::ConfigurationError(
            "fixture does not define points".into(),
        ))
    }
    fn convert_runtime_action(&self, _: ActionModel) -> DriverResult<Arc<dyn RuntimeAction>> {
        Err(DriverError::ConfigurationError(
            "fixture does not define actions".into(),
        ))
    }
}

struct TestDriver {
    _prepared: Option<ng_gateway_sdk::southward::preparation::Prepared>,
    controls: Arc<Controls>,
    observer: Arc<dyn Observer>,
    state: watch::Sender<Arc<ConnectionState>>,
    fail_start: bool,
}

impl TestDriver {
    fn set_state(&self, phase: Phase) {
        let state = ConnectionState::arc_now(phase, 1);
        self.observer.on_state(&state);
        self.state.send_replace(state);
    }
}

#[async_trait]
impl Driver for TestDriver {
    async fn invoke_capability(
        &self,
        id: &str,
        request: bytes::Bytes,
        context: ng_gateway_sdk::southward::capability::Context,
    ) -> DriverResult<ng_gateway_sdk::southward::capability::Reply> {
        if id != capability_tests::ID || serde_json::from_slice::<()>(&request).is_err() {
            return Err(DriverError::ConfigurationError(
                "invalid fixture observation".into(),
            ));
        }
        self.controls
            .capability_calls
            .fetch_add(1, Ordering::AcqRel);
        self.controls.capability_entered.notify_one();
        if self.controls.capability_pause.load(Ordering::Acquire) {
            context
                .observe(async {
                    self.controls.capability_release.notified().await;
                    Ok(())
                })
                .await?;
        }
        context.respond(&serde_json::json!({"observed":true}))
    }
    fn resolve_control_binding(
        &self,
        _: PhysicalAuthorityId,
        _: ControlBindingRequest<'_>,
    ) -> DriverResult<ControlBinding> {
        Err(DriverError::ExecutionError(
            "fixture does not control".into(),
        ))
    }
    async fn start(&self) -> DriverResult<()> {
        self.set_state(Phase::Connecting);
        if self.fail_start || self.controls.unavailable.load(Ordering::Acquire) {
            return Err(DriverError::SessionError("fixture IED unavailable".into()));
        }
        self.set_state(Phase::Initializing);
        self.set_state(Phase::Connected);
        Ok(())
    }
    async fn stop(&self) -> DriverResult<()> {
        self.controls.stopped.fetch_add(1, Ordering::AcqRel);
        if self.controls.fail_stop.load(Ordering::Acquire) {
            return Err(DriverError::ShutdownIncomplete {
                reason: "fixture stop remains unconfirmed".into(),
            });
        }
        self.set_state(Phase::Disconnected);
        Ok(())
    }
    fn subscribe_connection_state(&self) -> watch::Receiver<Arc<ConnectionState>> {
        self.state.subscribe()
    }
    async fn collect_data(
        &self,
        _: &[CollectItem],
        context: ng_gateway_sdk::collection::CollectionContext,
    ) -> DriverResult<ng_gateway_sdk::collection::CollectionOutcome> {
        let data = context.run(async { Ok(Vec::new()) }).await?;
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
}

#[derive(Debug)]
struct TestPoint {
    model: PointModel,
}
impl RuntimePoint for TestPoint {
    fn id(&self) -> i32 {
        self.model.id
    }
    fn device_id(&self) -> i32 {
        self.model.device_id
    }
    fn name(&self) -> &str {
        &self.model.name
    }
    fn key(&self) -> &str {
        &self.model.key
    }
    fn r#type(&self) -> ng_gateway_sdk::southward::types::DataPointType {
        self.model.r#type
    }
    fn data_type(&self) -> ng_gateway_sdk::southward::types::DataType {
        self.model.data_type
    }
    fn access_mode(&self) -> ng_gateway_sdk::southward::types::AccessMode {
        self.model.access_mode
    }
    fn unit(&self) -> Option<&str> {
        self.model.unit.as_deref()
    }
    fn min_value(&self) -> Option<f64> {
        self.model.min_value
    }
    fn max_value(&self) -> Option<f64> {
        self.model.max_value
    }
    fn transform(&self) -> &ng_gateway_sdk::transform::Transform {
        &self.model.transform
    }
}

struct Fixture {
    coordinator: Arc<ConfigurationCoordinator>,
    controls: Arc<Controls>,
}

impl Fixture {
    async fn new(settings: Southward) -> Result<Self, Box<dyn std::error::Error>> {
        let mut options = ConnectOptions::new("sqlite::memory:");
        options.max_connections(1);
        let db = Database::connect(options).await?;
        ng_gateway_storage::boot::initialize(&db).await?;
        Self::with_database(settings, db).await
    }

    /// Reuse the real authority database when testing authenticated engineering publication.
    async fn with_database(
        settings: Southward,
        db: sea_orm::DatabaseConnection,
    ) -> Result<Self, Box<dyn std::error::Error>> {
        db.execute(Statement::from_string(
            DatabaseBackend::Sqlite,
            "PRAGMA foreign_keys=ON",
        ))
        .await?;
        ng_gateway_storage::boot::initialize(&db).await?;
        db.execute(Statement::from_sql_and_values(DatabaseBackend::Sqlite,
            "INSERT INTO driver(id,name,driver_type,source,version,boot_contract,sdk_version,os_type,os_arch,size,path,checksum,metadata) VALUES(1,'fixture','fixture',0,'1.0.0',?,?,2,1,1,'/fixture/driver',?,'{}')",
            vec![ng_gateway_sdk::sdk::SDK_BOOT_CONTRACT.into(), ng_gateway_sdk::sdk::SDK_VERSION.into(), "b".repeat(64).into()],
        )).await?;
        let channel = ChannelRepository::create(
            new_channel("existing", serde_json::json!({})).into_active_model(),
            Some(&db),
        )
        .await?;
        ChannelConfigurationRepository::insert_initial(&db, channel.id).await?;
        let metrics = Arc::new(NGMetricsHub::new()?);
        let controls = Arc::new(Controls::default());
        let registry = Arc::new(DashMap::new());
        let factory: Arc<dyn DriverFactory + Send + Sync> = Arc::new(TestFactory {
            controls: Arc::clone(&controls),
        });
        let artifact = ng_gateway_models::domain::driver::DriverArtifactIdentity {
            checksum: "b".repeat(64),
            driver_type: "fixture".into(),
            version: "1.0.0".into(),
            boot_contract: ng_gateway_sdk::sdk::SDK_BOOT_CONTRACT.into(),
            sdk_version: ng_gateway_sdk::sdk::SDK_VERSION.into(),
            os_type: ng_gateway_models::enums::common::OsType::Mac,
            os_arch: ng_gateway_models::enums::common::OsArch::X86_64,
            size: 1,
        };
        registry.insert(
            1,
            crate::southward::loader::SouthwardRegistration::fixture(factory, artifact),
        );
        let settings = Arc::new(settings);
        let runtime = Arc::new(NGSouthwardManager::new(
            registry,
            Arc::clone(&metrics),
            Arc::clone(&settings),
            Arc::new(ng_gateway_sdk::revocation::Unavailable),
            Arc::new(ng_gateway_sdk::engineering::Unavailable),
        )?);
        let collector = Arc::new(NGCollector::new(
            Collector::default(),
            Arc::clone(&runtime),
            metrics,
            CancellationToken::new(),
            tokio::runtime::Handle::current(),
        ));
        let coordinator = ConfigurationCoordinator::new(ConfigurationCoordinatorParams {
            db,
            runtime,
            collector,
            bus: Arc::new(SouthwardDataBus::new()),
            gates: Arc::new(ChannelOperationGates::default()),
            settings,
            control_capacity: ControlCapacity::from(&ControlSettings::default()),
            host_runtime: tokio::runtime::Handle::current(),
        });
        Ok(Self {
            coordinator,
            controls,
        })
    }

    async fn state(
        &self,
        id: i32,
    ) -> Result<ng_gateway_models::entities::channel_configuration::Model, Box<dyn std::error::Error>>
    {
        Ok(
            ChannelConfigurationRepository::get(&self.coordinator.db, id)
                .await?
                .ok_or("missing configuration state")?,
        )
    }
}

fn new_channel(name: &str, config: serde_json::Value) -> NewChannel {
    NewChannel {
        name: name.into(),
        driver_id: 1,
        collection_type: StoredCollectionType::Report,
        period: None,
        report_type: StoredReportType::Change,
        connection_policy: ConnectionPolicy::default(),
        driver_config: config,
    }
}

#[path = "configuration_publication_tests.rs"]
mod publication_tests;

#[test]
fn activated_collection_outlives_the_configuration_requests_runtime(
) -> Result<(), Box<dyn std::error::Error>> {
    let host = Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()?;
    let request_runtime = Builder::new_current_thread().enable_all().build()?;
    let fixture = host.block_on(Fixture::new(Southward::default()))?;
    request_runtime.block_on(
        fixture
            .coordinator
            .apply(ConfigurationChange::UpdateChannel(Box::new(
                UpdateChannel {
                    id: 1,
                    name: "runtime-owner".into(),
                    driver_id: 1,
                    collection_type: StoredCollectionType::Collection,
                    period: Some(1000),
                    report_type: StoredReportType::Change,
                    connection_policy: ConnectionPolicy::default(),
                    driver_config: serde_json::json!({}),
                },
            ))),
    )?;
    assert_eq!(
        host.block_on(fixture.state(1))?.state,
        ConfigurationState::Active
    );
    drop(request_runtime);
    host.block_on(async {
        fixture.coordinator.shutdown().await?;
        fixture.coordinator.collector.stop().await?;
        fixture.coordinator.runtime.shutdown().await
    })?;
    Ok(())
}

fn update_channel(id: i32, name: &str, config: serde_json::Value) -> ConfigurationChange {
    ConfigurationChange::UpdateChannel(Box::new(UpdateChannel {
        id,
        name: name.into(),
        driver_id: 1,
        collection_type: StoredCollectionType::Report,
        period: None,
        report_type: StoredReportType::Change,
        connection_policy: ConnectionPolicy::default(),
        driver_config: config,
    }))
}

#[tokio::test]
async fn complete_wire_channel_update_clears_polling_period_when_switching_to_reports(
) -> Result<(), Box<dyn std::error::Error>> {
    let fixture = Fixture::new(Southward::default()).await?;
    for (collection_type, period) in [(1, Some(500)), (0, None)] {
        let request: UpdateChannel = serde_json::from_value(serde_json::json!({
            "id": 1, "name": "acquisition-switch", "driverId": 1,
            "collectionType": collection_type, "period": period, "reportType": 0,
            "connectionPolicy": ConnectionPolicy::default(), "driverConfig": {}
        }))?;
        fixture
            .coordinator
            .apply(ConfigurationChange::UpdateChannel(Box::new(request)))
            .await?;
        let stored = channel::Entity::find_by_id(1)
            .one(&fixture.coordinator.db)
            .await?
            .ok_or("missing updated channel")?;
        assert_eq!(stored.period, period);
        assert_eq!(
            stored.collection_type,
            if collection_type == 1 {
                StoredCollectionType::Collection
            } else {
                StoredCollectionType::Report
            }
        );
        let state = fixture.state(1).await?;
        assert_eq!(state.state, ConfigurationState::Active);
        assert_eq!(state.applied_revision, Some(state.desired_revision));
    }
    fixture.coordinator.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn strict_validation_rolls_back_desired_and_keeps_old_runtime_live(
) -> Result<(), Box<dyn std::error::Error>> {
    let fixture = Fixture::new(Southward::default()).await?;
    fixture.coordinator.reactivate(1, 1).await?;
    let ingress = fixture
        .coordinator
        .runtime
        .get_channel(1)
        .map(|channel| Arc::clone(&channel.ingress))
        .ok_or("missing runtime")?;
    let token = ingress.generation()?;
    let before = fixture.controls.created.load(Ordering::Acquire);
    assert!(fixture
        .coordinator
        .apply(update_channel(
            1,
            "invalid",
            serde_json::json!({"invalid": true})
        ))
        .await
        .is_err());
    assert_eq!(
        fixture.controls.created.load(Ordering::Acquire),
        before,
        "validation created a driver"
    );
    assert_eq!(fixture.state(1).await?.desired_revision, 1);
    assert_eq!(fixture.state(1).await?.state, ConfigurationState::Active);
    let row = channel::Entity::find_by_id(1)
        .one(&fixture.coordinator.db)
        .await?
        .ok_or("missing channel")?;
    assert_eq!(row.name, "existing");
    assert_eq!(ingress.generation()?, token);
    fixture.coordinator.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn factory_failure_keeps_committed_desired_and_permanently_revokes_old_source(
) -> Result<(), Box<dyn std::error::Error>> {
    let fixture = Fixture::new(Southward::default()).await?;
    fixture.coordinator.reactivate(1, 1).await?;
    let ingress = fixture
        .coordinator
        .runtime
        .get_channel(1)
        .map(|channel| Arc::clone(&channel.ingress))
        .ok_or("missing runtime")?;
    fixture
        .coordinator
        .apply(update_channel(
            1,
            "saved-new",
            serde_json::json!({"factoryFail": true}),
        ))
        .await?;
    let state = fixture.state(1).await?;
    assert_eq!(state.desired_revision, 2);
    assert_eq!(state.applied_revision, Some(1));
    assert_eq!(state.state, ConfigurationState::Failed);
    assert!(state
        .last_error
        .as_deref()
        .is_some_and(|error| error.contains("factory")));
    assert!(ingress.generation().is_err());
    assert!(ingress.is_revoked()?);
    assert_eq!(
        channel::Entity::find_by_id(1)
            .one(&fixture.coordinator.db)
            .await?
            .ok_or("missing channel")?
            .name,
        "saved-new"
    );
    fixture.coordinator.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn caller_cancellation_after_commit_does_not_cancel_activation_or_hold_database_transaction(
) -> Result<(), Box<dyn std::error::Error>> {
    let fixture = Fixture::new(Southward::default()).await?;
    fixture.coordinator.reactivate(1, 1).await?;
    let coordinator = Arc::clone(&fixture.coordinator);
    let caller = tokio::spawn(async move {
        coordinator
            .apply(update_channel(
                1,
                "survives-caller",
                serde_json::json!({"pauseFactory": true}),
            ))
            .await
    });
    timeout(
        Duration::from_secs(2),
        fixture.controls.entering_factory.notified(),
    )
    .await?;
    // One SQLite pool connection: this would time out if factory I/O held the transaction.
    let state = timeout(Duration::from_secs(1), fixture.state(1)).await??;
    assert_eq!(state.desired_revision, 2);
    assert_eq!(state.state, ConfigurationState::Activating);
    assert!(fixture
        .coordinator
        .gates
        .lock_for(1)
        .try_write_owned()
        .is_err());
    caller.abort();
    assert!(caller.await.is_err());
    fixture.controls.release_factory.notify_one();
    fixture.coordinator.shutdown().await?;
    let state = fixture.state(1).await?;
    assert_eq!(state.state, ConfigurationState::Active);
    assert_eq!(state.applied_revision, Some(2));
    assert!(fixture.coordinator.tasks.lock().await.is_empty());
    let admission = fixture
        .coordinator
        .admission
        .state
        .lock()
        .map_err(|_| "admission lock")?;
    assert_eq!(admission.count, 0);
    assert_eq!(admission.bytes, 0);
    Ok(())
}

#[tokio::test]
async fn create_disable_and_delete_use_the_same_fenced_workflow(
) -> Result<(), Box<dyn std::error::Error>> {
    let fixture = Fixture::new(Southward::default()).await?;
    fixture
        .coordinator
        .create_channel(new_channel("created", serde_json::json!({})))
        .await?;
    let ids = all_channel_ids(&fixture.coordinator.db).await?;
    let id = *ids
        .iter()
        .find(|id| **id != 1)
        .ok_or("created channel missing")?;
    assert_eq!(fixture.state(id).await?.state, ConfigurationState::Active);
    fixture
        .coordinator
        .change_channel_status(id, Status::Disabled)
        .await?;
    let state = fixture.state(id).await?;
    assert_eq!(state.desired_revision, 2);
    assert_eq!(state.applied_revision, Some(2));
    assert_eq!(state.state, ConfigurationState::Disabled);
    fixture.coordinator.delete_channel(id).await?;
    assert!(
        ChannelConfigurationRepository::get(&fixture.coordinator.db, id)
            .await?
            .is_none()
    );
    assert!(fixture.coordinator.runtime.get_channel(id).is_none());
    fixture.coordinator.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn moved_device_changes_both_channel_revisions_without_partial_index_ownership(
) -> Result<(), Box<dyn std::error::Error>> {
    let fixture = Fixture::new(Southward::default()).await?;
    fixture.coordinator.reactivate(1, 1).await?;
    fixture
        .coordinator
        .create_channel(new_channel("other", serde_json::json!({})))
        .await?;
    let other = *all_channel_ids(&fixture.coordinator.db)
        .await?
        .iter()
        .find(|id| **id != 1)
        .ok_or("other channel")?;
    fixture
        .coordinator
        .apply(ConfigurationChange::CreateDevices(vec![NewDevice {
            channel_id: 1,
            device_name: "moving".into(),
            device_type: "fixture".into(),
            driver_config: None,
        }]))
        .await?;
    let device = device::Entity::find()
        .one(&fixture.coordinator.db)
        .await?
        .ok_or("device")?;
    let old_revision = fixture.state(1).await?.desired_revision;
    let new_revision = fixture.state(other).await?.desired_revision;
    fixture
        .coordinator
        .apply(ConfigurationChange::UpdateDevices(vec![UpdateDevice {
            id: device.id,
            channel_id: other,
            device_name: device.device_name,
            device_type: device.device_type,
            status: Status::Enabled,
            driver_config: None,
        }]))
        .await?;
    assert_eq!(fixture.state(1).await?.desired_revision, old_revision + 1);
    assert_eq!(
        fixture.state(other).await?.desired_revision,
        new_revision + 1
    );
    let runtime_device = fixture
        .coordinator
        .runtime
        .get_device(device.id)
        .ok_or("runtime device")?;
    assert_eq!(runtime_device.config.channel_id(), other);
    assert!(!fixture
        .coordinator
        .runtime
        .channel_device_ids(1)
        .contains(&device.id));
    drop(runtime_device);
    fixture.coordinator.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn startup_returns_after_pending_is_durable_and_one_failed_ied_does_not_block_others(
) -> Result<(), Box<dyn std::error::Error>> {
    let fixture = Fixture::new(Southward::default()).await?;
    ChannelRepository::update(
        UpdateChannel {
            id: 1,
            name: "slow-unavailable".into(),
            driver_id: 1,
            collection_type: StoredCollectionType::Report,
            period: None,
            report_type: StoredReportType::Change,
            connection_policy: ConnectionPolicy::default(),
            driver_config: serde_json::json!({"pauseFactory": true, "startFail": true}),
        }
        .into(),
        Some(&fixture.coordinator.db),
    )
    .await?;
    let other = ChannelRepository::create(
        new_channel("healthy", serde_json::json!({})).into_active_model(),
        Some(&fixture.coordinator.db),
    )
    .await?;
    ChannelConfigurationRepository::insert_initial(&fixture.coordinator.db, other.id).await?;
    timeout(Duration::from_secs(1), fixture.coordinator.restore()).await??;
    timeout(
        Duration::from_secs(1),
        fixture.controls.entering_factory.notified(),
    )
    .await?;
    assert_eq!(
        fixture.state(1).await?.state,
        ConfigurationState::Activating
    );
    assert_eq!(
        fixture.state(other.id).await?.state,
        ConfigurationState::Pending
    );
    fixture.controls.release_factory.notify_one();
    timeout(Duration::from_secs(2), async {
        loop {
            let state = fixture.state(other.id).await?;
            if state.state == ConfigurationState::Active {
                return Ok::<_, Box<dyn std::error::Error>>(());
            }
            tokio::task::yield_now().await;
        }
    })
    .await??;
    assert_eq!(fixture.state(1).await?.state, ConfigurationState::Failed);
    assert_eq!(fixture.state(1).await?.desired_revision, 1);
    fixture.coordinator.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn manual_recovery_uses_the_same_revision_and_rejects_stale_requests(
) -> Result<(), Box<dyn std::error::Error>> {
    let fixture = Fixture::new(Southward::default()).await?;
    fixture.controls.unavailable.store(true, Ordering::Release);
    fixture.coordinator.reactivate(1, 1).await?;
    assert_eq!(fixture.state(1).await?.state, ConfigurationState::Failed);
    fixture.controls.unavailable.store(false, Ordering::Release);
    fixture.coordinator.reactivate(1, 1).await?;
    assert_eq!(fixture.state(1).await?.state, ConfigurationState::Active);
    assert_eq!(fixture.state(1).await?.desired_revision, 1);
    assert!(matches!(
        fixture.coordinator.reactivate(1, 2).await,
        Err(NGError::ConfigurationConflict(_))
    ));
    assert_eq!(fixture.state(1).await?.state, ConfigurationState::Active);
    fixture.coordinator.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn admission_is_bounded_by_count_and_serialized_bytes_without_spawning_waiters(
) -> Result<(), Box<dyn std::error::Error>> {
    let settings = serde_json::from_value::<Southward>(serde_json::json!({
        "configuration_max_pending": 1, "configuration_max_pending_bytes": 4096,
    }))?;
    let fixture = Fixture::new(settings).await?;
    let coordinator = Arc::clone(&fixture.coordinator);
    let caller = tokio::spawn(async move {
        coordinator
            .apply(update_channel(
                1,
                "waiting",
                serde_json::json!({"pauseFactory": true}),
            ))
            .await
    });
    timeout(
        Duration::from_secs(1),
        fixture.controls.entering_factory.notified(),
    )
    .await?;
    assert!(matches!(
        fixture
            .coordinator
            .change_channel_status(1, Status::Disabled)
            .await,
        Err(NGError::ServiceUnavailable)
    ));
    assert_eq!(fixture.coordinator.tasks.lock().await.len(), 1);
    fixture.controls.release_factory.notify_one();
    caller.await??;
    assert!(matches!(
        fixture
            .coordinator
            .apply(update_channel(
                1,
                "too-large",
                serde_json::json!({"content": "x".repeat(5000)})
            ))
            .await,
        Err(NGError::ServiceUnavailable)
    ));
    assert_eq!(fixture.state(1).await?.desired_revision, 2);
    fixture.coordinator.shutdown().await?;
    Ok(())
}

/// Build two independently routed aliases of one explicitly verified physical authority.
async fn bind_device(
    fixture: &Fixture,
    channel_id: i32,
    authority_id: PhysicalAuthorityId,
) -> Result<i32, Box<dyn std::error::Error>> {
    fixture
        .coordinator
        .apply(ConfigurationChange::CreateDevices(vec![NewDevice {
            channel_id,
            device_name: format!("device-{channel_id}"),
            device_type: "fixture".into(),
            driver_config: Some(serde_json::json!({"address": 7})),
        }]))
        .await?;
    let device_id = device::Entity::find()
        .all(&fixture.coordinator.db)
        .await?
        .into_iter()
        .find(|row| row.channel_id == channel_id)
        .ok_or("bound device missing")?
        .id;
    let capacity = &fixture.coordinator.control_capacity;
    ControlAuthorityRepository::propose_route(
        &fixture.coordinator.db,
        ControlRouteProposal {
            authority_id,
            channel_id,
            device_id,
            expected_revision: None,
            route_snapshot: serde_json::json!({"inspectedRoute": channel_id}),
        },
        "engineer:fixture",
        "Independent physical route inspection",
        capacity,
    )
    .await?;
    ControlAuthorityRepository::verify_route(
        &fixture.coordinator.db,
        device_id,
        1,
        engineering_verification(),
        capacity,
    )
    .await?;
    Ok(device_id)
}

fn engineering_verification() -> ControlVerification {
    ControlVerification {
        principal: "engineer:fixture".into(),
        reason: "Verified fixture identity and route".into(),
        evidence: serde_json::json!({"assetSerial": "fixture-physical-1"}),
    }
}

async fn physical_authority(
    fixture: &Fixture,
) -> Result<PhysicalAuthorityId, Box<dyn std::error::Error>> {
    let id = PhysicalAuthorityId::try_from(Uuid::new_v4())?;
    ControlAuthorityRepository::create(
        &fixture.coordinator.db,
        id,
        "physical fixture".into(),
        "engineer:fixture",
        &fixture.coordinator.control_capacity,
    )
    .await?;
    ControlAuthorityRepository::verify(
        &fixture.coordinator.db,
        id,
        1,
        engineering_verification(),
        &fixture.coordinator.control_capacity,
    )
    .await?;
    Ok(id)
}

async fn unknown_operation(
    fixture: &Fixture,
    authority_id: PhysicalAuthorityId,
    device_id: i32,
) -> Result<Uuid, Box<dyn std::error::Error>> {
    let id = Uuid::new_v4();
    ControlOperationRepository::register(
        &fixture.coordinator.db,
        ControlRegistration {
            session: None,
            operation_id: id,
            principal: "app:1".into(),
            scope: "fixture".into(),
            idempotency_key: id.to_string(),
            client_request: serde_json::json!({"write": true}),
            target_snapshot: serde_json::json!({"address": 7}),
            channel_id: 1,
            device_id,
            authority_binding_revision: 2,
            binding: ControlBinding {
                authority_id,
                requires_termination: true,
                requires_release: false,
                footprints: vec![ControlFootprint::Object {
                    space: "fixture".into(),
                    key: "physical-output".into(),
                }],
            },
            configuration_revision: fixture.state(1).await?.desired_revision_value()?,
            deadline: chrono::Utc::now() + chrono::Duration::minutes(5),
        },
        &fixture.coordinator.control_capacity,
    )
    .await?;
    ControlOperationRepository::record_dispatch(
        &fixture.coordinator.db,
        id,
        ControlOperationState::Registered,
        None,
        ControlSendPhase::Operate,
        None,
    )
    .await?;
    ControlOperationRepository::record_transition(
        &fixture.coordinator.db,
        id,
        ControlOperationState::Dispatching,
        Some(ControlSendPhase::Operate),
        ControlTransition {
            state: ControlOperationState::Indeterminate,
            reason: "Termination lost after sending".into(),
            evidence: Some(serde_json::json!({"association": 1})),
        },
    )
    .await?;
    Ok(id)
}

#[tokio::test]
async fn unknown_control_freezes_all_route_aliases_but_same_revision_monitoring_can_recover(
) -> Result<(), Box<dyn std::error::Error>> {
    let fixture = Fixture::new(Southward::default()).await?;
    let authority = physical_authority(&fixture).await?;
    let first = bind_device(&fixture, 1, authority).await?;
    fixture
        .coordinator
        .create_channel(new_channel("alias", serde_json::json!({})))
        .await?;
    let alias = *all_channel_ids(&fixture.coordinator.db)
        .await?
        .iter()
        .find(|id| **id != 1)
        .ok_or("alias")?;
    let second = bind_device(&fixture, alias, authority).await?;
    let operation_id = unknown_operation(&fixture, authority, first).await?;
    let revision = fixture.state(alias).await?.desired_revision_value()?;
    for change in [
        update_channel(
            alias,
            "remapped",
            serde_json::json!({"address": "different"}),
        ),
        ConfigurationChange::DeleteDevices(vec![second]),
        ConfigurationChange::DeleteChannel(alias),
    ] {
        assert!(matches!(
            fixture.coordinator.apply(change).await,
            Err(NGError::ConfigurationConflict(_))
        ));
        assert_eq!(
            fixture.state(alias).await?.desired_revision_value()?,
            revision
        );
        assert!(
            ControlAuthorityRepository::get_route(&fixture.coordinator.db, second)
                .await?
                .is_some()
        );
    }
    fixture.coordinator.reactivate(alias, revision).await?;
    assert_eq!(
        fixture.state(alias).await?.state,
        ConfigurationState::Active
    );
    assert_eq!(
        ControlOperationRepository::get(&fixture.coordinator.db, operation_id)
            .await?
            .ok_or("operation")?
            .state,
        ControlOperationState::Indeterminate
    );
    assert!(ControlAuthorityRepository::has_unresolved(&fixture.coordinator.db, authority).await?);
    fixture.coordinator.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn route_verification_changes_only_with_physical_configuration_and_rolls_back_atomically(
) -> Result<(), Box<dyn std::error::Error>> {
    let fixture = Fixture::new(Southward::default()).await?;
    let authority = physical_authority(&fixture).await?;
    let device_id = bind_device(&fixture, 1, authority).await?;
    fixture
        .coordinator
        .apply(update_channel(1, "renamed", serde_json::json!({})))
        .await?;
    let route = ControlAuthorityRepository::get_route(&fixture.coordinator.db, device_id)
        .await?
        .ok_or("route")?;
    assert_eq!(route.state, ControlVerificationState::Verified);
    assert_eq!(route.revision, 2);
    let events = ControlAuthorityRepository::events(&fixture.coordinator.db, authority)
        .await?
        .len();
    assert!(matches!(
        fixture
            .coordinator
            .apply(update_channel(
                1,
                "invalid",
                serde_json::json!({"invalid": true})
            ))
            .await,
        Err(NGError::ConfigurationError(_))
    ));
    assert_eq!(
        ControlAuthorityRepository::events(&fixture.coordinator.db, authority)
            .await?
            .len(),
        events
    );
    assert_eq!(
        ControlAuthorityRepository::get_route(&fixture.coordinator.db, device_id)
            .await?
            .ok_or("route")?
            .revision,
        2
    );
    fixture
        .coordinator
        .apply(update_channel(
            1,
            "changed-route",
            serde_json::json!({"address": "new"}),
        ))
        .await?;
    let changed = ControlAuthorityRepository::get_route(&fixture.coordinator.db, device_id)
        .await?
        .ok_or("route")?;
    assert_eq!(changed.authority_id, authority);
    assert_eq!(changed.state, ControlVerificationState::Unverified);
    assert_eq!(changed.revision, 3);
    assert_ne!(
        changed.configuration_fingerprint,
        route.configuration_fingerprint
    );
    assert!(changed.verification_evidence.is_none());
    assert_eq!(
        ControlAuthorityRepository::events(&fixture.coordinator.db, authority)
            .await?
            .len(),
        events + 1
    );
    fixture.coordinator.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn settled_route_deletion_and_device_move_retain_engineering_history(
) -> Result<(), Box<dyn std::error::Error>> {
    let fixture = Fixture::new(Southward::default()).await?;
    let authority = physical_authority(&fixture).await?;
    let device_id = bind_device(&fixture, 1, authority).await?;
    fixture
        .coordinator
        .create_channel(new_channel("destination", serde_json::json!({})))
        .await?;
    let other = *all_channel_ids(&fixture.coordinator.db)
        .await?
        .iter()
        .find(|id| **id != 1)
        .ok_or("other")?;
    fixture
        .coordinator
        .apply(ConfigurationChange::UpdateDevices(vec![UpdateDevice {
            id: device_id,
            channel_id: other,
            device_name: "moved".into(),
            device_type: "fixture".into(),
            status: Status::Enabled,
            driver_config: Some(Some(serde_json::json!({"address": 7}))),
        }]))
        .await?;
    assert!(
        ControlAuthorityRepository::get_route(&fixture.coordinator.db, device_id)
            .await?
            .is_none()
    );
    assert_eq!(
        device::Entity::find_by_id(device_id)
            .one(&fixture.coordinator.db)
            .await?
            .ok_or("device")?
            .channel_id,
        other
    );
    let events = ControlAuthorityRepository::events(&fixture.coordinator.db, authority).await?;
    assert_eq!(
        events.last().ok_or("engineering history")?.kind,
        "routeRemoved"
    );
    fixture.coordinator.delete_channel(other).await?;
    assert_eq!(
        ControlAuthorityRepository::events(&fixture.coordinator.db, authority)
            .await?
            .len(),
        events.len()
    );
    assert!(
        ControlAuthorityRepository::get(&fixture.coordinator.db, authority)
            .await?
            .is_some()
    );
    fixture.coordinator.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn channel_readers_share_dispatch_access_and_configuration_writer_waits(
) -> Result<(), Box<dyn std::error::Error>> {
    let fixture = Fixture::new(Southward::default()).await?;
    let gate = fixture.coordinator.gates.lock_for(1);
    let first = Arc::clone(&gate).read_owned().await;
    let second = Arc::clone(&gate).try_read_owned()?;
    let coordinator = Arc::clone(&fixture.coordinator);
    let mut change = tokio::spawn(async move {
        coordinator
            .apply(update_channel(1, "after-readers", serde_json::json!({})))
            .await
    });
    assert!(timeout(Duration::from_millis(20), &mut change)
        .await
        .is_err());
    assert_eq!(fixture.state(1).await?.desired_revision, 1);
    drop(first);
    assert!(timeout(Duration::from_millis(20), &mut change)
        .await
        .is_err());
    drop(second);
    timeout(Duration::from_secs(2), change).await???;
    assert_eq!(fixture.state(1).await?.desired_revision, 2);
    fixture.coordinator.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn failed_engineering_audit_rolls_back_device_delete_before_runtime_revoke(
) -> Result<(), Box<dyn std::error::Error>> {
    let fixture = Fixture::new(Southward::default()).await?;
    let authority = physical_authority(&fixture).await?;
    let device_id = bind_device(&fixture, 1, authority).await?;
    let revision = fixture.state(1).await?.desired_revision;
    let ingress = fixture
        .coordinator
        .runtime
        .get_channel(1)
        .map(|channel| Arc::clone(&channel.ingress))
        .ok_or("runtime channel")?;
    fixture.coordinator.db.execute(Statement::from_string(DatabaseBackend::Sqlite,
        "CREATE TRIGGER fail_engineering_audit BEFORE INSERT ON control_authority_event BEGIN SELECT RAISE(ABORT,'fixture audit storage failure'); END")).await?;
    assert!(fixture
        .coordinator
        .apply(ConfigurationChange::DeleteDevices(vec![device_id]))
        .await
        .is_err());
    assert!(device::Entity::find_by_id(device_id)
        .one(&fixture.coordinator.db)
        .await?
        .is_some());
    assert_eq!(
        ControlAuthorityRepository::get_route(&fixture.coordinator.db, device_id)
            .await?
            .ok_or("route")?
            .state,
        ControlVerificationState::Verified
    );
    assert_eq!(fixture.state(1).await?.desired_revision, revision);
    assert!(!ingress.is_revoked()?);
    fixture.coordinator.shutdown().await?;
    Ok(())
}

#[path = "configuration_capability_tests.rs"]
mod capability_tests;

#[tokio::test]
async fn material_rejection_preserves_desired_topology_before_sql_commit(
) -> Result<(), Box<dyn std::error::Error>> {
    let fixture = Fixture::new(Southward::default()).await?;
    let before = fixture.state(1).await?;
    let channel = channel::Entity::find_by_id(1)
        .one(&fixture.coordinator.db)
        .await?;
    let result = fixture
        .coordinator
        .apply(update_channel(
            1,
            "invalid-material",
            serde_json::json!({"material": true, "materialInvalid": true}),
        ))
        .await;
    assert!(
        matches!(result, Err(NGError::Material(ng_gateway_error::material::MaterialError::Invalid(message))) if message.contains("material rejected"))
    );
    assert_eq!(fixture.state(1).await?, before);
    assert_eq!(
        channel::Entity::find_by_id(1)
            .one(&fixture.coordinator.db)
            .await?,
        channel
    );
    assert_eq!(fixture.controls.created.load(Ordering::Acquire), 0);
    assert_eq!(
        fixture
            .coordinator
            .runtime
            .runtime
            .material_compiling
            .available_permits(),
        4
    );
    fixture.coordinator.shutdown().await?;
    fixture.coordinator.runtime.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn abandoned_material_waiter_retains_compilation_and_bytes_without_holding_sql(
) -> Result<(), Box<dyn std::error::Error>> {
    let fixture = Fixture::new(Southward::default()).await?;
    fixture
        .controls
        .material_pause
        .store(true, Ordering::Release);
    let bytes = fixture
        .coordinator
        .runtime
        .runtime
        .material_bytes
        .available_permits();
    let coordinator = Arc::clone(&fixture.coordinator);
    let request = tokio::spawn(async move {
        coordinator
            .apply(update_channel(
                1,
                "compiled",
                serde_json::json!({"material":true}),
            ))
            .await
    });
    tokio::time::timeout(
        Duration::from_secs(2),
        fixture.controls.material_entered.notified(),
    )
    .await?;
    request.abort();
    assert!(request.await.is_err_and(|cause| cause.is_cancelled()));
    // The sole real SQLite connection remains available while native preparation waits.
    let before = tokio::time::timeout(Duration::from_secs(1), fixture.state(1)).await??;
    assert_eq!(before.desired_revision_value()?, 1);
    assert_eq!(
        fixture
            .coordinator
            .runtime
            .runtime
            .material_compiling
            .available_permits(),
        3
    );
    assert_eq!(
        fixture
            .coordinator
            .runtime
            .runtime
            .material_bytes
            .available_permits(),
        bytes - 256
    );
    fixture.controls.material_release.notify_one();
    tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            if fixture.state(1).await?.desired_revision_value()? == 2 {
                break Ok::<_, Box<dyn std::error::Error>>(());
            }
            tokio::task::yield_now().await;
        }
    })
    .await??;
    fixture.coordinator.shutdown().await?;
    assert_eq!(fixture.controls.material_calls.load(Ordering::Acquire), 1);
    assert_eq!(
        fixture
            .coordinator
            .runtime
            .runtime
            .material_compiling
            .available_permits(),
        4
    );
    fixture.coordinator.runtime.shutdown().await?;
    assert_eq!(
        fixture
            .coordinator
            .runtime
            .runtime
            .material_bytes
            .available_permits(),
        bytes
    );
    Ok(())
}

#[tokio::test]
async fn shutdown_joins_actual_material_completion_before_releasing_admission(
) -> Result<(), Box<dyn std::error::Error>> {
    let fixture = Fixture::new(Southward::default()).await?;
    fixture
        .controls
        .material_pause
        .store(true, Ordering::Release);
    let coordinator = Arc::clone(&fixture.coordinator);
    let request = tokio::spawn(async move {
        coordinator
            .apply(update_channel(
                1,
                "retired-material",
                serde_json::json!({"material":true}),
            ))
            .await
    });
    tokio::time::timeout(
        Duration::from_secs(2),
        fixture.controls.material_entered.notified(),
    )
    .await?;
    let coordinator = Arc::clone(&fixture.coordinator);
    let mut shutdown = tokio::spawn(async move { coordinator.shutdown().await });
    assert!(
        tokio::time::timeout(Duration::from_millis(30), &mut shutdown)
            .await
            .is_err()
    );
    assert_eq!(
        fixture
            .coordinator
            .runtime
            .runtime
            .material_compiling
            .available_permits(),
        3
    );
    fixture.controls.material_release.notify_one();
    shutdown.await??;
    assert!(request.await?.is_err());
    assert_eq!(fixture.state(1).await?.desired_revision_value()?, 1);
    assert_eq!(
        fixture
            .coordinator
            .runtime
            .runtime
            .material_compiling
            .available_permits(),
        4
    );
    fixture.coordinator.runtime.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn compiled_resource_byte_admission_is_retained_and_never_evicts_an_owner(
) -> Result<(), Box<dyn std::error::Error>> {
    let settings: Southward =
        serde_json::from_value(serde_json::json!({"material_max_bytes":1024}))?;
    let fixture = Fixture::new(settings).await?;
    let mut channel = channel::Entity::find_by_id(1)
        .one(&fixture.coordinator.db)
        .await?
        .ok_or("channel")?;
    channel.driver_config = serde_json::json!({"material":true});
    let mut retained = Vec::new();
    for _ in 0..4 {
        retained.push(
            fixture
                .coordinator
                .runtime
                .prepare_channel_materials(
                    &channel,
                    Instant::now() + Duration::from_secs(5),
                    CancellationToken::new(),
                )
                .await?,
        );
    }
    assert_eq!(
        fixture
            .coordinator
            .runtime
            .runtime
            .material_bytes
            .available_permits(),
        0
    );
    assert!(matches!(
        fixture
            .coordinator
            .runtime
            .prepare_channel_materials(
                &channel,
                Instant::now() + Duration::from_secs(5),
                CancellationToken::new()
            )
            .await,
        Err(NGError::Material(
            ng_gateway_error::material::MaterialError::Capacity(_)
        ))
    ));
    assert_eq!(fixture.controls.material_calls.load(Ordering::Acquire), 4);
    retained.pop();
    let next = fixture
        .coordinator
        .runtime
        .prepare_channel_materials(
            &channel,
            Instant::now() + Duration::from_secs(5),
            CancellationToken::new(),
        )
        .await?;
    assert!(next.is_some());
    drop(next);
    drop(retained);
    assert_eq!(
        fixture
            .coordinator
            .runtime
            .runtime
            .material_bytes
            .available_permits(),
        1024
    );
    fixture.coordinator.shutdown().await?;
    fixture.coordinator.runtime.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn startup_material_failure_is_durable_without_advancing_the_desired_revision(
) -> Result<(), Box<dyn std::error::Error>> {
    let fixture = Fixture::new(Southward::default()).await?;
    channel::ActiveModel {
        id: Set(1),
        driver_config: Set(serde_json::json!({"material":true,"materialInvalid":true})),
        ..Default::default()
    }
    .update(&fixture.coordinator.db)
    .await?;
    fixture.coordinator.restore().await?;
    tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            let state = fixture.state(1).await?;
            if state.state == ConfigurationState::Failed {
                assert_eq!(state.desired_revision_value()?, 1);
                assert_eq!(state.applied_revision, None);
                assert!(state
                    .last_error
                    .is_some_and(|message| message.contains("material rejected")));
                break Ok::<_, Box<dyn std::error::Error>>(());
            }
            tokio::task::yield_now().await;
        }
    })
    .await??;
    assert_eq!(fixture.controls.created.load(Ordering::Acquire), 0);
    fixture.coordinator.shutdown().await?;
    fixture.coordinator.runtime.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn material_compilation_count_admission_cannot_start_a_fifth_worker(
) -> Result<(), Box<dyn std::error::Error>> {
    let fixture = Fixture::new(Southward::default()).await?;
    fixture
        .controls
        .material_pause
        .store(true, Ordering::Release);
    let mut channel = channel::Entity::find_by_id(1)
        .one(&fixture.coordinator.db)
        .await?
        .ok_or("channel")?;
    channel.driver_config = serde_json::json!({"material":true});
    let mut workers = JoinSet::new();
    for _ in 0..4 {
        let runtime = Arc::clone(&fixture.coordinator.runtime);
        let channel = channel.clone();
        workers.spawn(async move {
            runtime
                .prepare_channel_materials(
                    &channel,
                    Instant::now() + Duration::from_secs(5),
                    CancellationToken::new(),
                )
                .await
        });
    }
    tokio::time::timeout(Duration::from_secs(2), async {
        while fixture.controls.material_calls.load(Ordering::Acquire) != 4 {
            tokio::task::yield_now().await;
        }
    })
    .await?;
    assert!(matches!(
        fixture
            .coordinator
            .runtime
            .prepare_channel_materials(
                &channel,
                Instant::now() + Duration::from_secs(5),
                CancellationToken::new()
            )
            .await,
        Err(NGError::Material(
            ng_gateway_error::material::MaterialError::Capacity(_)
        ))
    ));
    assert_eq!(fixture.controls.material_calls.load(Ordering::Acquire), 4);
    fixture
        .controls
        .material_pause
        .store(false, Ordering::Release);
    fixture.controls.material_release.notify_waiters();
    while let Some(result) = workers.join_next().await {
        assert!(result??.is_some());
    }
    assert_eq!(
        fixture
            .coordinator
            .runtime
            .runtime
            .material_compiling
            .available_permits(),
        4
    );
    fixture.coordinator.shutdown().await?;
    fixture.coordinator.runtime.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn material_staging_is_returned_only_after_compile_and_retained_bytes_follow_last_owner(
) -> Result<(), Box<dyn std::error::Error>> {
    let settings: Southward =
        serde_json::from_value(serde_json::json!({"material_max_bytes":1024}))?;
    let fixture = Fixture::new(settings).await?;
    let mut channel = channel::Entity::find_by_id(1)
        .one(&fixture.coordinator.db)
        .await?
        .ok_or("channel")?;
    channel.driver_config = serde_json::json!({"material":true,"staging":true});
    let prepared = fixture
        .coordinator
        .runtime
        .prepare_channel_materials(
            &channel,
            Instant::now() + Duration::from_secs(5),
            CancellationToken::new(),
        )
        .await?
        .ok_or("prepared resource")?;
    assert_eq!(
        fixture
            .coordinator
            .runtime
            .runtime
            .material_bytes
            .available_permits(),
        768
    );
    let retained = prepared.clone();
    drop(prepared);
    assert_eq!(
        fixture
            .coordinator
            .runtime
            .runtime
            .material_bytes
            .available_permits(),
        768
    );
    drop(retained);
    assert_eq!(
        fixture
            .coordinator
            .runtime
            .runtime
            .material_bytes
            .available_permits(),
        1024
    );
    fixture.coordinator.shutdown().await?;
    fixture.coordinator.runtime.shutdown().await?;
    Ok(())
}
