use super::*;
use async_trait::async_trait;
use ng_gateway_common::metrics::NGMetricsHub;
use ng_gateway_domain::{
    domain::{
        channel::{ChangeChannelStatus, UpdateChannel},
        configuration::ConfigurationState,
        control::{
            ControlRegistration, ControlRouteProposal, ControlTransition, ControlVerification,
            ControlVerificationState,
        },
        device::{NewDevice, UpdateDevice},
        import::ImportedDevicePoints,
        point::{NewPoint, UpdatePoint},
    },
    enums::common::{
        AccessMode as StoredAccessMode, CollectionType as StoredCollectionType,
        DataPointType as StoredDataPointType, ReportType as StoredReportType, Status,
    },
    error::storage::StorageError,
    ports::{control_binding::ControlAuthorityStore, topology::ChannelInput},
    settings::{Collector, ControlSettings, EngineeringSettings, Sqlite},
};
use ng_gateway_models::{
    control::{
        binding::{ControlBinding, ControlFootprint, PhysicalAuthorityId},
        phase::ControlSendPhase,
        state::ControlOperationState,
    },
    value::{data_type::DataType, NGValue},
};
use ng_gateway_repository::{
    control_operation::SqliteControlOperations, installation::SqliteRepository,
};
use ng_gateway_runtime::{
    admission::{ByteLease, DataLease},
    allocation::Shared,
};
use ng_gateway_sdk::{
    collection::output::CollectionOutput,
    control::{ControlBindingRequest, ControlContext, ControlOutcome},
    error::{DriverError, DriverResult},
    ingress::SampleIngress,
    southward::{
        model::{
            ActionModel, ChannelModel, ConnectionPolicy, DeviceModel, PointModel,
            SouthwardInitContext,
        },
        types::{AccessMode, CollectionType, DataPointType, ReportType},
        CollectItem, Driver, DriverConfig, DriverFactory, RuntimeAction, RuntimeChannel,
        RuntimeDevice, RuntimeParameter, RuntimePoint,
    },
    supervision::{
        observer::{Observer, SouthwardObserverLabels},
        state::{ConnectionState, Phase},
    },
};
use ng_gateway_test_support::{
    sqlite::InstalledSqlite,
    sqlite_rows::{statement, ChannelRow, ConfigurationRow, DeviceRow, PointRow},
};
use sea_orm::{
    ConnectionTrait, DatabaseBackend, DatabaseConnection, DbErr, Statement, TransactionTrait,
};
use std::{future::pending, sync::atomic::AtomicUsize, time::Instant};
use tokio::{
    runtime::Builder,
    sync::{watch, Notify},
    task::JoinSet,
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
                .model_input(
                    read.digest,
                    ng_gateway_sdk::engineering::ReadContext {
                        deadline: context.deadline,
                        cancel: context.cancel.clone(),
                        max_bytes: 16 * 1024 * 1024,
                        max_model_bytes: 64 * 1024 * 1024,
                    },
                )
                .await?;
            if source.source.digest != read.digest {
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

    fn capabilities(&self) -> &'static [ng_gateway_sdk::capability::Definition] {
        capability_tests::DEFINITIONS
    }
    async fn create_driver(
        &self,
        ctx: SouthwardInitContext,
    ) -> DriverResult<ng_gateway_sdk::allocation::Shared<dyn Driver>> {
        let output_storage = ng_gateway_sdk::allocation::PreparedShared::try_new(
            &ctx.allocation_budget,
        )
        .map_err(|error| {
            ng_gateway_sdk::error::DriverError::ExecutionError(format!(
                "fixture driver output admission refused: {error}"
            ))
        })?;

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
        Ok(output_storage
            .initialize(TestDriver {
                _prepared: prepared,
                controls: Arc::clone(&self.controls),
                observer,
                state,
                fail_start: channel.model.driver_config["startFail"] == true,
                stall_start: channel.model.driver_config["startStall"] == true,
            })
            .map_err(|error| {
                ng_gateway_sdk::error::DriverError::ExecutionError(format!(
                    "driver output initialization failed: {error}"
                ))
            })?
            .map(|value| value as &dyn ng_gateway_sdk::southward::Driver))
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
    stall_start: bool,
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
        context: ng_gateway_sdk::capability::Context,
    ) -> DriverResult<ng_gateway_sdk::capability::Reply> {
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
                    Ok::<(), DriverError>(())
                })
                .await?;
        }
        context
            .respond(&serde_json::json!({"observed":true}))
            .map_err(Into::into)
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
        if self.stall_start {
            pending::<()>().await;
        }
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
        items: &[CollectItem],
        context: ng_gateway_sdk::collection::CollectionContext,
    ) -> DriverResult<ng_gateway_sdk::collection::CollectionOutcome> {
        let output = CollectionOutput::new(
            &context,
            items
                .iter()
                .map(|(device, _)| (device.id(), device.device_name())),
            0,
        )?;
        context
            .run(async { Ok(output) })
            .await?
            .finish(chrono::Utc::now())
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
    fn data_type(&self) -> ng_gateway_models::value::data_type::DataType {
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

#[test]
fn mixed_access_topology_publishes_a_stable_readable_snapshot() {
    let index = crate::southward::index::RuntimeIndex::default();
    let make_point = |id: i32, access_mode| {
        Arc::new(TestPoint {
            model: PointModel {
                id,
                device_id: 7,
                name: id.to_string(),
                key: id.to_string(),
                r#type: DataPointType::Telemetry,
                data_type: DataType::Int32,
                access_mode,
                unit: None,
                min_value: None,
                max_value: None,
                transform: ng_gateway_sdk::transform::Transform::default(),
                driver_config: serde_json::json!({}),
            },
        }) as Arc<dyn RuntimePoint>
    };
    let read = make_point(1, AccessMode::ReadWrite);
    let write = make_point(2, AccessMode::Write);
    index.set_device_points(7, vec![Arc::clone(&read)]);
    assert!(Arc::ptr_eq(
        &index.get_device_points(7),
        &index.readable_device_points(7)
    ));

    index.set_device_points(7, vec![Arc::clone(&read), Arc::clone(&write)]);
    let readable = index.readable_device_points(7);
    assert_eq!(
        readable.iter().map(|point| point.id()).collect::<Vec<_>>(),
        [1]
    );
    assert_eq!(index.get_device_points(7).len(), 2);
    assert_eq!(index.get_writable_data_points(7).len(), 2);
    assert!(Arc::ptr_eq(&readable, &index.readable_device_points(7)));

    index.mutate_device_points(7, |points| points.retain(|point| point.id() != 1));
    assert_eq!(index.get_device_points(7).len(), 1);
    assert!(index.readable_device_points(7).is_empty());
    assert_eq!(readable.len(), 1);
}

struct Fixture {
    /// Metadata observations share the coordinator's existing original domain.
    receiving: Shared<DataLease>,
    db: DatabaseConnection,
    authorities: Arc<dyn ControlAuthorityStore>,
    operations: Arc<SqliteControlOperations>,
    coordinator: Arc<ConfigurationCoordinator>,
    controls: Arc<Controls>,
    installed: Option<(InstalledSqlite, SqliteRepository)>,
}

impl Fixture {
    async fn new(settings: Southward) -> Result<Self, Box<dyn std::error::Error>> {
        let installed = InstalledSqlite::new().await?;
        let (repository, db) = InstalledSqlite::open_at_with_pool(installed.path()).await?;
        let fixture = Self::with_repository(
            settings,
            &repository,
            db,
            (&EngineeringSettings::default()).into(),
            None,
        )
        .await?;
        Ok(Self {
            installed: Some((installed, repository)),
            ..fixture
        })
    }

    /// Reuse the real authority database when testing authenticated engineering publication.
    async fn with_repository(
        settings: Southward,
        repository: &SqliteRepository,
        db: DatabaseConnection,
        publication_limits: EngineeringPublicationQuotaLimits,
        engineering: Option<Arc<EngineeringService>>,
    ) -> Result<Self, Box<dyn std::error::Error>> {
        db.execute_raw(Statement::from_string(
            DatabaseBackend::Sqlite,
            "PRAGMA foreign_keys=ON",
        ))
        .await?;
        db.execute_raw(Statement::from_sql_and_values(DatabaseBackend::Sqlite,
            "INSERT INTO driver(id,name,driver_type,source,version,boot_contract,sdk_version,os_type,os_arch,size,path,checksum,metadata) VALUES(1,'fixture','fixture',0,'1.0.0',?,?,2,1,1,'/fixture/driver',?,'{}')",
            vec![ng_gateway_sdk::sdk::SDK_BOOT_CONTRACT.into(), ng_gateway_sdk::sdk::SDK_VERSION.into(), "b".repeat(64).into()],
        )).await?;
        let channel =
            insert_fixture_channel(&db, new_channel("existing", serde_json::json!({}))).await?;
        ConfigurationRow::seed(&db, channel).await?;
        let metrics = Arc::new(NGMetricsHub::new()?);
        let controls = Arc::new(Controls::default());
        let registry = Arc::new(DashMap::new());
        let allocation_budget = {
            let root = ng_gateway_runtime::admission::ByteBudget::control_bytes()
                .expect("test root layout");
            ng_gateway_runtime::admission::ByteBudget::try_new(
                root.checked_add(256 * 1024 * 1024)
                    .expect("test quota total"),
            )
            .expect("test budget admission")
        };
        let factory: Shared<dyn DriverFactory> =
            Shared::try_new(&allocation_budget, || TestFactory {
                controls: Arc::clone(&controls),
            })
            .map_err(|error| {
                ng_gateway_domain::error::NGError::Error(format!(
                    "fixture factory admission refused: {error}"
                ))
            })?
            .map(|value| value as &dyn DriverFactory);
        let artifact = ng_gateway_domain::domain::driver::DriverArtifactIdentity {
            checksum: "b".repeat(64),
            driver_type: "fixture".into(),
            version: "1.0.0".into(),
            boot_contract: ng_gateway_sdk::sdk::SDK_BOOT_CONTRACT.into(),
            sdk_version: ng_gateway_sdk::sdk::SDK_VERSION.into(),
            os_type: ng_gateway_domain::enums::common::OsType::Mac,
            os_arch: ng_gateway_domain::enums::common::OsArch::X86_64,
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
            allocation_budget.clone(),
            tokio::runtime::Handle::current(),
        )?);
        let collector = Arc::new(NGCollector::new(
            Collector::default(),
            Arc::clone(&runtime),
            metrics,
            CancellationToken::new(),
            tokio::runtime::Handle::current(),
        ));
        let coordinator = ConfigurationCoordinator::new(ConfigurationCoordinatorParams {
            activation_store: repository.channel_activation_store(),
            restoration: repository.channel_restoration(),
            writer: repository.configuration_writer(),
            publication_store: repository.publication_writer(),
            runtime,
            collector,
            capabilities: None,
            bus: Arc::new(SouthwardDataBus::default()),
            gates: Arc::new(ChannelOperationGates::default()),
            settings,
            publication_limits,
            engineering,
            control_capacity: ControlCapacity::from(&ControlSettings::default()),
            host_runtime: tokio::runtime::Handle::current(),
            original: allocation_budget.clone(),
        })?;
        let receiving = Shared::try_new(&coordinator.original, || {
            DataLease::from(ByteLease::new(coordinator.original.clone()))
        })?;
        Ok(Self {
            receiving,
            db,
            authorities: repository.control_authority(),
            operations: repository.control_operations(),
            coordinator,
            controls,
            installed: None,
        })
    }

    async fn channel_ids(&self) -> Result<BTreeSet<i32>, sea_orm::DbErr> {
        ChannelRow::ids(&self.db).await
    }

    fn material_quota(
        &self,
    ) -> ng_gateway_domain::domain::resource_quota::southward_materials::SouthwardMaterialQuotaSnapshot{
        self.coordinator
            .runtime
            .runtime
            .material_quota
            .snapshot(true)
    }

    /// Observe the five UI topology counters through the real aggregate hub.
    async fn topology_counts(&self) -> [usize; 5] {
        let metrics = self.coordinator.runtime.get_metrics().await;
        [
            metrics.total_channels,
            metrics.connected_channels,
            metrics.total_devices,
            metrics.active_devices,
            metrics.total_data_points,
        ]
    }

    async fn state(&self, id: i32) -> Result<ConfigurationRow, Box<dyn std::error::Error>> {
        Ok(ConfigurationRow::read(&self.db, id)
            .await?
            .ok_or("missing configuration state")?)
    }

    async fn authority_events(&self, id: PhysicalAuthorityId) -> Result<Vec<String>, DbErr> {
        self.db
            .query_all_raw(Statement::from_sql_and_values(
                DatabaseBackend::Sqlite,
                "SELECT kind FROM control_authority_event WHERE authority_id=? ORDER BY id",
                [id.to_string().into()],
            ))
            .await?
            .into_iter()
            .map(|row| row.try_get("", "kind"))
            .collect()
    }
}

async fn insert_fixture_channel(
    db: &DatabaseConnection,
    channel: NewChannel,
) -> Result<i32, Box<dyn std::error::Error>> {
    let transaction = db.begin().await?;
    let id = ChannelRow::insert(&transaction, channel).await?;
    transaction.commit().await?;
    Ok(id)
}

fn material_fixture(channel: &ChannelRow) -> ChannelInput {
    let model = serde_json::from_value::<ConnectionPolicy>(channel.connection_policy.clone())
        .map_err(|error| DbErr::Json(error.to_string()))
        .and_then(|connection_policy| {
            connection_policy
                .validate()
                .map_err(|error| DbErr::Type(error.to_string()))?;
            Ok(ChannelModel {
                id: channel.id,
                driver_id: channel.driver_id,
                name: channel.name.clone(),
                collection_type: channel.collection_type.into(),
                period: channel.period,
                report_type: channel.report_type.into(),
                status: channel.status.into(),
                connection_policy,
                driver_config: channel.driver_config.clone(),
            })
        })
        .map_err(StorageError::database)
        .map_err(NGError::from);
    ChannelInput {
        channel_id: channel.id,
        driver_id: channel.driver_id,
        status: channel.status.into(),
        model,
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

#[path = "../configuration_publication.rs"]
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
    request_runtime.block_on(fixture.coordinator.apply_fixture(
        ConfigurationChange::UpdateChannel(Box::new(UpdateChannel {
            id: 1,
            name: "runtime-owner".into(),
            driver_id: 1,
            collection_type: StoredCollectionType::Collection,
            period: Some(1000),
            report_type: StoredReportType::Change,
            connection_policy: ConnectionPolicy::default(),
            driver_config: serde_json::json!({}),
        })),
    ))?;
    assert_eq!(
        host.block_on(fixture.state(1))?.state,
        ConfigurationState::Active
    );
    drop(request_runtime);
    host.block_on(async {
        fixture.coordinator.shutdown().await?;
        fixture.coordinator.collector.stop().await?;
        fixture
            .coordinator
            .runtime
            .shutdown(tokio::time::Instant::now() + std::time::Duration::from_secs(10))
            .await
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
async fn complete_channel_update_clears_polling_period_when_switching_to_reports(
) -> Result<(), Box<dyn std::error::Error>> {
    let fixture = Fixture::new(Southward::default()).await?;
    for (collection_type, period) in [
        (StoredCollectionType::Collection, Some(500)),
        (StoredCollectionType::Report, None),
    ] {
        let request = UpdateChannel {
            id: 1,
            name: "acquisition-switch".into(),
            driver_id: 1,
            collection_type,
            period,
            report_type: StoredReportType::Change,
            connection_policy: ConnectionPolicy::default(),
            driver_config: serde_json::json!({}),
        };
        fixture
            .coordinator
            .apply_fixture(ConfigurationChange::UpdateChannel(Box::new(request)))
            .await?;
        let stored = ChannelRow::read(&fixture.db, 1)
            .await?
            .ok_or("missing updated channel")?;
        assert_eq!(stored.period, period);
        assert_eq!(stored.collection_type, collection_type);
        let state = fixture.state(1).await?;
        assert_eq!(state.state, ConfigurationState::Active);
        assert_eq!(state.applied_revision, Some(state.desired_revision));
    }
    fixture.coordinator.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn topology_updates_commit_nullable_changes_and_keep_device_status(
) -> Result<(), Box<dyn std::error::Error>> {
    let fixture = Fixture::new(Southward::default()).await?;
    fixture.controls.engineering.store(true, Ordering::Release);
    let address = serde_json::json!({"address": 7});
    fixture
        .coordinator
        .apply_fixture(ConfigurationChange::CreateDevices(vec![NewDevice {
            channel_id: 1,
            device_name: "configuration patch".into(),
            device_type: "fixture".into(),
            driver_config: Some(address.clone()),
        }]))
        .await?;
    let device = DeviceRow::first(&fixture.db).await?.ok_or("device")?;
    fixture
        .coordinator
        .apply_fixture(ConfigurationChange::SetDeviceStatus(
            ng_gateway_domain::domain::device::ChangeDeviceStatus {
                id: device.id,
                status: Status::Disabled,
            },
        ))
        .await?;
    fixture
        .coordinator
        .apply_fixture(ConfigurationChange::CreatePoints(vec![NewPoint {
            device_id: device.id,
            name: "temperature".into(),
            key: "temp".into(),
            r#type: StoredDataPointType::Telemetry,
            data_type: DataType::UInt16.into(),
            access_mode: StoredAccessMode::Read,
            unit: Some("C".into()),
            min_value: Some(0.0),
            max_value: None,
            transform_data_type: None,
            transform_scale: Some(2.0),
            transform_offset: None,
            transform_negate: false,
            driver_config: serde_json::json!({}),
        }]))
        .await?;
    let stored = PointRow::first(&fixture.db).await?.ok_or("point")?;
    let replacement = serde_json::json!({"address": 3});
    for (driver_config, unit, scale, expected_config, expected_unit, expected_scale) in [
        (None, None, None, Some(address), Some("C"), Some(2.0)),
        (
            Some(Some(replacement.clone())),
            Some(Some("F".into())),
            Some(Some(3.0)),
            Some(replacement),
            Some("F"),
            Some(3.0),
        ),
        (Some(None), Some(None), Some(None), None, None, None),
    ] {
        fixture
            .coordinator
            .apply_fixture(ConfigurationChange::UpdateDevices(vec![UpdateDevice {
                id: device.id,
                channel_id: 1,
                device_name: "updated configuration".into(),
                device_type: "fixture".into(),
                driver_config,
            }]))
            .await?;
        fixture
            .coordinator
            .apply_fixture(ConfigurationChange::UpdatePoints(vec![UpdatePoint {
                id: stored.id,
                device_id: device.id,
                name: "temperature".into(),
                key: "temp".into(),
                r#type: stored.r#type,
                data_type: stored.data_type,
                access_mode: stored.access_mode,
                unit,
                min_value: None,
                max_value: None,
                transform_data_type: None,
                transform_scale: scale,
                transform_offset: None,
                transform_negate: false,
                driver_config: serde_json::json!({}),
            }]))
            .await?;
        let device = DeviceRow::read(&fixture.db, device.id)
            .await?
            .ok_or("updated device")?;
        assert_eq!(device.driver_config, expected_config);
        assert_eq!(device.status, Status::Disabled);
        let point = PointRow::read(&fixture.db, stored.id)
            .await?
            .ok_or("updated point")?;
        assert_eq!(point.unit.as_deref(), expected_unit);
        assert_eq!(point.min_value, Some(0.0));
        assert_eq!(point.transform_scale, expected_scale);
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
        .apply_fixture(update_channel(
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
    let row = ChannelRow::read(&fixture.db, 1)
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
        .apply_fixture(update_channel(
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
        ChannelRow::read(&fixture.db, 1)
            .await?
            .ok_or("missing channel")?
            .name,
        "saved-new"
    );
    fixture.coordinator.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn activation_deadline_marks_the_fenced_runtime_failed(
) -> Result<(), Box<dyn std::error::Error>> {
    let settings = serde_json::from_value(serde_json::json!({ "start_timeout_ms": 50 }))?;
    let fixture = Fixture::new(settings).await?;
    fixture.coordinator.reactivate(1, 1).await?;
    fixture
        .coordinator
        .apply_fixture(update_channel(
            1,
            "unreachable",
            serde_json::json!({ "startStall": true }),
        ))
        .await?;

    let persisted = fixture.state(1).await?;
    assert_eq!(persisted.state, ConfigurationState::Failed);
    assert_eq!(persisted.desired_revision, 2);
    assert_eq!(persisted.applied_revision, Some(1));

    let channel = fixture
        .coordinator
        .runtime
        .get_channel(1)
        .ok_or("missing fenced runtime generation")?;
    assert_eq!(channel.configuration_revision, 2);
    assert_eq!(channel.state.phase, Phase::Failed);
    let failure = channel
        .state
        .last_failure
        .as_ref()
        .ok_or("missing failure")?;
    assert_eq!(
        failure.code.as_deref(),
        Some("configuration_activation_failed")
    );
    assert_eq!(
        Some(failure.summary.as_ref()),
        persisted.last_error.as_deref()
    );
    let ingress = Arc::clone(&channel.ingress);
    drop(channel);
    assert!(ingress.shutdown_confirmed()?);
    assert!(ingress.generation().is_err());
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
            .apply_fixture(update_channel(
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
        .create_channel_fixture(new_channel("created", serde_json::json!({})))
        .await?;
    let ids = fixture.channel_ids().await?;
    let id = *ids
        .iter()
        .find(|id| **id != 1)
        .ok_or("created channel missing")?;
    assert_eq!(fixture.state(id).await?.state, ConfigurationState::Active);
    fixture
        .coordinator
        .change_channel_status_fixture(id, Status::Disabled)
        .await?;
    let state = fixture.state(id).await?;
    assert_eq!(state.desired_revision, 2);
    assert_eq!(state.applied_revision, Some(2));
    assert_eq!(state.state, ConfigurationState::Disabled);
    let deletion = crate::request_input_fixture::input(&fixture.coordinator.original, || id)?;
    fixture
        .coordinator
        .delete_channel(deletion)
        .await
        .into_parts()
        .value?;
    assert!(ConfigurationRow::read(&fixture.db, id).await?.is_none());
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
        .create_channel_fixture(new_channel("other", serde_json::json!({})))
        .await?;
    let other = *fixture
        .channel_ids()
        .await?
        .iter()
        .find(|id| **id != 1)
        .ok_or("other channel")?;
    fixture
        .coordinator
        .apply_fixture(ConfigurationChange::CreateDevices(vec![NewDevice {
            channel_id: 1,
            device_name: "moving".into(),
            device_type: "fixture".into(),
            driver_config: None,
        }]))
        .await?;
    let device = DeviceRow::first(&fixture.db).await?.ok_or("device")?;
    let old_revision = fixture.state(1).await?.desired_revision;
    let new_revision = fixture.state(other).await?.desired_revision;
    fixture
        .coordinator
        .apply_fixture(ConfigurationChange::UpdateDevices(vec![UpdateDevice {
            id: device.id,
            channel_id: other,
            device_name: device.device_name,
            device_type: device.device_type,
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
    let db = &fixture.db;
    db.execute_raw(Statement::from_sql_and_values(
        DatabaseBackend::Sqlite,
        "UPDATE channel SET name = ?, driver_config = ? WHERE id = 1",
        [
            "slow-unavailable".into(),
            serde_json::json!({"pauseFactory": true, "startFail": true}).into(),
        ],
    ))
    .await?;
    let other = insert_fixture_channel(db, new_channel("healthy", serde_json::json!({}))).await?;
    ConfigurationRow::seed(&fixture.db, other).await?;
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
        fixture.state(other).await?.state,
        ConfigurationState::Pending
    );
    fixture.controls.release_factory.notify_one();
    timeout(Duration::from_secs(2), async {
        loop {
            let state = fixture.state(other).await?;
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
async fn reactivation_writer_failure() -> Result<(), Box<dyn std::error::Error>> {
    let fixture = Fixture::new(Southward::default()).await?;
    let before = fixture.state(1).await?;
    let db = &fixture.db;
    db.execute_unprepared(
        "CREATE TRIGGER refuse_reactivation BEFORE UPDATE ON channel_configuration
         WHEN NEW.state = 'activating' BEGIN
             SELECT RAISE(ABORT, 'fixture reactivation storage failure');
         END",
    )
    .await?;
    let result = fixture.coordinator.reactivate(1, 1).await;
    let Err(NGError::StorageError(StorageError::DBError(cause))) = &result else {
        return Err(
            format!("expected the original SQLite write error, observed {result:?}").into(),
        );
    };
    assert!(cause
        .to_string()
        .contains("fixture reactivation storage failure"));
    assert_eq!(fixture.state(1).await?, before);

    let activation = fixture
        .coordinator
        .activation_store
        .update(1, 1, ActivationUpdate::Activating)
        .await;
    let Err(activation) = activation else {
        return Err("activation write should retain the SQLite failure".into());
    };
    assert_eq!(activation.to_string(), cause.to_string());
    assert!(matches!(
        NGError::from(activation),
        NGError::StorageError(StorageError::DBError(_))
    ));

    db.execute_unprepared("DROP TRIGGER refuse_reactivation")
        .await?;
    fixture.coordinator.reactivate(1, 1).await?;
    let restored = fixture.state(1).await?;
    assert_eq!(restored.state, ConfigurationState::Active);
    assert_eq!(restored.desired_revision, before.desired_revision);
    fixture.coordinator.shutdown().await?;
    Ok(())
}

/// Reject a late driver-model error before publishing devices, points or a revision.
#[tokio::test]
async fn workbook_import_rolls_back_and_reopens() -> Result<(), Box<dyn std::error::Error>> {
    let fixture = Fixture::new(Southward::default()).await?;
    fixture.controls.engineering.store(true, Ordering::Release);
    fixture.coordinator.reactivate(1, 1).await?;
    let before = fixture.state(1).await?;
    let groups = ["array-0", "array-1"]
        .into_iter()
        .map(|key| {
            let point: NewPoint = serde_json::from_value(serde_json::json!({
                "deviceId": 0, "name": key, "key": key,
                "type": 1, "dataType": 3, "accessMode": 2, "driverConfig": {},
                "transformNegate": false
            }))?;
            Ok::<_, serde_json::Error>(ImportedDevicePoints {
                device: NewDevice {
                    channel_id: 1,
                    device_name: key.into(),
                    device_type: "fixture".into(),
                    driver_config: None,
                },
                points: vec![point],
            })
        })
        .collect::<Result<Vec<_>, _>>()?;
    let db = &fixture.db;
    db.execute_unprepared(
        "CREATE TRIGGER refuse_workbook_point BEFORE INSERT ON point WHEN NEW.key = 'array-1'
         BEGIN SELECT RAISE(ROLLBACK, 'fixture automatically rolled back workbook import'); END",
    )
    .await?;
    let rejected = fixture
        .coordinator
        .apply_fixture(ConfigurationChange::ImportDevicePoints(groups.clone()))
        .await;
    db.execute_unprepared("DROP TRIGGER refuse_workbook_point")
        .await?;
    let Err(NGError::StorageError(StorageError::TransactionRollback(failure))) = rejected else {
        return Err(format!("Workbook rollback lost its original failure: {rejected:?}").into());
    };
    assert!(matches!(&failure.primary,
        NGError::StorageError(StorageError::DBError(error))
            if error.to_string().contains("fixture automatically rolled back workbook import")));
    assert!(matches!(&failure.rollback, StorageError::DBError(error)
        if error.to_string().contains("cannot rollback - no transaction is active")));
    assert!(DeviceRow::all(db).await?.is_empty());
    assert!(PointRow::all(db).await?.is_empty());
    assert_eq!(
        fixture.state(1).await?.desired_revision,
        before.desired_revision
    );
    fixture
        .controls
        .invalid_point
        .store(true, Ordering::Release);
    assert!(matches!(
        fixture.coordinator.apply_fixture(ConfigurationChange::ImportDevicePoints(groups.clone())).await,
        Err(NGError::ConfigurationError(message)) if message.contains("rejected final engineering point")
    ));
    assert!(DeviceRow::all(db).await?.is_empty());
    assert!(PointRow::all(db).await?.is_empty());
    let rolled_back = fixture.state(1).await?;
    assert_eq!(rolled_back.desired_revision, before.desired_revision);
    assert_eq!(rolled_back.applied_revision, before.applied_revision);

    fixture
        .controls
        .invalid_point
        .store(false, Ordering::Release);
    fixture
        .coordinator
        .apply_fixture(ConfigurationChange::ImportDevicePoints(groups))
        .await?;
    let committed = fixture.state(1).await?;
    assert_eq!(committed.desired_revision, before.desired_revision + 1);
    assert_eq!(committed.applied_revision, Some(committed.desired_revision));
    fixture.coordinator.shutdown().await?;
    let (database, repository) = fixture
        .installed
        .as_ref()
        .ok_or("missing installed database")?;
    repository.close().await?;
    let (reopened, db) = InstalledSqlite::open_at_with_pool(database.path()).await?;
    let devices = DeviceRow::all(&db).await?;
    let points = PointRow::all(&db).await?;
    assert_eq!((devices.len(), points.len()), (2, 2));
    for point in points {
        let owner = devices
            .iter()
            .find(|device| device.id == point.device_id)
            .ok_or("missing imported device")?;
        assert_eq!(owner.device_name, point.key);
    }
    let persisted = ConfigurationRow::read(&db, 1)
        .await?
        .ok_or("missing imported revision")?;
    assert_eq!(persisted.desired_revision, committed.desired_revision);
    assert_eq!(persisted.applied_revision, committed.applied_revision);
    reopened.close().await?;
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
            .apply_fixture(update_channel(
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
    let busy = fixture.coordinator.quota_snapshot()?;
    assert_eq!(busy.pending.used.0, 1);
    assert_eq!(busy.pending.peak.0, 1);
    assert!(busy.bytes.used.0 > 0);
    assert_eq!(busy.bytes.used, busy.bytes.peak);
    assert!(matches!(
        fixture
            .coordinator
            .change_channel_status_fixture(1, Status::Disabled)
            .await,
        Err(NGError::ServiceUnavailable)
    ));
    assert_eq!(fixture.coordinator.tasks.lock().await.len(), 1);
    assert_eq!(fixture.coordinator.quota_snapshot()?.refused_pending.0, 1);
    fixture.controls.release_factory.notify_one();
    caller.await??;
    assert!(matches!(
        fixture
            .coordinator
            .apply_fixture(update_channel(
                1,
                "too-large",
                serde_json::json!({"content": "x".repeat(5000)})
            ))
            .await,
        Err(NGError::ServiceUnavailable)
    ));
    assert_eq!(fixture.state(1).await?.desired_revision, 2);
    let settled = fixture.coordinator.quota_snapshot()?;
    assert_eq!(settled.pending.used.0, 0);
    assert_eq!(settled.bytes.used.0, 0);
    assert_eq!(settled.refused_payload.0, 1);
    assert_eq!(settled.bytes.peak, busy.bytes.peak);
    fixture.coordinator.shutdown().await?;
    assert!(!fixture.coordinator.quota_snapshot()?.accepting);

    let settings = serde_json::from_value::<Southward>(serde_json::json!({
        "configuration_max_pending": 2, "configuration_max_pending_bytes": 12,
    }))?;
    let byte_owner = Fixture::new(settings).await?;
    let permit = byte_owner.coordinator.reserve(&super::Operation::Restore)?;
    assert!(matches!(
        byte_owner.coordinator.reserve(&super::Operation::Restore),
        Err(NGError::ServiceUnavailable)
    ));
    let held = byte_owner.coordinator.quota_snapshot()?;
    assert_eq!(held.pending.used.0, 1);
    assert_eq!(held.refused_pending.0, 0);
    assert_eq!(held.refused_bytes.0, 1);
    drop(permit);
    assert_eq!(byte_owner.coordinator.quota_snapshot()?.bytes.used.0, 0);
    drop(byte_owner.coordinator.reserve(&super::Operation::Restore)?);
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
        .apply_fixture(ConfigurationChange::CreateDevices(vec![NewDevice {
            channel_id,
            device_name: format!("device-{channel_id}"),
            device_type: "fixture".into(),
            driver_config: Some(serde_json::json!({"address": 7})),
        }]))
        .await?;
    let device_id = DeviceRow::all(&fixture.db)
        .await?
        .into_iter()
        .find(|row| row.channel_id == channel_id)
        .ok_or("bound device missing")?
        .id;
    let capacity = &fixture.coordinator.control_capacity;
    let receiving = Shared::try_new(&fixture.coordinator.original, || {
        DataLease::from(ByteLease::new(fixture.coordinator.original.clone()))
    })?;
    fixture
        .authorities
        .propose_route(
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
            &receiving,
        )
        .await?;
    fixture
        .authorities
        .verify_route(
            device_id,
            1,
            engineering_verification(),
            capacity,
            &receiving,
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
    let receiving = Shared::try_new(&fixture.coordinator.original, || {
        DataLease::from(ByteLease::new(fixture.coordinator.original.clone()))
    })?;
    fixture
        .authorities
        .create(
            id,
            "physical fixture".into(),
            "engineer:fixture",
            &fixture.coordinator.control_capacity,
            &receiving,
        )
        .await?;
    fixture
        .authorities
        .verify(
            id,
            1,
            engineering_verification(),
            &fixture.coordinator.control_capacity,
            &receiving,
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
    let receiving = Shared::try_new(&fixture.coordinator.original, || {
        DataLease::from(ByteLease::new(fixture.coordinator.original.clone()))
    })?;
    fixture
        .operations
        .register(
            &ControlRegistration {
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
            &receiving,
        )
        .await?;
    fixture
        .operations
        .record_dispatch(
            id,
            ControlOperationState::Registered,
            None,
            ControlSendPhase::Operate,
            None,
            &receiving,
        )
        .await?;
    fixture
        .operations
        .record_transition(
            id,
            ControlOperationState::Dispatching,
            Some(ControlSendPhase::Operate),
            ControlTransition {
                state: ControlOperationState::Indeterminate,
                reason: "Termination lost after sending".into(),
                evidence: Some(serde_json::json!({"association": 1})),
            },
            &receiving,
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
        .create_channel_fixture(new_channel("alias", serde_json::json!({})))
        .await?;
    let alias = *fixture
        .channel_ids()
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
            fixture.coordinator.apply_fixture(change).await,
            Err(NGError::ConfigurationConflict(_))
        ));
        assert_eq!(
            fixture.state(alias).await?.desired_revision_value()?,
            revision
        );
        assert!(fixture
            .authorities
            .retained_route(second, &fixture.receiving)
            .await?
            .is_some());
    }
    fixture.coordinator.reactivate(alias, revision).await?;
    assert_eq!(
        fixture.state(alias).await?.state,
        ConfigurationState::Active
    );
    let (_, repository) = fixture
        .installed
        .as_ref()
        .ok_or("missing original installation")?;
    let original = fixture.receiving.budget();
    let read = Shared::try_new(original, || {
        DataLease::from(ByteLease::new(original.clone()))
    })?;
    let (operation, _) = repository
        .control_history()
        .read_snapshot(operation_id, &read)
        .await?
        .ok_or("operation")?;
    assert_eq!(operation.state, ControlOperationState::Indeterminate);
    assert!(fixture
        .db
        .query_one_raw(Statement::from_sql_and_values(
            DatabaseBackend::Sqlite,
            "SELECT 1 FROM control_operation_occupancy WHERE authority_id=? LIMIT 1",
            [authority.to_string().into()],
        ))
        .await?
        .is_some());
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
        .apply_fixture(update_channel(1, "renamed", serde_json::json!({})))
        .await?;
    let route = fixture
        .authorities
        .retained_route(device_id, &fixture.receiving)
        .await?
        .ok_or("route")?;
    assert_eq!(route.state, ControlVerificationState::Verified);
    assert_eq!(route.revision, 2);
    let events = fixture.authority_events(authority).await?.len();
    assert!(matches!(
        fixture
            .coordinator
            .apply_fixture(update_channel(
                1,
                "invalid",
                serde_json::json!({"invalid": true})
            ))
            .await,
        Err(NGError::ConfigurationError(_))
    ));
    assert_eq!(fixture.authority_events(authority).await?.len(), events);
    assert_eq!(
        fixture
            .authorities
            .retained_route(device_id, &fixture.receiving)
            .await?
            .ok_or("route")?
            .revision,
        2
    );
    fixture
        .coordinator
        .apply_fixture(update_channel(
            1,
            "changed-route",
            serde_json::json!({"address": "new"}),
        ))
        .await?;
    let changed = fixture
        .authorities
        .retained_route(device_id, &fixture.receiving)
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
    assert_eq!(fixture.authority_events(authority).await?.len(), events + 1);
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
        .create_channel_fixture(new_channel("destination", serde_json::json!({})))
        .await?;
    let other = *fixture
        .channel_ids()
        .await?
        .iter()
        .find(|id| **id != 1)
        .ok_or("other")?;
    fixture
        .coordinator
        .apply_fixture(ConfigurationChange::UpdateDevices(vec![UpdateDevice {
            id: device_id,
            channel_id: other,
            device_name: "moved".into(),
            device_type: "fixture".into(),
            driver_config: Some(Some(serde_json::json!({"address": 7}))),
        }]))
        .await?;
    assert!(fixture
        .authorities
        .retained_route(device_id, &fixture.receiving)
        .await?
        .is_none());
    assert_eq!(
        DeviceRow::read(&fixture.db, device_id)
            .await?
            .ok_or("device")?
            .channel_id,
        other
    );
    let events = fixture.authority_events(authority).await?;
    assert_eq!(events.last().map(String::as_str), Some("routeRemoved"));
    let deletion = crate::request_input_fixture::input(&fixture.coordinator.original, || other)?;
    fixture
        .coordinator
        .delete_channel(deletion)
        .await
        .into_parts()
        .value?;
    assert_eq!(
        fixture.authority_events(authority).await?.len(),
        events.len()
    );
    assert!(fixture
        .db
        .query_one_raw(Statement::from_sql_and_values(
            DatabaseBackend::Sqlite,
            "SELECT 1 FROM control_authority WHERE authority_id=?",
            [authority.to_string().into()],
        ))
        .await?
        .is_some());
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
            .apply_fixture(update_channel(1, "after-readers", serde_json::json!({})))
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
    fixture.db.execute_raw(Statement::from_string(DatabaseBackend::Sqlite,
        "CREATE TRIGGER fail_engineering_audit BEFORE INSERT ON control_authority_event BEGIN SELECT RAISE(ABORT,'fixture audit storage failure'); END")).await?;
    assert!(fixture
        .coordinator
        .apply_fixture(ConfigurationChange::DeleteDevices(vec![device_id]))
        .await
        .is_err());
    assert!(DeviceRow::read(&fixture.db, device_id).await?.is_some());
    assert_eq!(
        fixture
            .authorities
            .retained_route(device_id, &fixture.receiving)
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

#[path = "../configuration_capability.rs"]
mod capability_tests;

#[tokio::test]
async fn material_rejection_preserves_desired_topology_before_sql_commit(
) -> Result<(), Box<dyn std::error::Error>> {
    let fixture = Fixture::new(Southward::default()).await?;
    let before = fixture.state(1).await?;
    let channel = ChannelRow::read(&fixture.db, 1).await?;
    let result = fixture
        .coordinator
        .apply_fixture(update_channel(
            1,
            "invalid-material",
            serde_json::json!({"material": true, "materialInvalid": true}),
        ))
        .await;
    assert!(
        matches!(result, Err(NGError::Material(ng_gateway_domain::error::material::MaterialError::Invalid(message))) if message.contains("material rejected"))
    );
    assert_eq!(fixture.state(1).await?, before);
    assert_eq!(ChannelRow::read(&fixture.db, 1).await?, channel);
    assert_eq!(fixture.controls.created.load(Ordering::Acquire), 0);
    assert_eq!(fixture.material_quota().compilations.available.0, 4);
    fixture.coordinator.shutdown().await?;
    fixture
        .coordinator
        .runtime
        .shutdown(tokio::time::Instant::now() + std::time::Duration::from_secs(10))
        .await?;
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
    let bytes = fixture.material_quota().bytes.available.0;
    let coordinator = Arc::clone(&fixture.coordinator);
    let request = tokio::spawn(async move {
        coordinator
            .apply_fixture(update_channel(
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
    assert_eq!(fixture.material_quota().compilations.available.0, 3);
    assert_eq!(fixture.material_quota().bytes.available.0, bytes - 256);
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
    assert_eq!(fixture.material_quota().compilations.available.0, 4);
    fixture
        .coordinator
        .runtime
        .shutdown(tokio::time::Instant::now() + std::time::Duration::from_secs(10))
        .await?;
    assert_eq!(fixture.material_quota().bytes.available.0, bytes);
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
            .apply_fixture(update_channel(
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
    assert_eq!(fixture.material_quota().compilations.available.0, 3);
    fixture.controls.material_release.notify_one();
    shutdown.await??;
    assert!(request.await?.is_err());
    assert_eq!(fixture.state(1).await?.desired_revision_value()?, 1);
    assert_eq!(fixture.material_quota().compilations.available.0, 4);
    fixture
        .coordinator
        .runtime
        .shutdown(tokio::time::Instant::now() + std::time::Duration::from_secs(10))
        .await?;
    Ok(())
}

#[tokio::test]
async fn compiled_resource_byte_admission_is_retained_and_never_evicts_an_owner(
) -> Result<(), Box<dyn std::error::Error>> {
    let settings: Southward =
        serde_json::from_value(serde_json::json!({"material_max_bytes":1024}))?;
    let fixture = Fixture::new(settings).await?;
    let mut channel = ChannelRow::read(&fixture.db, 1).await?.ok_or("channel")?;
    channel.driver_config = serde_json::json!({"material":true});
    let mut retained = Vec::new();
    for _ in 0..4 {
        retained.push(
            fixture
                .coordinator
                .runtime
                .prepare_channel_materials(
                    material_fixture(&channel),
                    Instant::now() + Duration::from_secs(5),
                    CancellationToken::new(),
                )
                .await?,
        );
    }
    assert_eq!(fixture.material_quota().bytes.available.0, 0);
    assert!(matches!(
        fixture
            .coordinator
            .runtime
            .prepare_channel_materials(
                material_fixture(&channel),
                Instant::now() + Duration::from_secs(5),
                CancellationToken::new()
            )
            .await,
        Err(NGError::Material(
            ng_gateway_domain::error::material::MaterialError::Capacity(_)
        ))
    ));
    assert_eq!(fixture.controls.material_calls.load(Ordering::Acquire), 4);
    assert_eq!(fixture.material_quota().refused_bytes.0, 1);
    retained.pop();
    let next = fixture
        .coordinator
        .runtime
        .prepare_channel_materials(
            material_fixture(&channel),
            Instant::now() + Duration::from_secs(5),
            CancellationToken::new(),
        )
        .await?;
    assert!(next.is_some());
    drop(next);
    drop(retained);
    assert_eq!(fixture.material_quota().bytes.available.0, 1024);
    fixture.coordinator.shutdown().await?;
    fixture
        .coordinator
        .runtime
        .shutdown(tokio::time::Instant::now() + std::time::Duration::from_secs(10))
        .await?;
    Ok(())
}

#[tokio::test]
async fn startup_material_failure_is_durable_without_advancing_the_desired_revision(
) -> Result<(), Box<dyn std::error::Error>> {
    let fixture = Fixture::new(Southward::default()).await?;
    let changed = fixture
        .db
        .execute_raw(statement(
            "UPDATE channel SET driver_config=? WHERE id=1",
            [serde_json::json!({"material":true,"materialInvalid":true}).into()],
        ))
        .await?;
    assert_eq!(changed.rows_affected(), 1);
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
    fixture
        .coordinator
        .runtime
        .shutdown(tokio::time::Instant::now() + std::time::Duration::from_secs(10))
        .await?;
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
    let mut channel = ChannelRow::read(&fixture.db, 1).await?.ok_or("channel")?;
    channel.driver_config = serde_json::json!({"material":true});
    let mut workers = JoinSet::new();
    for _ in 0..4 {
        let runtime = Arc::clone(&fixture.coordinator.runtime);
        let channel = channel.clone();
        workers.spawn(async move {
            runtime
                .prepare_channel_materials(
                    material_fixture(&channel),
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
                material_fixture(&channel),
                Instant::now() + Duration::from_secs(5),
                CancellationToken::new()
            )
            .await,
        Err(NGError::Material(
            ng_gateway_domain::error::material::MaterialError::Capacity(_)
        ))
    ));
    assert_eq!(fixture.controls.material_calls.load(Ordering::Acquire), 4);
    let saturated = fixture.material_quota();
    assert_eq!(saturated.compilations.used.0, 4);
    assert_eq!(saturated.compilations.peak.0, 4);
    assert_eq!(saturated.refused_compilation.0, 1);

    fixture
        .controls
        .material_pause
        .store(false, Ordering::Release);
    fixture.controls.material_release.notify_waiters();
    while let Some(result) = workers.join_next().await {
        assert!(result??.is_some());
    }
    assert_eq!(fixture.material_quota().compilations.available.0, 4);
    fixture.coordinator.shutdown().await?;
    fixture
        .coordinator
        .runtime
        .shutdown(tokio::time::Instant::now() + std::time::Duration::from_secs(10))
        .await?;
    Ok(())
}

#[tokio::test]
async fn material_staging_is_returned_only_after_compile_and_retained_bytes_follow_last_owner(
) -> Result<(), Box<dyn std::error::Error>> {
    let settings: Southward =
        serde_json::from_value(serde_json::json!({"material_max_bytes":1024}))?;
    let fixture = Fixture::new(settings).await?;
    let mut channel = ChannelRow::read(&fixture.db, 1).await?.ok_or("channel")?;
    channel.driver_config = serde_json::json!({"material":true,"staging":true});
    let prepared = fixture
        .coordinator
        .runtime
        .prepare_channel_materials(
            material_fixture(&channel),
            Instant::now() + Duration::from_secs(5),
            CancellationToken::new(),
        )
        .await?
        .ok_or("prepared resource")?;
    assert_eq!(fixture.material_quota().bytes.available.0, 768);
    let charged = fixture.material_quota();
    assert_eq!(charged.bytes.used.0, 256);
    assert_eq!(charged.bytes.peak.0, 512);
    let retained = prepared.clone();
    drop(prepared);
    assert_eq!(fixture.material_quota().bytes.available.0, 768);
    drop(retained);
    assert_eq!(fixture.material_quota().bytes.used.0, 0);
    assert_eq!(fixture.material_quota().bytes.peak.0, 512);
    assert_eq!(fixture.material_quota().bytes.available.0, 1024);
    fixture.coordinator.shutdown().await?;
    fixture
        .coordinator
        .runtime
        .shutdown(tokio::time::Instant::now() + std::time::Duration::from_secs(10))
        .await?;
    Ok(())
}

/// Runtime gauges follow committed topology and fenced connection transitions, including retirement.
#[tokio::test]
async fn dynamic_topology_metrics_follow_activation_connection_and_removal(
) -> Result<(), Box<dyn std::error::Error>> {
    let fixture = Fixture::new(Southward::default()).await?;
    fixture.controls.engineering.store(true, Ordering::Release);
    assert_eq!(fixture.topology_counts().await, [0, 0, 0, 0, 0]);
    fixture.coordinator.reactivate(1, 1).await?;
    assert_eq!(
        fixture.topology_counts().await,
        [1, 1, 0, 0, 0],
        "an installed live channel must not retain the empty startup totals"
    );
    fixture
        .coordinator
        .apply_fixture(ConfigurationChange::CreateDevices(vec![NewDevice {
            channel_id: 1,
            device_name: "metrics-device".into(),
            device_type: "fixture".into(),
            driver_config: None,
        }]))
        .await?;
    let device = DeviceRow::first(&fixture.db)
        .await?
        .ok_or("missing metrics device")?;
    assert_eq!(fixture.topology_counts().await, [1, 1, 1, 1, 0]);
    let point: NewPoint = serde_json::from_value(serde_json::json!({
        "deviceId": device.id, "name": "metrics-point", "key": "metrics_value",
        "type": 1, "dataType": 3, "accessMode": 2,
        "unit": null, "minValue": null, "maxValue": null,
        "transformDataType": 10, "transformScale": 0.5,
        "transformOffset": null, "transformNegate": false, "driverConfig": {}
    }))?;
    fixture
        .coordinator
        .apply_fixture(ConfigurationChange::CreatePoints(vec![point]))
        .await?;
    let points = fixture.coordinator.runtime.get_device_points(device.id);
    let point_id = points.first().ok_or("missing metrics point")?.id();
    assert_eq!(fixture.topology_counts().await, [1, 1, 1, 1, 1]);
    let driver = fixture
        .coordinator
        .runtime
        .get_channel(1)
        .map(|channel| channel.driver.clone())
        .ok_or("missing metrics channel")?;
    driver.stop().await?;
    assert_eq!(fixture.topology_counts().await, [1, 0, 1, 0, 1]);
    driver.start().await?;
    assert_eq!(fixture.topology_counts().await, [1, 1, 1, 1, 1]);
    driver.start().await?;
    assert_eq!(fixture.topology_counts().await, [1, 1, 1, 1, 1]);
    assert!(matches!(
        fixture
            .coordinator
            .apply_fixture(update_channel(
                1,
                "invalid-metrics",
                serde_json::json!({"invalid": true})
            ))
            .await,
        Err(NGError::ConfigurationError(_))
    ));
    assert_eq!(fixture.topology_counts().await, [1, 1, 1, 1, 1]);
    fixture
        .coordinator
        .apply_fixture(ConfigurationChange::DeletePoints(vec![point_id]))
        .await?;
    assert_eq!(fixture.topology_counts().await, [1, 1, 1, 1, 0]);
    // An old driver's late phase cannot decrement the replacement generation's counters.
    driver.stop().await?;
    assert_eq!(fixture.topology_counts().await, [1, 1, 1, 1, 0]);
    fixture
        .coordinator
        .apply_fixture(ConfigurationChange::DeleteDevices(vec![device.id]))
        .await?;
    assert_eq!(fixture.topology_counts().await, [1, 1, 0, 0, 0]);
    fixture
        .coordinator
        .apply_fixture(ConfigurationChange::DeleteChannel(1))
        .await?;
    assert_eq!(fixture.topology_counts().await, [0, 0, 0, 0, 0]);
    fixture.coordinator.shutdown().await?;
    fixture
        .coordinator
        .runtime
        .shutdown(tokio::time::Instant::now() + std::time::Duration::from_secs(10))
        .await?;
    assert_eq!(fixture.topology_counts().await, [0, 0, 0, 0, 0]);
    Ok(())
}

impl ConfigurationCoordinator {
    /// The real accepted coordinator task receives an explicit test origin and receipt.
    pub(crate) async fn apply_fixture(
        self: &Arc<Self>,
        change: ConfigurationChange,
    ) -> NGResult<()> {
        let input = crate::request_input_fixture::input(&self.original, || change)
            .map_err(|_| overloaded())?;
        self.apply(input).await.into_parts().value
    }
    async fn create_channel_fixture(self: &Arc<Self>, channel: NewChannel) -> NGResult<()> {
        let input = crate::request_input_fixture::input(&self.original, || channel)
            .map_err(|_| overloaded())?;
        self.create_channel(input).await.into_parts().value
    }
    async fn change_channel_status_fixture(
        self: &Arc<Self>,
        id: i32,
        status: Status,
    ) -> NGResult<()> {
        self.apply_fixture(ConfigurationChange::SetChannelStatus(ChangeChannelStatus {
            id,
            status,
        }))
        .await
    }
}

impl ConfigurationCoordinator {
    /// Bind an actual publication worker to this fixture's canonical original domain.
    pub(crate) async fn publish_fixture(
        self: &Arc<Self>,
        proposal: PreparedPublication,
    ) -> NGResult<PublicationReceipt> {
        let input = crate::request_input_fixture::input(&self.original, || proposal)
            .map_err(|_| overloaded())?;
        self.publish(input).await.into_parts().value
    }
}

#[tokio::test]
async fn startup_and_manual_recovery_wait_for_existing_sqlite_writer_before_reading_snapshot(
) -> Result<(), Box<dyn std::error::Error>> {
    for startup in [true, false] {
        let directory = tempfile::TempDir::new()?;
        let path = directory.path().join("recovery.db");
        let config = Sqlite {
            path: path
                .to_str()
                .ok_or("recovery database path is not UTF-8")?
                .into(),
            max_connections: 4,
            ..Sqlite::default()
        };
        let storage = ByteBudget::try_new(64 * 1024 * 1024)?;
        let (repository, db) =
            InstalledSqlite::open_with_pool(&config, storage, [0x41; 32].into()).await?;
        let fixture = Fixture::with_repository(
            Southward::default(),
            &repository,
            db,
            (&EngineeringSettings::default()).into(),
            None,
        )
        .await?;
        let writer = fixture.db.begin().await?;
        writer
            .execute_raw(Statement::from_string(
                DatabaseBackend::Sqlite,
                "UPDATE channel SET name = name WHERE id = 1",
            ))
            .await?;
        let coordinator = Arc::clone(&fixture.coordinator);
        let mut recovery = tokio::spawn(async move {
            if startup {
                coordinator.restore().await
            } else {
                coordinator.reactivate(1, 1).await
            }
        });
        let early = timeout(Duration::from_millis(100), &mut recovery).await;
        writer.commit().await?;
        match early {
            Err(_) => timeout(Duration::from_secs(5), recovery).await???,
            Ok(result) => {
                result??;
                return Err("recovery completed before the competing writer released".into());
            }
        }
        timeout(Duration::from_secs(5), async {
            loop {
                let state = fixture.state(1).await?;
                if state.state == ConfigurationState::Active {
                    assert_eq!(state.desired_revision, 1);
                    return Ok::<_, Box<dyn std::error::Error>>(());
                }
                if state.state == ConfigurationState::Failed {
                    return Err(format!("recovery failed: {state:?}").into());
                }
                tokio::task::yield_now().await;
            }
        })
        .await??;
        fixture.coordinator.shutdown().await?;
        fixture.db.clone().close().await?;
    }
    Ok(())
}
