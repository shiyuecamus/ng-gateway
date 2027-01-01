use super::*;
use crate::{
    auth::tests,
    configuration::{
        commissioning::{Approved, ApprovedEdit},
        publication::PreparedPublication,
        Operation,
    },
    request_input_fixture,
    southward::{
        index::RuntimeIndex, ingress::tests::Fixture as IngressFixture,
        loader::SouthwardRegistration,
    },
};
use ::bytes::Bytes;
use ::chrono::{Duration as ChronoDuration, Utc};
use ::tempfile::TempDir;
use async_trait::async_trait;
use dashmap::{try_result::TryResult, DashMap};
use ng_gateway_common::metrics::NGMetricsHub;
use ng_gateway_domain::{
    authentication::{AuthenticatedPrincipal, AuthorizationDecision, SessionProof},
    domain::{
        channel::{ChangeChannelStatus, NewChannel, UpdateChannel},
        commissioning::{
            iec61850::WorksheetOrigin,
            limits::CommissioningSettings,
            publication::{self, Confirmation, ReviewDigest},
            Authority, NewDraft,
        },
        configuration::{
            edit::{Activation, Basis},
            ConfigurationState, ConfigurationView,
        },
        control::{
            access::{ControlObject, Grant},
            feedback::Dispatch,
            ControlRegistration, ControlRouteProposal, ControlTransition, ControlVerification,
            ControlVerificationState,
        },
        device::{ChangeDeviceStatus, NewDevice, UpdateDevice},
        driver::DriverArtifactIdentity,
        engineering_publication::{PublicationReceipt, PublicationTarget},
        import::ImportedDevicePoints,
        point::{NewPoint, UpdatePoint},
        resource_quota::southward_materials::SouthwardMaterialQuotaSnapshot,
    },
    enums::common::{
        AccessMode as StoredAccessMode, CollectionType as StoredCollectionType,
        DataPointType as StoredDataPointType, OsArch, OsType, ReportType as StoredReportType,
        Status,
    },
    error::{
        auth::AuthError,
        engineering::EngineeringError,
        material::MaterialError,
        storage::{StorageError, WriterError},
        NGError as ErrorNGError,
    },
    ports::{
        channel_activation::{ActivationProgress, ActivationWriteError, Grants},
        control_binding::ControlAuthorityStore,
        topology::ChannelInput,
    },
    settings::{Collector, ControlSettings, EngineeringSettings, Sqlite},
    SouthwardManager,
};
use ng_gateway_models::{
    collection::{CollectionPlanCacheKey, SessionCapabilities},
    commissioning::Protocol,
    control::{
        binding::{ControlBinding, ControlFootprint, PhysicalAuthorityId},
        method::ActionTarget,
        phase::ControlSendPhase,
        state::ControlOperationState,
    },
    identity::{ConfigurationRevision, OperationId},
    sample::FeedbackBasis,
    value::{data_type::DataType, range::NumericBound, NGValue},
};
use ng_gateway_repository::{
    control_operation::SqliteControlOperations, installation::SqliteRepository,
};
use ng_gateway_runtime::{
    admission::{ByteBudget as AdmissionByteBudget, ByteLease, DataLease},
    allocation::{Buffer, Shared},
};
use ng_gateway_sdk::{
    admission::ByteBudget as SdkByteBudget,
    allocation::{PreparedShared, Shared as AllocationShared},
    capability::{Context as CapabilityContext, Definition, Reply},
    collection::{
        compiled::CompiledProtocolPlan, output::CollectionOutput, plan::CollectionPlan,
        CollectionContext, CollectionOutcome,
    },
    control::{ControlBindingRequest, ControlContext, ControlOutcome},
    engineering::{self as ng_gateway_sdk_engineering, AssetDigest, Originals, ReadContext},
    error::{DriverError, DriverResult},
    ingress::{IngressError, IngressGeneration, SampleIngress},
    revocation, sdk,
    southward::{
        model::{
            ActionModel, ChannelModel, ConnectionPolicy, DeviceModel, PointModel,
            SouthwardInitContext,
        },
        preparation::{Context, Prepared, Resources},
        types::{AccessMode, CollectionType, DataPointType, ReportType, Status as TypesStatus},
        CollectItem, Driver, DriverConfig, DriverFactory, RuntimeAction, RuntimeChannel,
        RuntimeDelta, RuntimeDevice, RuntimeParameter, RuntimePoint,
    },
    supervision::{
        observer::{Observer, SouthwardObserverLabels},
        state::{ConnectionState, Phase},
    },
    transform::Transform,
};
use ng_gateway_test_support::{
    sqlite::{self, startup_context, InstalledSqlite},
    sqlite_rows::{statement, ChannelRow, ConfigurationRow, DeviceRow, PointRow},
};
use sea_orm::{
    ConnectionTrait, DatabaseBackend, DatabaseConnection, DbErr, Statement, TransactionTrait,
};
use serde_json::{Error as JsonError, Value};
use sha2::{Digest, Sha256};
use std::{
    error::Error as StdError,
    future::{pending, poll_fn, Future},
    pin::pin,
    sync::{atomic::AtomicUsize, Mutex, Weak},
    task::Poll,
    time::{Duration as TimeDuration, Instant},
};
use tokio::{
    runtime::{Builder, Handle},
    sync::{broadcast::error::TryRecvError, watch, Notify, Semaphore},
    task::{self, JoinSet},
    time::{self, Instant as TimeInstant},
};
use uuid::Uuid;
use watch::{Receiver, Sender};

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
    fn status(&self) -> TypesStatus {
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
    fn status(&self) -> TypesStatus {
        self.model.status
    }
}

/// Exact nested immutable source, retained weakly by the fault-injection factory.
#[derive(Clone)]
struct MaterialOriginal {
    owner: Weak<dyn Originals>,
    digest: AssetDigest,
}

#[derive(Default)]
struct Controls {
    created: AtomicUsize,
    stopped: AtomicUsize,
    reject_grants: AtomicBool,
    refuse_active_once: AtomicBool,
    lose_active_once: AtomicBool,
    lose_retired_once: AtomicBool,
    refuse_publication_blocked: AtomicBool,
    pause_active_after_commit: AtomicBool,
    active_committed: Notify,
    resume_confirmation: Notify,
    deny_progress: AtomicBool,
    active_writes: AtomicUsize,
    grant_reads: AtomicUsize,
    grant_rows: AtomicUsize,
    grant_bytes: AtomicUsize,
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
    verify_invalid: AtomicBool,
    material_verifications: AtomicUsize,
    material_calls: AtomicUsize,
    material_pause: AtomicBool,
    material_entered: Notify,
    material_release: Notify,
    /// A real original read can exercise nested host admission without retaining a service cycle.
    material_original: Mutex<Option<MaterialOriginal>>,
}

/// Faults are injected on either side of the real writer. No in-memory
/// acknowledgement substitutes for a query of the persisted attempt.
struct ActivationFaults {
    store: Arc<dyn ChannelActivationStore>,
    controls: Arc<Controls>,
}

#[async_trait]
impl ChannelActivationStore for ActivationFaults {
    async fn grants(&self, id: i32, revision: u64) -> NGResult<Grants> {
        self.controls.grant_reads.fetch_add(1, Ordering::AcqRel);
        if self.controls.reject_grants.load(Ordering::Acquire) {
            return Err(NGError::ServiceUnavailable);
        }
        let loaded = self.store.grants(id, revision).await?;
        self.controls
            .grant_rows
            .fetch_add(loaded.entries.len(), Ordering::Release);
        self.controls
            .grant_bytes
            .fetch_add(loaded.entries.admitted_bytes(), Ordering::Release);
        Ok(loaded)
    }

    async fn view(&self, id: i32) -> NGResult<Option<ConfigurationView>> {
        self.store.view(id).await
    }

    async fn progress(&self, owner: Attempt) -> NGResult<ActivationProgress> {
        if self.controls.deny_progress.load(Ordering::Acquire) {
            return Err(NGError::ServiceUnavailable);
        }
        self.store.progress(owner).await
    }

    async fn update(
        &self,
        id: i32,
        revision: u64,
        outcome: ActivationUpdate<'_>,
    ) -> Result<Attempt, ActivationWriteError> {
        let active = matches!(outcome, ActivationUpdate::Active(_));
        let retiring = matches!(outcome, ActivationUpdate::Retired(..));
        if matches!(outcome, ActivationUpdate::PublicationBlocked(..))
            && self
                .controls
                .refuse_publication_blocked
                .load(Ordering::Acquire)
        {
            return Err(NGError::ServiceUnavailable.into());
        }
        if active {
            self.controls.active_writes.fetch_add(1, Ordering::AcqRel);
            if self
                .controls
                .refuse_active_once
                .swap(false, Ordering::AcqRel)
            {
                return Err(NGError::ServiceUnavailable.into());
            }
        }
        let proof = self.store.update(id, revision, outcome).await?;
        if retiring
            && self
                .controls
                .lose_retired_once
                .swap(false, Ordering::AcqRel)
        {
            return Err(NGError::ServiceUnavailable.into());
        }
        if active
            && self
                .controls
                .pause_active_after_commit
                .swap(false, Ordering::AcqRel)
        {
            self.controls.active_committed.notify_one();
            self.controls.resume_confirmation.notified().await;
        }
        if active && self.controls.lose_active_once.swap(false, Ordering::AcqRel) {
            return Err(NGError::ServiceUnavailable.into());
        }
        Ok(proof)
    }
}

struct TestMaterials {
    controls: Arc<Controls>,
    policy: Value,
}
#[async_trait]
impl Resources for TestMaterials {
    fn retained_bytes(&self) -> usize {
        256
    }
    fn accepts(&self, channel: &dyn RuntimeChannel) -> bool {
        channel
            .downcast_ref::<TestChannel>()
            .is_some_and(|channel| channel.model.driver_config == self.policy)
    }
    async fn verify(&self, context: Context) -> DriverResult<()> {
        context.check()?;
        self.controls
            .material_verifications
            .fetch_add(1, Ordering::AcqRel);
        if !self.accepts(context.channel.as_ref())
            || self.controls.verify_invalid.load(Ordering::Acquire)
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
        context: Context,
    ) -> DriverResult<Option<Arc<dyn Resources>>> {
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
                    ReadContext {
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

    fn capabilities(&self) -> &'static [Definition] {
        capability_tests::DEFINITIONS
    }
    async fn create_driver(
        &self,
        ctx: SouthwardInitContext,
    ) -> DriverResult<AllocationShared<dyn Driver>> {
        let output_storage = PreparedShared::try_new(&ctx.allocation_budget).map_err(|error| {
            DriverError::ExecutionError(format!("fixture driver output admission refused: {error}"))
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
                DriverError::ExecutionError(format!("driver output initialization failed: {error}"))
            })?
            .map(|value| value as &dyn Driver))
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
    fn convert_runtime_action(&self, action: ActionModel) -> DriverResult<Arc<dyn RuntimeAction>> {
        if self.controls.engineering.load(Ordering::Acquire) && action.inputs.is_empty() {
            return Ok(Arc::new(RetainedAction(action)));
        }
        Err(DriverError::ConfigurationError(
            "fixture does not define actions".into(),
        ))
    }
}

#[derive(Debug)]
struct RetainedAction(ActionModel);
impl RuntimeAction for RetainedAction {
    fn target(&self) -> &ActionTarget {
        &self.0.target
    }
    fn id(&self) -> i32 {
        self.0.id
    }
    fn device_id(&self) -> i32 {
        self.0.device_id
    }
    fn name(&self) -> &str {
        &self.0.name
    }
    fn command(&self) -> &str {
        &self.0.command
    }
    fn input_parameters(&self) -> &[Arc<dyn RuntimeParameter>] {
        &[]
    }
}

struct TestDriver {
    _prepared: Option<Prepared>,
    controls: Arc<Controls>,
    observer: Arc<dyn Observer>,
    state: Sender<Arc<ConnectionState>>,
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
        request: Bytes,
        context: CapabilityContext,
    ) -> DriverResult<Reply> {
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
    fn subscribe_connection_state(&self) -> Receiver<Arc<ConnectionState>> {
        self.state.subscribe()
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
        items: &[CollectItem],
        _: &Arc<CollectionPlan>,
        plan_key: CollectionPlanCacheKey,
        _: &SdkByteBudget,
    ) -> DriverResult<Arc<dyn CompiledProtocolPlan>> {
        let devices = items
            .iter()
            .map(|(device, _)| (device.id(), Arc::from(device.device_name())))
            .collect::<Vec<_>>()
            .into_boxed_slice();
        Ok(Arc::new(ConfigTestCompiledPlan {
            cache_key: plan_key,
            devices,
        }))
    }
    async fn execute_compiled_plan(
        &self,
        plan: &Arc<dyn CompiledProtocolPlan>,
        context: CollectionContext,
    ) -> DriverResult<CollectionOutcome> {
        let compiled = plan
            .downcast_ref::<ConfigTestCompiledPlan>()
            .ok_or_else(|| DriverError::ConfigurationError("unexpected test plan".into()))?;
        let output = CollectionOutput::new(
            &context,
            compiled
                .devices
                .iter()
                .map(|(id, name)| (*id, name.as_ref())),
            0,
        )?;
        context.run(async { Ok(output) }).await?.finish(Utc::now())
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
struct ConfigTestCompiledPlan {
    cache_key: CollectionPlanCacheKey,
    devices: Box<[(i32, Arc<str>)]>,
}

impl CompiledProtocolPlan for ConfigTestCompiledPlan {
    fn cache_key(&self) -> CollectionPlanCacheKey {
        self.cache_key
    }

    fn retained_bytes(&self) -> usize {
        0
    }
}

#[derive(Debug)]
struct TestPoint {
    model: PointModel,
}
impl RuntimePoint for TestPoint {
    fn feedback_basis(&self) -> Option<FeedbackBasis> {
        Some(FeedbackBasis::SourceGood)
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
    fn key(&self) -> &str {
        &self.model.key
    }
    fn r#type(&self) -> DataPointType {
        self.model.r#type
    }
    fn data_type(&self) -> DataType {
        self.model.data_type
    }
    fn access_mode(&self) -> AccessMode {
        self.model.access_mode
    }
    fn unit(&self) -> Option<&str> {
        self.model.unit.as_deref()
    }
    fn min_value(&self) -> Option<NumericBound> {
        self.model.min_value
    }
    fn max_value(&self) -> Option<NumericBound> {
        self.model.max_value
    }
    fn transform(&self) -> &Transform {
        &self.model.transform
    }
}

#[test]
fn mixed_access_topology_publishes_a_stable_readable_snapshot() {
    let index = RuntimeIndex::default();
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
                transform: Transform::default(),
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

#[test]
fn single_target_grants_only_notify_the_changed_point() -> Result<(), Box<dyn StdError>> {
    let budget = AdmissionByteBudget::try_new(AdmissionByteBudget::control_bytes()? + 1024 * 1024)?;
    let source = IngressFixture::delivery_source(&budget)?;
    let index = source.manager.runtime_index();
    let device = Arc::clone(&index.devices.get(&10).ok_or("device")?.config);
    let mut events = index.runtime_delta_tx.subscribe();
    let revision = 1_u64.try_into()?;
    let action = Grant {
        device_id: 10.try_into()?,
        target: ControlObject::Action(42.try_into()?),
        app_id: 2.try_into()?,
        app_revision: 1_i64.try_into()?,
    };
    let point = Grant {
        target: ControlObject::Point(42.try_into()?),
        ..action
    };
    let grants = |items: &[Grant]| -> Result<Grants, Box<dyn StdError>> {
        Ok(Grants::new(
            revision,
            Buffer::try_new(&budget, items.len(), |i| items[i])?,
            budget.clone(),
            items.len(),
        )?)
    };
    for count in [1_000, 100_000] {
        let points = (1..=count)
            .map(|id| {
                Arc::new(TestPoint {
                    model: PointModel {
                        id,
                        device_id: 10,
                        name: id.to_string(),
                        key: id.to_string(),
                        r#type: DataPointType::Telemetry,
                        data_type: DataType::Int32,
                        access_mode: AccessMode::ReadWrite,
                        unit: None,
                        min_value: None,
                        max_value: None,
                        transform: Transform::default(),
                        driver_config: serde_json::json!({}),
                    },
                }) as Arc<dyn RuntimePoint>
            })
            .collect::<Vec<_>>();
        index.upsert_point_entry("channel", &device, &points[41], None);
        index.set_device_points(10, points);
        let guard = index.publication.try_lock()?;
        let first = grants(&[action])?;
        index.publish_grants(1, Some(first));
        let copied = match events.try_recv() {
            Ok(RuntimeDelta::PointsChanged { updated, .. }) => updated.len(),
            Err(TryRecvError::Empty) => 0,
            _ => return Err("unexpected notification".into()),
        };
        assert_eq!(copied, 0);
        assert!(index.authorized(1, revision, action));
        assert!(!index.authorized(1, revision, point));
        index.publish_grants(1, Some(grants(&[point, action])?));
        let RuntimeDelta::PointsChanged { updated, .. } = events.try_recv()? else {
            return Err("missing point update".into());
        };
        assert_eq!(
            updated.iter().map(|item| item.id()).collect::<Vec<_>>(),
            [42]
        );
        assert!(index.authorized(1, revision, point));
        index.publish_grants(1, Some(grants(&[point, action])?));
        assert!(matches!(events.try_recv(), Err(TryRecvError::Empty)));
        index.publish_grants(1, Some(grants(&[action])?));
        let RuntimeDelta::PointsChanged { updated, .. } = events.try_recv()? else {
            return Err("missing point withdrawal".into());
        };
        assert_eq!(
            updated.iter().map(|item| item.id()).collect::<Vec<_>>(),
            [42]
        );
        assert!(!index.authorized(1, revision, point));
        index.publish_grants(1, None);
        drop(guard);
        let RuntimeDelta::PointsChanged { updated, .. } = events.try_recv()? else {
            return Err("missing channel withdrawal".into());
        };
        assert_eq!(updated.len(), count as usize);
        assert!(!index.authorized(1, revision, action));
        assert!(matches!(events.try_recv(), Err(TryRecvError::Empty)));
    }
    Ok(())
}

struct FixtureEditor {
    db: DatabaseConnection,
    coordinator: Arc<ConfigurationCoordinator>,
    authority: Authority,
}

struct Fixture {
    editor: Arc<FixtureEditor>,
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
    async fn new(settings: Southward) -> Result<Self, Box<dyn StdError>> {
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
    ) -> Result<Self, Box<dyn StdError>> {
        db.execute_raw(Statement::from_string(
            DatabaseBackend::Sqlite,
            "PRAGMA foreign_keys=ON",
        ))
        .await?;
        db.execute_raw(Statement::from_sql_and_values(DatabaseBackend::Sqlite,
            "INSERT INTO driver(id,name,driver_type,source,version,boot_contract,sdk_version,os_type,os_arch,size,path,checksum,metadata) VALUES(1,'fixture','fixture',0,'1.0.0',?,?,2,1,1,'/fixture/driver',?,'{}')",
            vec![sdk::SDK_BOOT_CONTRACT.into(), sdk::SDK_VERSION.into(), "b".repeat(64).into()],
        )).await?;
        let channel =
            insert_fixture_channel(&db, new_channel("existing", serde_json::json!({}))).await?;
        ConfigurationRow::seed(&db, channel).await?;
        let metrics = Arc::new(NGMetricsHub::new()?);
        let controls = Arc::new(Controls::default());
        let registry = Arc::new(DashMap::new());
        let allocation_budget = {
            let root = AdmissionByteBudget::control_bytes().expect("test root layout");
            AdmissionByteBudget::try_new(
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
                ErrorNGError::Error(format!("fixture factory admission refused: {error}"))
            })?
            .map(|value| value as &dyn DriverFactory);
        let artifact = DriverArtifactIdentity {
            checksum: "b".repeat(64),
            driver_type: "fixture".into(),
            version: "1.0.0".into(),
            boot_contract: sdk::SDK_BOOT_CONTRACT.into(),
            sdk_version: sdk::SDK_VERSION.into(),
            os_type: OsType::Mac,
            os_arch: OsArch::X86_64,
            size: 1,
        };
        registry.insert(1, SouthwardRegistration::fixture(factory, artifact));
        let settings = Arc::new(settings);
        let runtime = Arc::new(NGSouthwardManager::new(
            registry,
            Arc::clone(&metrics),
            Arc::clone(&settings),
            Arc::new(revocation::Unavailable),
            Arc::new(ng_gateway_sdk_engineering::Unavailable),
            allocation_budget.clone().into(),
            Handle::current(),
        )?);
        let collector = Arc::new(NGCollector::new(
            Collector::default(),
            Arc::clone(&runtime),
            metrics,
            CancellationToken::new(),
            Handle::current(),
        ));
        let coordinator = ConfigurationCoordinator::new(ConfigurationCoordinatorParams {
            activation_store: Arc::new(ActivationFaults {
                store: repository.channel_activation_store(),
                controls: Arc::clone(&controls),
            }),
            restoration: repository.channel_restoration(),
            writer: repository.configuration_writer(),
            publication_store: repository.publication_writer(),
            commissioning: repository
                .commissioning_store(Arc::new(CommissioningSettings::default())),
            runtime,
            collector,
            capabilities: None,
            bus: Arc::new(SouthwardDataBus::default()),
            settings,
            publication_limits,
            engineering,
            control_capacity: ControlCapacity::from(&ControlSettings::default()),
            host_runtime: Handle::current(),
            original: allocation_budget.clone(),
        })?;
        let receiving = Shared::try_new(&coordinator.original, || {
            DataLease::from(ByteLease::new(coordinator.original.clone()))
        })?;
        let authority = tests::configuration_authority(
            repository.authentication_store().as_ref(),
            Status::Enabled,
        )
        .await?;
        let editor = Arc::new(FixtureEditor {
            db: db.clone(),
            coordinator: Arc::clone(&coordinator),
            authority,
        });
        Ok(Self {
            editor,
            receiving,
            db,
            authorities: repository.control_authority(),
            operations: repository.control_operations(),
            coordinator,
            controls,
            installed: None,
        })
    }

    async fn channel_ids(&self) -> Result<BTreeSet<i32>, DbErr> {
        ChannelRow::ids(&self.db).await
    }

    fn material_quota(&self) -> SouthwardMaterialQuotaSnapshot {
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

    async fn create_channel_fixture(&self, channel: NewChannel) -> Result<(), Box<dyn StdError>> {
        self.editor
            .apply_fixture(ConfigurationChange::CreateChannel(Box::new(channel)))
            .await?;
        Ok(())
    }

    async fn state(&self, id: i32) -> Result<ConfigurationRow, Box<dyn StdError>> {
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
) -> Result<i32, Box<dyn StdError>> {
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

fn new_channel(name: &str, config: Value) -> NewChannel {
    NewChannel {
        status: Status::Enabled,
        name: name.into(),
        driver_id: 1,
        collection_type: StoredCollectionType::Report,
        period: None,
        report_type: StoredReportType::Change,
        connection_policy: ConnectionPolicy::default(),
        driver_config: config,
    }
}

mod control_access;
mod large_publication;

#[path = "../configuration_publication.rs"]
mod publication_tests;

#[test]
fn activated_collection_outlives_the_configuration_requests_runtime(
) -> Result<(), Box<dyn StdError>> {
    let host = Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()?;
    let request_runtime = Builder::new_current_thread().enable_all().build()?;
    let fixture = host.block_on(Fixture::new(Southward::default()))?;
    request_runtime.block_on(
        fixture
            .editor
            .apply_fixture(ConfigurationChange::UpdateChannel(Box::new(
                UpdateChannel {
                    id: 1,
                    name: "runtime-owner".into(),
                    retained_driver_fields: vec![],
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
        fixture
            .coordinator
            .runtime
            .shutdown(TimeInstant::now() + TimeDuration::from_secs(10))
            .await
    })?;
    Ok(())
}

fn update_channel(id: i32, name: &str, config: Value) -> ConfigurationChange {
    ConfigurationChange::UpdateChannel(Box::new(UpdateChannel {
        id,
        name: name.into(),
        driver_id: 1,
        collection_type: StoredCollectionType::Report,
        period: None,
        report_type: StoredReportType::Change,
        connection_policy: ConnectionPolicy::default(),
        driver_config: config,
        retained_driver_fields: vec![],
    }))
}

#[tokio::test]
async fn complete_channel_update_clears_polling_period_when_switching_to_reports(
) -> Result<(), Box<dyn StdError>> {
    let fixture = Fixture::new(Southward::default()).await?;
    for (collection_type, period) in [
        (StoredCollectionType::Collection, Some(500)),
        (StoredCollectionType::Report, None),
    ] {
        let request = UpdateChannel {
            id: 1,
            name: "acquisition-switch".into(),
            retained_driver_fields: vec![],
            driver_id: 1,
            collection_type,
            period,
            report_type: StoredReportType::Change,
            connection_policy: ConnectionPolicy::default(),
            driver_config: serde_json::json!({}),
        };
        fixture
            .editor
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
async fn configuration_admission_fence_refuses_a_prepared_input_before_any_persistence(
) -> Result<(), Box<dyn StdError>> {
    let fixture = Fixture::new(Southward::default()).await?;
    fixture.controls.engineering.store(true, Ordering::Release);
    let make = |name: &str| {
        ConfigurationChange::CreateDevices(vec![NewDevice {
            channel_id: 1,
            device_name: name.into(),
            device_type: "fixture".into(),
            driver_config: Some(serde_json::json!({"address": 7})),
        }])
    };
    fixture.editor.apply_fixture(make("before-stop")).await?;
    let count = DeviceRow::all(&fixture.db).await?.len();
    let late = request_input_fixture::input(&fixture.coordinator.original, || make("after-stop"))?;
    assert!(fixture.coordinator.quota_snapshot()?.accepting);
    let late = fixture.editor.prepare(late).await?;
    let lock = fixture.coordinator.tasks.lock().await;
    let mut late = pin!(fixture.coordinator.apply(late));
    poll_fn(|cx| {
        assert!(late.as_mut().poll(cx).is_pending());
        Poll::Ready(())
    })
    .await;
    fixture.coordinator.close_admission();
    assert!(!fixture.coordinator.before_commit_stop.is_cancelled());
    assert!(!fixture.coordinator.quota_snapshot()?.accepting);
    drop(lock);
    let result = late.await.into_parts().value;
    assert!(matches!(result, Err(NGError::InvalidStateError(_))));
    assert_eq!(DeviceRow::all(&fixture.db).await?.len(), count);
    fixture.coordinator.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn topology_updates_commit_nullable_changes_and_keep_device_status(
) -> Result<(), Box<dyn StdError>> {
    let fixture = Fixture::new(Southward::default()).await?;
    fixture.controls.engineering.store(true, Ordering::Release);
    let address = serde_json::json!({"address": 7});
    fixture
        .editor
        .apply_fixture(ConfigurationChange::CreateDevices(vec![NewDevice {
            channel_id: 1,
            device_name: "configuration patch".into(),
            device_type: "fixture".into(),
            driver_config: Some(address.clone()),
        }]))
        .await?;
    let device = DeviceRow::first(&fixture.db).await?.ok_or("device")?;
    fixture
        .editor
        .apply_fixture(ConfigurationChange::SetDeviceStatus(ChangeDeviceStatus {
            id: device.id,
            status: Status::Disabled,
        }))
        .await?;
    fixture
        .editor
        .apply_fixture(ConfigurationChange::CreatePoints(vec![NewPoint {
            device_id: device.id,
            name: "temperature".into(),
            key: "temp".into(),
            r#type: StoredDataPointType::Telemetry,
            data_type: DataType::UInt16,
            access_mode: StoredAccessMode::Read,
            unit: Some("C".into()),
            min_value: Some((0.0_f64).try_into().expect("finite fixture bound")),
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
            .editor
            .apply_fixture(ConfigurationChange::UpdateDevices(vec![UpdateDevice {
                id: device.id,
                channel_id: 1,
                device_name: "updated configuration".into(),
                device_type: "fixture".into(),
                driver_config,
            }]))
            .await?;
        let mut patch = UpdatePoint {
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
        };
        let before = fixture.state(1).await?.desired_revision;
        if patch.unit.is_none() {
            // The original all-omitted point form is valid but has nothing to commit.
            let same = fixture
                .editor
                .apply_fixture(ConfigurationChange::UpdatePoints(vec![patch.clone()]))
                .await;
            assert!(matches!(
                same,
                Err(NGError::Engineering(EngineeringError::Unchanged))
            ));
            assert_eq!(fixture.state(1).await?.desired_revision, before);
        }
        // Exercise a real mutation with omitted, replaced, and explicitly cleared fields.
        patch.name = "temperature sensor".into();
        fixture
            .editor
            .apply_fixture(ConfigurationChange::UpdatePoints(vec![patch]))
            .await?;
        assert_eq!(fixture.state(1).await?.desired_revision, before + 1);
        let device = DeviceRow::read(&fixture.db, device.id)
            .await?
            .ok_or("updated device")?;
        assert_eq!(device.driver_config, expected_config);
        assert_eq!(device.status, Status::Disabled);
        let point = PointRow::read(&fixture.db, stored.id)
            .await?
            .ok_or("updated point")?;
        assert_eq!(point.unit.as_deref(), expected_unit);
        assert_eq!(point.min_value, Some(0.0_f64.try_into()?));
        assert_eq!(point.transform_scale, expected_scale);
    }
    fixture.coordinator.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn strict_validation_rolls_back_desired_and_keeps_old_runtime_live(
) -> Result<(), Box<dyn StdError>> {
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
        .editor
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
) -> Result<(), Box<dyn StdError>> {
    let fixture = Fixture::new(Southward::default()).await?;
    fixture.coordinator.reactivate(1, 1).await?;
    let ingress = fixture
        .coordinator
        .runtime
        .get_channel(1)
        .map(|channel| Arc::clone(&channel.ingress))
        .ok_or("missing runtime")?;
    fixture
        .editor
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
async fn activation_deadline_marks_the_fenced_runtime_failed() -> Result<(), Box<dyn StdError>> {
    let settings = serde_json::from_value(serde_json::json!({ "start_timeout_ms": 50 }))?;
    let fixture = Fixture::new(settings).await?;
    fixture.coordinator.reactivate(1, 1).await?;
    fixture
        .editor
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
    assert!(failure
        .summary
        .contains("general.southward.start_timeout_ms (50 ms)"));
    assert!(!failure.summary.contains("read/write timeout"));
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
async fn failed_start_can_be_corrected_only_after_join_and_explicit_review(
) -> Result<(), Box<dyn StdError>> {
    let settings = serde_json::from_value(serde_json::json!({"start_timeout_ms":50}))?;
    let fixture = Fixture::new(settings).await?;
    let c = &fixture.coordinator;
    c.reactivate(1, 1).await?;
    let initial = Arc::clone(
        &c.runtime
            .get_channel(1)
            .ok_or("missing initial channel")?
            .ingress,
    );
    c.runtime.revoke_channel_ingress(1)?;
    assert!(!initial.shutdown_confirmed()?);
    assert!(matches!(
        initial.installed(1),
        Err(NGError::ConfigurationConflict(_))
    ));
    c.runtime.stop_revoked_channel(1).await?;
    assert!(initial.shutdown_confirmed()?);
    c.reactivate(1, 1).await?;
    fixture
        .editor
        .apply_fixture(update_channel(
            1,
            "offline",
            serde_json::json!({"startStall":true}),
        ))
        .await?;
    assert_eq!(fixture.state(1).await?.state, ConfigurationState::Failed);
    let retired = Arc::clone(
        &c.runtime
            .get_channel(1)
            .ok_or("missing failed generation")?
            .ingress,
    );
    assert!(retired.shutdown_confirmed()?);
    assert!(retired.generation().is_err());
    let reviewed = fixture
        .editor
        .prepare(request_input_fixture::input(&c.original, || {
            update_channel(1, "corrected", serde_json::json!({}))
        })?)
        .await?;
    assert_eq!(
        reviewed.command.approval.review.impact.reconnect_channels,
        vec![1]
    );
    assert_eq!(
        reviewed.command.approval.review.impact.channels[0].activation,
        Activation::Reconnect
    );
    assert_eq!(fixture.state(1).await?.state, ConfigurationState::Failed);
    assert!(retired.generation().is_err());
    c.apply(reviewed).await.into_parts().value?;
    let state = fixture.state(1).await?;
    assert_eq!(state.state, ConfigurationState::Active);
    assert_eq!(state.applied_revision, Some(3));
    assert!(retired.generation().is_err());
    assert!(c
        .runtime
        .get_channel(1)
        .ok_or("new installation")?
        .ingress
        .generation()
        .is_ok());
    c.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn caller_cancellation_after_commit_does_not_cancel_activation_or_hold_database_transaction(
) -> Result<(), Box<dyn StdError>> {
    let fixture = Fixture::new(Southward::default()).await?;
    fixture.coordinator.reactivate(1, 1).await?;
    let coordinator = Arc::clone(&fixture.editor);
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
        .runtime
        .runtime
        .index
        .channel_gate(1)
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
async fn collector_cancellation_cannot_start_an_attempt_while_other_drivers_are_retiring(
) -> Result<(), Box<dyn StdError>> {
    let fixture = Fixture::new(Southward::default()).await?;
    fixture.coordinator.reactivate(1, 1).await?;
    fixture
        .create_channel_fixture(new_channel("retirement", serde_json::json!({})))
        .await?;
    fixture.coordinator.shutdown().await?;
    let runtime = &fixture.coordinator.runtime;
    let ids = runtime.get_channel_ids();
    assert_eq!(ids.len(), 2);
    let mut sources = Vec::new();
    for &id in &ids {
        let channel = runtime.get_channel(id).ok_or("missing live channel")?;
        channel.ingress.generation()?;
        sources.push(Arc::clone(&channel.ingress));
    }
    let prior = fixture.controls.stopped.load(Ordering::Acquire);
    let joining = runtime.begin_retirement(TimeInstant::now() + TimeDuration::from_secs(10));
    // The next physical connect must obtain a generation. No driver joins
    // are polled yet, exactly the interval in which collection is cancelled.
    for source in &sources {
        assert!(matches!(
            source.generation(),
            Err(IngressError::ObsoleteGeneration)
        ));
        assert!(!source.shutdown_confirmed()?);
    }
    assert_eq!(fixture.controls.stopped.load(Ordering::Acquire), prior);
    joining.await?;
    assert_eq!(fixture.controls.stopped.load(Ordering::Acquire), prior + 2);
    for source in &sources {
        assert!(source.shutdown_confirmed()?);
    }
    assert_eq!(runtime.get_channel_ids().len(), 2);
    runtime.release_quiescent_channels()?;
    assert!(runtime.get_channel_ids().is_empty());
    Ok(())
}

#[tokio::test]
async fn distinct_live_channel_deletions_retire_the_original_operation_owners(
) -> Result<(), Box<dyn StdError>> {
    let fixture = Fixture::new(Southward::default()).await?;
    let index = fixture.coordinator.runtime.runtime_index();
    let mut history = Vec::new();
    let mut admitted = BTreeSet::new();
    for cycle in 0..3 {
        let original = fixture.channel_ids().await?;
        for n in 0..8 {
            let name = format!("temporary-{cycle}-{n}");
            fixture
                .create_channel_fixture(new_channel(&name, serde_json::json!({})))
                .await?;
        }
        let current = fixture.channel_ids().await?;
        let ids = current.difference(&original).copied().collect::<Vec<_>>();
        assert_eq!(ids.len(), 8);
        let mut owners = Vec::new();
        for id in ids {
            admitted.insert(id);
            let permit = index.channel_gate(id);
            let weak = Arc::downgrade(&permit);
            drop(permit);
            assert!(
                weak.strong_count() > 0,
                "installed owner has no operation gate"
            );
            fixture
                .editor
                .apply_fixture(ConfigurationChange::DeleteChannel(id))
                .await?;
            assert!(fixture.coordinator.runtime.get_channel(id).is_none());
            owners.push(weak);
        }
        assert_eq!(fixture.channel_ids().await?, original);
        history.push(owners.iter().filter(|weak| weak.strong_count() > 0).count());
    }
    fixture.coordinator.shutdown().await?;
    assert_eq!(
        history,
        [0; 3],
        "retained deleted owners for {} distinct channels",
        admitted.len()
    );
    Ok(())
}

#[tokio::test]
async fn create_disable_and_delete_use_the_same_fenced_workflow() -> Result<(), Box<dyn StdError>> {
    let fixture = Fixture::new(Southward::default()).await?;
    fixture
        .create_channel_fixture(new_channel("created", serde_json::json!({})))
        .await?;
    let ids = fixture.channel_ids().await?;
    let id = *ids
        .iter()
        .find(|id| **id != 1)
        .ok_or("created channel missing")?;
    assert_eq!(fixture.state(id).await?.state, ConfigurationState::Active);
    fixture
        .editor
        .change_channel_status_fixture(id, Status::Disabled)
        .await?;
    let state = fixture.state(id).await?;
    assert_eq!(state.desired_revision, 2);
    assert_eq!(state.applied_revision, Some(2));
    assert_eq!(state.state, ConfigurationState::Disabled);
    fixture
        .editor
        .apply_fixture(ConfigurationChange::DeleteChannel(id))
        .await?;
    assert!(ConfigurationRow::read(&fixture.db, id).await?.is_none());
    assert!(fixture.coordinator.runtime.get_channel(id).is_none());
    fixture.coordinator.shutdown().await?;
    Ok(())
}

/// Observe the actual gap between removing the device and retiring its name.
/// The hook runs synchronously in the old model's device_name callback.
#[derive(Debug)]
struct RemovingDevice {
    original: Arc<dyn RuntimeDevice>,
    index: Weak<RuntimeIndex>,
    attempts: AtomicUsize,
    unavailable: AtomicUsize,
}

impl RuntimeDevice for RemovingDevice {
    fn id(&self) -> i32 {
        self.original.id()
    }
    fn channel_id(&self) -> i32 {
        self.original.channel_id()
    }
    fn device_name(&self) -> &str {
        let name = self.original.device_name();
        if let Some(index) = self.index.upgrade() {
            if matches!(index.devices.try_get(&self.id()), TryResult::Absent) {
                for id in [None, self.id().try_into().ok()] {
                    self.attempts.fetch_add(1, Ordering::Relaxed);
                    if matches!(
                        index.resolve_device_identity(id, Some(name)),
                        Err(NGError::ServiceUnavailable)
                    ) {
                        self.unavailable.fetch_add(1, Ordering::Relaxed);
                    }
                }
            }
        }
        name
    }
    fn device_type(&self) -> &str {
        self.original.device_type()
    }
    fn status(&self) -> TypesStatus {
        self.original.status()
    }
}

#[tokio::test]
async fn moved_device_changes_both_channel_revisions_without_partial_index_ownership(
) -> Result<(), Box<dyn StdError>> {
    let fixture = Fixture::new(Southward::default()).await?;
    fixture.coordinator.reactivate(1, 1).await?;
    fixture
        .create_channel_fixture(new_channel("other", serde_json::json!({})))
        .await?;
    let other = *fixture
        .channel_ids()
        .await?
        .iter()
        .find(|id| **id != 1)
        .ok_or("other channel")?;
    fixture
        .editor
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
    let index = fixture.coordinator.runtime.runtime_index();
    let probe = {
        let mut installed = index.devices.get_mut(&device.id).ok_or("old device")?;
        let probe = Arc::new(RemovingDevice {
            original: Arc::clone(&installed.config),
            index: Arc::downgrade(&index),
            attempts: AtomicUsize::new(0),
            unavailable: AtomicUsize::new(0),
        });
        installed.config = Arc::clone(&probe) as Arc<dyn RuntimeDevice>;
        probe
    };
    fixture
        .editor
        .apply_fixture(ConfigurationChange::UpdateDevices(vec![UpdateDevice {
            id: device.id,
            channel_id: other,
            device_name: device.device_name,
            device_type: device.device_type,
            driver_config: None,
        }]))
        .await?;
    assert_eq!(fixture.state(1).await?.desired_revision, old_revision + 1);
    let (selected, installed) = index.resolve_device_identity(None, Some("moving"))?;
    assert_eq!(installed.channel_id(), other);
    assert_eq!(i32::from(selected), device.id);
    let attempts = probe.attempts.load(Ordering::Relaxed);
    assert!(attempts >= 2);
    assert_eq!(probe.unavailable.load(Ordering::Relaxed), attempts);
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
) -> Result<(), Box<dyn StdError>> {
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
    let startup = startup_context(fixture.receiving.budget())?;
    timeout(Duration::from_secs(1), fixture.coordinator.restore(startup)).await??;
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
                return Ok::<_, Box<dyn StdError>>(());
            }
            task::yield_now().await;
        }
    })
    .await??;
    assert_eq!(fixture.state(1).await?.state, ConfigurationState::Failed);
    assert_eq!(fixture.state(1).await?.desired_revision, 1);
    fixture.coordinator.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn retries_only_confirmation_before_commit_and_reads_back_a_lost_active_receipt(
) -> Result<(), Box<dyn StdError>> {
    let fixture = Fixture::new(Southward::default()).await?;
    fixture
        .controls
        .refuse_active_once
        .store(true, Ordering::Release);
    fixture
        .controls
        .lose_active_once
        .store(true, Ordering::Release);
    fixture.coordinator.reactivate(1, 1).await?;
    let persisted = fixture.state(1).await?;
    assert_eq!(persisted.state, ConfigurationState::Active);
    assert_eq!(persisted.applied_revision, Some(1));
    assert_eq!(fixture.controls.active_writes.load(Ordering::Acquire), 2);
    assert_eq!(fixture.controls.grant_reads.load(Ordering::Acquire), 2);
    assert_eq!(fixture.controls.created.load(Ordering::Acquire), 1);
    assert_eq!(fixture.controls.stopped.load(Ordering::Acquire), 0);
    assert!(fixture.coordinator.confirm(1, 1).await.is_err());
    assert_eq!(fixture.controls.created.load(Ordering::Acquire), 1);
    fixture.coordinator.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn blocked_grants_hold_the_original_installation_until_explicit_confirmation(
) -> Result<(), Box<dyn StdError>> {
    let settings = serde_json::from_value(serde_json::json!({ "start_timeout_ms": 130 }))?;
    let fixture = Fixture::new(settings).await?;
    fixture
        .controls
        .reject_grants
        .store(true, Ordering::Release);
    fixture.coordinator.reactivate(1, 1).await?;
    let blocked = fixture.state(1).await?;
    assert_eq!(blocked.state, ConfigurationState::Blocked);
    assert_eq!(blocked.applied_revision, None);
    assert!(fixture.controls.grant_reads.load(Ordering::Acquire) > 1);
    let (owner, ingress) = {
        let channel = fixture
            .coordinator
            .runtime
            .get_channel(1)
            .ok_or("missing installation")?;
        (
            channel.confirmation.ok_or("lost installed owner")?.owner,
            Arc::clone(&channel.ingress),
        )
    };
    assert_eq!(
        fixture.coordinator.activation_store.progress(owner).await?,
        ActivationProgress::Blocked
    );
    assert!(fixture.coordinator.reactivate(1, 1).await.is_err());
    assert!(fixture.coordinator.confirm(1, 2).await.is_err());
    fixture
        .controls
        .reject_grants
        .store(false, Ordering::Release);
    fixture.coordinator.confirm(1, 1).await?;
    assert_eq!(
        fixture.coordinator.activation_store.progress(owner).await?,
        ActivationProgress::Active
    );
    let applied = fixture.state(1).await?;
    assert_eq!(applied.state, ConfigurationState::Active);
    assert_eq!(applied.applied_revision, Some(1));
    assert!(applied.last_error.is_none());
    assert_eq!(fixture.controls.created.load(Ordering::Acquire), 1);
    assert_eq!(fixture.controls.stopped.load(Ordering::Acquire), 0);
    assert!(Arc::ptr_eq(
        &ingress,
        &fixture
            .coordinator
            .runtime
            .get_channel(1)
            .ok_or("retired installation")?
            .ingress
    ));
    fixture.coordinator.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn committed_projection_can_confirm_across_natural_session_rollover(
) -> Result<(), Box<dyn StdError>> {
    let fixture = Fixture::new(Southward::default()).await?;
    let coordinator = &fixture.coordinator;
    coordinator.reactivate(1, 1).await?;
    let ingress = Arc::clone(
        &coordinator
            .runtime
            .get_channel(1)
            .ok_or("missing installation")?
            .ingress,
    );
    let renew = || -> Result<(), Box<dyn StdError>> {
        for phase in [Phase::Reconnecting, Phase::Connecting, Phase::Connected] {
            ingress.on_state(
                &ConnectionState::arc_now(phase, 2),
                &coordinator.runtime.metrics_hub,
            )?;
        }
        Ok(())
    };
    for after in [false, true] {
        let initial = ingress.generation()?;
        let owner = coordinator
            .activation_store
            .update(1, 1, ActivationUpdate::Activating)
            .await?;
        if after {
            fixture
                .controls
                .pause_active_after_commit
                .store(true, Ordering::Release);
            fixture
                .controls
                .lose_active_once
                .store(true, Ordering::Release);
        } else {
            renew()?;
        }
        let confirm = coordinator.confirm_installation(owner, Some(initial), None);
        if after {
            let interrupt = async {
                fixture.controls.active_committed.notified().await;
                renew()?;
                fixture.controls.resume_confirmation.notify_one();
                Ok::<_, Box<dyn StdError>>(())
            };
            let (result, interrupted) = time::timeout(Duration::from_secs(5), async {
                tokio::join!(confirm, interrupt)
            })
            .await?;
            result?;
            interrupted?;
        } else {
            confirm.await?;
        }
        let current = ingress.generation()?;
        assert_eq!(current.config_epoch, initial.config_epoch);
        assert!(current.session_epoch > initial.session_epoch);
        assert_eq!(
            coordinator.activation_store.progress(owner).await?,
            ActivationProgress::Active
        );
        assert!(coordinator
            .runtime
            .get_channel(1)
            .ok_or("channel missing")?
            .confirmation
            .is_none());
        assert_eq!(fixture.controls.created.load(Ordering::Acquire), 1);
        assert_eq!(fixture.controls.stopped.load(Ordering::Acquire), 0);
    }
    coordinator.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn active_commit_without_readback_is_blocked_until_grants_can_publish(
) -> Result<(), Box<dyn StdError>> {
    let settings = serde_json::from_value(serde_json::json!({"start_timeout_ms":120}))?;
    let fixture = Fixture::new(settings).await?;
    let coordinator = &fixture.coordinator;
    fixture
        .controls
        .pause_active_after_commit
        .store(true, Ordering::Release);
    fixture
        .controls
        .lose_active_once
        .store(true, Ordering::Release);
    let fault = async {
        fixture.controls.active_committed.notified().await;
        fixture
            .controls
            .deny_progress
            .store(true, Ordering::Release);
        fixture.controls.resume_confirmation.notify_one();
    };
    let (result, ()) = time::timeout(Duration::from_secs(5), async {
        tokio::join!(coordinator.reactivate(1, 1), fault)
    })
    .await?;
    result?;
    let view = fixture.state(1).await?;
    assert_eq!(view.state, ConfigurationState::Blocked);
    assert_eq!(view.applied_revision, Some(1));
    let owner = coordinator
        .runtime
        .get_channel(1)
        .ok_or("channel missing")?
        .confirmation
        .ok_or("lost original claim")?
        .owner;
    fixture
        .controls
        .deny_progress
        .store(false, Ordering::Release);
    assert_eq!(
        coordinator.activation_store.progress(owner).await?,
        ActivationProgress::AwaitingGrants
    );
    coordinator.confirm(1, 1).await?;
    assert_eq!(
        coordinator.activation_store.progress(owner).await?,
        ActivationProgress::Active
    );
    assert_eq!(fixture.controls.created.load(Ordering::Acquire), 1);
    assert_eq!(fixture.controls.stopped.load(Ordering::Acquire), 0);
    assert_eq!(fixture.state(1).await?.state, ConfigurationState::Active);
    coordinator.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn retired_projection_requires_a_new_explicit_installation() -> Result<(), Box<dyn StdError>>
{
    let fixture = Fixture::new(Southward::default()).await?;
    let coordinator = &fixture.coordinator;
    coordinator.reactivate(1, 1).await?;
    let original = coordinator
        .runtime
        .get_channel(1)
        .ok_or("missing installation")?
        .ingress
        .generation()?;
    let owner = coordinator
        .activation_store
        .update(1, 1, ActivationUpdate::Activating)
        .await?;
    coordinator.runtime.revoke_channel_ingress(1)?;
    assert!(coordinator
        .confirm_installation(owner, Some(original), None)
        .await
        .is_err());
    assert_eq!(fixture.state(1).await?.state, ConfigurationState::Failed);
    assert!(coordinator.confirm(1, 1).await.is_err());
    assert_eq!(fixture.controls.created.load(Ordering::Acquire), 1);
    coordinator.reactivate(1, 1).await?;
    assert_eq!(fixture.controls.created.load(Ordering::Acquire), 2);
    assert_eq!(fixture.state(1).await?.state, ConfigurationState::Active);
    assert!(coordinator
        .activation_store
        .update(1, 1, ActivationUpdate::Active(owner))
        .await
        .is_err());
    coordinator.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn manual_recovery_uses_the_same_revision_and_rejects_stale_requests(
) -> Result<(), Box<dyn StdError>> {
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
async fn reactivation_writer_failure() -> Result<(), Box<dyn StdError>> {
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
async fn workbook_import_rolls_back_and_reopens() -> Result<(), Box<dyn StdError>> {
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
            Ok::<_, JsonError>(ImportedDevicePoints {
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
        .editor
        .apply_fixture(ConfigurationChange::ImportDevicePoints(groups.clone()))
        .await;
    db.execute_unprepared("DROP TRIGGER refuse_workbook_point")
        .await?;
    let Err(NGError::StorageError(StorageError::Writer(WriterError::TransactionRollback {
        failure,
        ..
    }))) = rejected
    else {
        return Err(format!("Workbook rollback lost its original failure: {rejected:?}").into());
    };
    assert!(matches!(failure.primary.downcast_ref::<NGError>(),
        Some(NGError::StorageError(StorageError::DBError(error)))
            if error.to_string().contains("fixture automatically rolled back workbook import")));
    assert!(failure
        .rollback
        .to_string()
        .contains("cannot rollback - no transaction is active"));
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
        fixture.editor.apply_fixture(ConfigurationChange::ImportDevicePoints(groups.clone())).await,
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
        .editor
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
) -> Result<(), Box<dyn StdError>> {
    let settings = serde_json::from_value::<Southward>(serde_json::json!({
        "configuration_max_pending": 1, "configuration_max_pending_bytes": 4096,
    }))?;
    let fixture = Fixture::new(settings).await?;
    let coordinator = Arc::clone(&fixture.editor);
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
            .editor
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
            .editor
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
    let startup = Operation::Restore(startup_context(byte_owner.receiving.budget())?);
    let permit = byte_owner.coordinator.reserve(&startup)?;
    assert!(matches!(
        byte_owner.coordinator.reserve(&startup),
        Err(NGError::ServiceUnavailable)
    ));
    let held = byte_owner.coordinator.quota_snapshot()?;
    assert_eq!(held.pending.used.0, 1);
    assert_eq!(held.refused_pending.0, 0);
    assert_eq!(held.refused_bytes.0, 1);
    drop(permit);
    assert_eq!(byte_owner.coordinator.quota_snapshot()?.bytes.used.0, 0);
    drop(byte_owner.coordinator.reserve(&startup)?);
    Ok(())
}

/// Build two independently routed aliases of one explicitly verified physical authority.
async fn bind_device(
    fixture: &Fixture,
    channel_id: i32,
    authority_id: PhysicalAuthorityId,
) -> Result<i32, Box<dyn StdError>> {
    fixture
        .editor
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
                channel_id: channel_id.try_into()?,
                device_id: device_id.try_into()?,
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
            device_id.try_into()?,
            1_i64.try_into()?,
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

async fn physical_authority(fixture: &Fixture) -> Result<PhysicalAuthorityId, Box<dyn StdError>> {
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
            1_i64.try_into()?,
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
) -> Result<OperationId, Box<dyn StdError>> {
    let id = OperationId::try_from(Uuid::new_v4())?;
    let receiving = Shared::try_new(&fixture.coordinator.original, || {
        DataLease::from(ByteLease::new(fixture.coordinator.original.clone()))
    })?;
    fixture
        .operations
        .register(
            sqlite::control_registration(
                &ControlRegistration {
                    broker: None,
                    session: None,
                    operation_id: id,
                    principal: "app:1".into(),
                    scope: "fixture".into(),
                    idempotency_key: id.to_string().parse().expect("fixture key"),
                    client_request: sqlite::intent(&serde_json::json!({"write": true})),
                    target_snapshot: sqlite::resolution(1, device_id, "point"),
                    channel_id: 1i32.try_into().expect("valid fixture channel_id"),
                    device_id: device_id.try_into()?,
                    authority_binding_revision: 2u64
                        .try_into()
                        .expect("valid fixture authority_binding_revision"),
                    binding: ControlBinding {
                        authority_id,
                        requires_termination: true,
                        requires_release: false,
                        footprints: vec![ControlFootprint::Object {
                            space: "fixture".into(),
                            key: "physical-output".into(),
                        }],
                    },
                    configuration_revision: fixture
                        .state(1)
                        .await?
                        .desired_revision_value()?
                        .try_into()?,
                    deadline: Utc::now() + ChronoDuration::minutes(5),
                },
                &receiving,
            )?,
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
            Dispatch::default(),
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
) -> Result<(), Box<dyn StdError>> {
    let fixture = Fixture::new(Southward::default()).await?;
    let authority = physical_authority(&fixture).await?;
    let first = bind_device(&fixture, 1, authority).await?;
    fixture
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
            fixture.editor.apply_fixture(change).await,
            Err(NGError::ConfigurationConflict(_))
        ));
        assert_eq!(
            fixture.state(alias).await?.desired_revision_value()?,
            revision
        );
        assert!(fixture
            .authorities
            .retained_route(second.try_into()?, &fixture.receiving)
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
) -> Result<(), Box<dyn StdError>> {
    let fixture = Fixture::new(Southward::default()).await?;
    let authority = physical_authority(&fixture).await?;
    let device_id = bind_device(&fixture, 1, authority).await?;
    fixture
        .editor
        .apply_fixture(update_channel(1, "renamed", serde_json::json!({})))
        .await?;
    let route = fixture
        .authorities
        .retained_route(device_id.try_into()?, &fixture.receiving)
        .await?
        .ok_or("route")?;
    assert_eq!(route.state, ControlVerificationState::Verified);
    assert_eq!(u64::from(route.revision), 2);
    let events = fixture.authority_events(authority).await?.len();
    assert!(matches!(
        fixture
            .editor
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
            .retained_route(device_id.try_into()?, &fixture.receiving)
            .await?
            .ok_or("route")?
            .revision,
        2_i64.try_into()?
    );
    fixture
        .editor
        .apply_fixture(update_channel(
            1,
            "changed-route",
            serde_json::json!({"address": "new"}),
        ))
        .await?;
    let changed = fixture
        .authorities
        .retained_route(device_id.try_into()?, &fixture.receiving)
        .await?
        .ok_or("route")?;
    assert_eq!(changed.authority_id, authority);
    assert_eq!(changed.state, ControlVerificationState::Unverified);
    assert_eq!(u64::from(changed.revision), 3);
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
) -> Result<(), Box<dyn StdError>> {
    let fixture = Fixture::new(Southward::default()).await?;
    let authority = physical_authority(&fixture).await?;
    let device_id = bind_device(&fixture, 1, authority).await?;
    fixture
        .create_channel_fixture(new_channel("destination", serde_json::json!({})))
        .await?;
    let other = *fixture
        .channel_ids()
        .await?
        .iter()
        .find(|id| **id != 1)
        .ok_or("other")?;
    fixture
        .editor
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
        .retained_route(device_id.try_into()?, &fixture.receiving)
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
    fixture
        .editor
        .apply_fixture(ConfigurationChange::DeleteChannel(other))
        .await?;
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
) -> Result<(), Box<dyn StdError>> {
    let fixture = Fixture::new(Southward::default()).await?;
    let gate = fixture.coordinator.runtime.runtime.index.channel_gate(1);
    let first = Arc::clone(&gate).read_owned().await;
    let second = Arc::clone(&gate).try_read_owned()?;
    let coordinator = Arc::clone(&fixture.editor);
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
) -> Result<(), Box<dyn StdError>> {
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
        .editor
        .apply_fixture(ConfigurationChange::DeleteDevices(vec![device_id]))
        .await
        .is_err());
    assert!(DeviceRow::read(&fixture.db, device_id).await?.is_some());
    assert_eq!(
        fixture
            .authorities
            .retained_route(device_id.try_into()?, &fixture.receiving)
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
) -> Result<(), Box<dyn StdError>> {
    let fixture = Fixture::new(Southward::default()).await?;
    let before = fixture.state(1).await?;
    let channel = ChannelRow::read(&fixture.db, 1).await?;
    let result = fixture
        .editor
        .apply_fixture(update_channel(
            1,
            "invalid-material",
            serde_json::json!({"material": true, "materialInvalid": true}),
        ))
        .await;
    assert!(
        matches!(result, Err(NGError::Material(MaterialError::Invalid(message))) if message.contains("material rejected"))
    );
    assert_eq!(fixture.state(1).await?, before);
    assert_eq!(ChannelRow::read(&fixture.db, 1).await?, channel);
    assert_eq!(fixture.controls.created.load(Ordering::Acquire), 0);
    assert_eq!(fixture.material_quota().compilations.available.0, 4);
    fixture.coordinator.shutdown().await?;
    fixture
        .coordinator
        .runtime
        .shutdown(TimeInstant::now() + TimeDuration::from_secs(10))
        .await?;
    Ok(())
}

#[tokio::test]
async fn abandoned_material_waiter_retains_compilation_and_bytes_without_holding_sql(
) -> Result<(), Box<dyn StdError>> {
    let fixture = Fixture::new(Southward::default()).await?;
    let input = request_input_fixture::input(&fixture.coordinator.original, || {
        update_channel(1, "compiled", serde_json::json!({"material":true}))
    })?;
    let approved = fixture.editor.prepare(input).await?;
    // Consume the preview notification first. Pause only the separately
    // authenticated publication, after its own accepted worker has started.
    time::timeout(
        Duration::from_secs(2),
        fixture.controls.material_entered.notified(),
    )
    .await?;
    assert_eq!(fixture.controls.material_calls.load(Ordering::Acquire), 1);
    fixture
        .controls
        .material_pause
        .store(true, Ordering::Release);
    let bytes = fixture.material_quota().bytes.available.0;
    let coordinator = Arc::clone(&fixture.coordinator);
    let request = tokio::spawn(async move { coordinator.apply(approved).await.into_parts().value });
    time::timeout(
        Duration::from_secs(2),
        fixture.controls.material_entered.notified(),
    )
    .await?;
    request.abort();
    assert!(request.await.is_err_and(|cause| cause.is_cancelled()));
    // The sole real SQLite connection remains available while native preparation waits.
    let before = time::timeout(Duration::from_secs(1), fixture.state(1)).await??;
    assert_eq!(before.desired_revision_value()?, 1);
    assert_eq!(fixture.material_quota().compilations.available.0, 3);
    assert_eq!(fixture.material_quota().bytes.available.0, bytes - 256);
    fixture.controls.material_release.notify_one();
    time::timeout(Duration::from_secs(3), async {
        loop {
            if fixture.state(1).await?.desired_revision_value()? == 2 {
                break Ok::<_, Box<dyn StdError>>(());
            }
            task::yield_now().await;
        }
    })
    .await??;
    fixture.coordinator.shutdown().await?;
    assert_eq!(fixture.controls.material_calls.load(Ordering::Acquire), 2);
    assert_eq!(fixture.material_quota().compilations.available.0, 4);
    fixture
        .coordinator
        .runtime
        .shutdown(TimeInstant::now() + TimeDuration::from_secs(10))
        .await?;
    assert_eq!(fixture.material_quota().bytes.available.0, bytes);
    Ok(())
}

#[tokio::test]
async fn shutdown_joins_actual_material_completion_before_releasing_admission(
) -> Result<(), Box<dyn StdError>> {
    let fixture = Fixture::new(Southward::default()).await?;
    let input = request_input_fixture::input(&fixture.coordinator.original, || {
        update_channel(1, "retired-material", serde_json::json!({"material":true}))
    })?;
    let approved = fixture.editor.prepare(input).await?;
    // Consume the preview notification first. Pause only the separately
    // authenticated publication, after its own accepted worker has started.
    time::timeout(
        Duration::from_secs(2),
        fixture.controls.material_entered.notified(),
    )
    .await?;
    assert_eq!(fixture.controls.material_calls.load(Ordering::Acquire), 1);
    fixture
        .controls
        .material_pause
        .store(true, Ordering::Release);
    let coordinator = Arc::clone(&fixture.coordinator);
    let request = tokio::spawn(async move { coordinator.apply(approved).await.into_parts().value });
    time::timeout(
        Duration::from_secs(2),
        fixture.controls.material_entered.notified(),
    )
    .await?;
    let coordinator = Arc::clone(&fixture.coordinator);
    let mut shutdown = tokio::spawn(async move { coordinator.shutdown().await });
    assert!(time::timeout(Duration::from_millis(30), &mut shutdown)
        .await
        .is_err());
    assert_eq!(fixture.material_quota().compilations.available.0, 3);
    fixture.controls.material_release.notify_one();
    shutdown.await??;
    assert!(request.await?.is_err());
    assert_eq!(fixture.state(1).await?.desired_revision_value()?, 1);
    assert_eq!(fixture.material_quota().compilations.available.0, 4);
    fixture
        .coordinator
        .runtime
        .shutdown(TimeInstant::now() + TimeDuration::from_secs(10))
        .await?;
    Ok(())
}

#[tokio::test]
async fn compiled_resource_byte_admission_is_retained_and_never_evicts_an_owner(
) -> Result<(), Box<dyn StdError>> {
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
        Err(NGError::Material(MaterialError::Capacity(_)))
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
        .shutdown(TimeInstant::now() + TimeDuration::from_secs(10))
        .await?;
    Ok(())
}

#[tokio::test]
async fn startup_material_failure_is_durable_without_advancing_the_desired_revision(
) -> Result<(), Box<dyn StdError>> {
    let fixture = Fixture::new(Southward::default()).await?;
    let changed = fixture
        .db
        .execute_raw(statement(
            "UPDATE channel SET driver_config=? WHERE id=1",
            [serde_json::json!({"material":true,"materialInvalid":true}).into()],
        ))
        .await?;
    assert_eq!(changed.rows_affected(), 1);
    fixture
        .coordinator
        .restore(startup_context(fixture.receiving.budget())?)
        .await?;
    time::timeout(Duration::from_secs(3), async {
        loop {
            let state = fixture.state(1).await?;
            if state.state == ConfigurationState::Failed {
                assert_eq!(state.desired_revision_value()?, 1);
                assert_eq!(state.applied_revision, None);
                assert!(state
                    .last_error
                    .is_some_and(|message| message.contains("material rejected")));
                break Ok::<_, Box<dyn StdError>>(());
            }
            task::yield_now().await;
        }
    })
    .await??;
    assert_eq!(fixture.controls.created.load(Ordering::Acquire), 0);
    fixture.coordinator.shutdown().await?;
    fixture
        .coordinator
        .runtime
        .shutdown(TimeInstant::now() + TimeDuration::from_secs(10))
        .await?;
    Ok(())
}

#[tokio::test]
async fn material_compilation_count_admission_cannot_start_a_fifth_worker(
) -> Result<(), Box<dyn StdError>> {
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
    time::timeout(Duration::from_secs(2), async {
        while fixture.controls.material_calls.load(Ordering::Acquire) != 4 {
            task::yield_now().await;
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
        Err(NGError::Material(MaterialError::Capacity(_)))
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
        .shutdown(TimeInstant::now() + TimeDuration::from_secs(10))
        .await?;
    Ok(())
}

#[tokio::test]
async fn material_preparation_and_recheck_preserve_retryable_topology_refusals(
) -> Result<(), Box<dyn StdError>> {
    let fixture = Fixture::new(Southward::default()).await?;
    let mut channel = ChannelRow::read(&fixture.db, 1).await?.ok_or("channel")?;
    channel.driver_config = serde_json::json!({"material":true});
    let runtime = &fixture.coordinator.runtime;
    let deadline = Instant::now() + Duration::from_secs(5);
    let cancel = CancellationToken::new();
    let prepared = runtime
        .prepare_channel_materials(material_fixture(&channel), deadline, cancel.clone())
        .await?
        .ok_or("prepared resource")?;
    let used = fixture.material_quota().bytes.used;
    for verify in [false, true] {
        let check = async |cause| {
            let mut request = material_fixture(&channel);
            request.model = Err(cause);
            let result = if verify {
                runtime
                    .verify_channel_materials(request, &prepared, deadline, cancel.clone())
                    .await
            } else {
                runtime
                    .prepare_channel_materials(request, deadline, cancel.clone())
                    .await
                    .map(drop)
            };
            assert_eq!(fixture.material_quota().bytes.used, used);
            result
        };
        assert!(matches!(
            check(NGError::IoError(IoError::from(StdErrorKind::OutOfMemory))).await,
            Err(NGError::IoError(cause)) if cause.kind() == StdErrorKind::OutOfMemory
        ));
        assert!(matches!(
            check(NGError::DataAdmission).await,
            Err(NGError::DataAdmission)
        ));
        assert!(matches!(
            check(NGError::ServiceUnavailable).await,
            Err(NGError::ServiceUnavailable)
        ));
        assert!(matches!(
            check(EngineeringError::Capacity("native_model_bytes").into()).await,
            Err(NGError::Engineering(EngineeringError::Capacity(
                "native_model_bytes"
            )))
        ));
        assert!(matches!(
            check(NGError::DriverError("invalid topology".into())).await,
            Err(NGError::ConfigurationError(message)) if message.contains("invalid topology")
        ));
    }
    assert_eq!(
        fixture
            .controls
            .material_verifications
            .load(Ordering::Acquire),
        0
    );
    drop(prepared);
    assert_eq!(fixture.material_quota().bytes.used.0, 0);
    fixture.coordinator.shutdown().await?;
    runtime
        .shutdown(TimeInstant::now() + TimeDuration::from_secs(10))
        .await?;
    Ok(())
}

#[tokio::test]
async fn material_staging_is_returned_only_after_compile_and_retained_bytes_follow_last_owner(
) -> Result<(), Box<dyn StdError>> {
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
        .shutdown(TimeInstant::now() + TimeDuration::from_secs(10))
        .await?;
    Ok(())
}

/// Runtime gauges follow committed topology and fenced connection transitions, including retirement.
#[tokio::test]
async fn dynamic_topology_metrics_follow_activation_connection_and_removal(
) -> Result<(), Box<dyn StdError>> {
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
        .editor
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
        .editor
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
            .editor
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
        .editor
        .apply_fixture(ConfigurationChange::DeletePoints(vec![point_id]))
        .await?;
    assert_eq!(fixture.topology_counts().await, [1, 1, 1, 1, 0]);
    // An old driver's late phase cannot decrement the replacement generation's counters.
    driver.stop().await?;
    assert_eq!(fixture.topology_counts().await, [1, 1, 1, 1, 0]);
    fixture
        .editor
        .apply_fixture(ConfigurationChange::DeleteDevices(vec![device.id]))
        .await?;
    assert_eq!(fixture.topology_counts().await, [1, 1, 0, 0, 0]);
    fixture
        .editor
        .apply_fixture(ConfigurationChange::DeleteChannel(1))
        .await?;
    assert_eq!(fixture.topology_counts().await, [0, 0, 0, 0, 0]);
    fixture.coordinator.shutdown().await?;
    fixture
        .coordinator
        .runtime
        .shutdown(TimeInstant::now() + TimeDuration::from_secs(10))
        .await?;
    assert_eq!(fixture.topology_counts().await, [0, 0, 0, 0, 0]);
    Ok(())
}

/// A preadmitted upload/parser receipt can be wider than the actual queued SQLite mutation.
#[tokio::test]
async fn imported_devices_use_their_moved_backing_under_a_large_original_receipt(
) -> Result<(), Box<dyn StdError>> {
    let fixture = Fixture::new(Southward::default()).await?;
    let input = request_input_fixture::input(&fixture.coordinator.original, || {
        ConfigurationChange::ImportDevicePoints(vec![ImportedDevicePoints {
            device: NewDevice {
                channel_id: 1,
                device_name: "receipt-owner".into(),
                device_type: "fixture".into(),
                driver_config: None,
            },
            points: vec![],
        }])
    })?;
    input.reserve(48 * 1024 * 1024)?;
    let approved = fixture.editor.prepare(input).await?;
    fixture
        .coordinator
        .apply(approved)
        .await
        .into_parts()
        .value?;
    assert_eq!(DeviceRow::all(&fixture.db).await?.len(), 1);
    Ok(())
}

impl FixtureEditor {
    /// Use the installed policy, original request and the real short-lived review.
    async fn prepare(
        &self,
        input: RequestInput<ConfigurationChange>,
    ) -> NGResult<RequestInput<ApprovedEdit>> {
        let context = input.context();
        let parts = input.into_parts();
        let mut channels = BTreeMap::new();
        for id in self
            .coordinator
            .writer
            .affected_channels(&parts.value)
            .await?
        {
            let row = ConfigurationRow::read(&self.db, id)
                .await
                .map_err(StorageError::database)?
                .ok_or(NGError::ServiceUnavailable)?;
            channels.insert(
                id,
                row.desired_revision
                    .try_into()
                    .map_err(|_| NGError::ServiceUnavailable)?,
            );
        }
        let limits = CommissioningSettings::default();
        let budget = self.coordinator.original.category(limits.max_task_bytes)?;
        let basis = Basis {
            request_id: Uuid::new_v4(),
            channels,
        };
        let assessed = self
            .coordinator
            .stage_edit(
                parts.value,
                EditPhase::Propose {
                    authority: self.authority,
                    basis,
                    limits: (&limits).into(),
                    budget: budget.clone(),
                },
                &context,
            )
            .await?;
        assert!(assessed.storage.fits());
        let review = assessed.review;
        let confirmation = Confirmation {
            change_id: Uuid::new_v4().try_into()?,
            version: review.version,
            preview_id: review.preview_id,
            preview_digest: review.digest,
            confirmed_reconnect_channels: review.impact.reconnect_channels,
        };
        let digest =
            publication::IntentDigest(Sha256::digest(serde_json::to_vec(&confirmation)?).into());
        let pending = self
            .coordinator
            .commissioning
            .pending_edit(self.authority, review.version, &budget)
            .await?
            .ok_or(NGError::ServiceUnavailable)?;
        let approved = pending.approve(
            self.authority,
            confirmation,
            digest,
            Utc::now().timestamp_millis(),
        )?;
        let permit = Arc::new(Semaphore::new(1))
            .try_acquire_owned()
            .map_err(|_| overloaded())?;
        Ok(parts.retention.wrap(ApprovedEdit {
            command: approved,
            _claim: Arc::new(()),
            _permit: permit,
        }))
    }

    async fn apply_fixture(&self, change: ConfigurationChange) -> NGResult<()> {
        let input = request_input_fixture::input(&self.coordinator.original, || change)
            .map_err(|_| overloaded())?;
        self.coordinator
            .apply(self.prepare(input).await?)
            .await
            .into_parts()
            .value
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

/// Keep fixture credentials with the exact reviewed plan. Only the real commissioning writer
/// may persist a change; this adapter has no direct storage or activation privileges.
pub(crate) struct ReviewedProject {
    projection: Option<ByteBudget>,
    proposal: PreparedPublication,
    principal: AuthenticatedPrincipal,
    decision: AuthorizationDecision,
}

impl PreparedPublication {
    pub(crate) fn reviewed_fixture(
        self,
        expected: ReviewDigest,
        principal: AuthenticatedPrincipal,
        decision: AuthorizationDecision,
    ) -> NGResult<ReviewedProject> {
        if self.preview_digest != expected {
            return Err(NGError::ConfigurationConflict(
                "review the changed proposal".into(),
            ));
        }
        if !decision.allowed || decision.credential_generation != principal.credential_generation {
            return Err(AuthError::Forbidden.into());
        }
        Ok(ReviewedProject {
            projection: None,
            proposal: self,
            principal,
            decision,
        })
    }
}

impl ConfigurationCoordinator {
    pub(crate) async fn publish_fixture(
        self: &Arc<Self>,
        reviewed: ReviewedProject,
    ) -> NGResult<PublicationReceipt> {
        let ReviewedProject {
            projection,
            proposal,
            principal,
            decision,
        } = reviewed;
        let authority = Authority {
            session: SessionProof::try_from(&principal)?,
            policy_revision: decision.policy_revision,
            deadline: Some(Instant::now() + Duration::from_secs(30)),
        };
        let store = &self.commissioning;
        let (channel_id, expected) = match proposal.request.target {
            PublicationTarget::Create => (None, None),
            PublicationTarget::Extend {
                channel_id,
                base_revision,
            } => (Some(channel_id), Some(i64::from(base_revision))),
        };
        let draft = store
            .create(
                authority,
                NewDraft {
                    restore: None,
                    request_id: Uuid::new_v4(),
                    protocol: Protocol::Iec61850,
                    channel_id,
                    device_id: None,
                    target: Default::default(),
                },
            )
            .await?;
        let draft = store.draft(authority, draft.draft_id).await?;
        if draft.base_revision != expected {
            return Err(NGError::ConfigurationConflict(
                "base revision changed".into(),
            ));
        }
        let driver = proposal.request.channel.driver_id;
        let version = self
            .stage_project(authority, draft, &proposal, &self.original)
            .await?;
        let contract = proposal.request.acquisition.contract().cloned();
        drop(proposal);
        let context =
            self.review_context(authority, version, Uuid::new_v4(), driver, channel_id)?;
        let engineering = self
            .engineering
            .as_ref()
            .ok_or(NGError::ServiceUnavailable)?;
        let stored = store
            .engineering(authority, version, WorksheetOrigin::Draft, &self.original)
            .await?
            .ok_or(NGError::ServiceUnavailable)?;
        let plan = engineering
            .recompile_project(
                stored,
                Arc::clone(self),
                authority.deadline.ok_or(NGError::ServiceUnavailable)?,
            )
            .await?;
        let metered = projection.is_some();
        let candidate = store
            .prepare(
                context.clone(),
                projection.unwrap_or_else(|| self.original.clone()),
                Some(plan),
            )
            .await?;
        if metered {
            assert!(candidate.credit.bytes() > 0);
        }
        let id = candidate.topology.channel.channel_id;
        let mut preview = candidate.preview.clone();
        if preview.impact.conflict_count != 0 || !preview.impact.changed() {
            return Err(NGError::ConfigurationConflict(format!(
                "no applicable proposal {:?}",
                preview.impact
            )));
        }
        let assessed = store
            .stage_review(authority, preview.clone(), candidate.history_bytes)
            .await?;
        assert!(assessed.storage.fits());
        assert!(assessed.storage.permanent_growth > candidate.history_bytes as u64);
        drop(preview.document.take());
        let confirmation = Confirmation {
            change_id: Uuid::new_v4().try_into()?,
            version,
            preview_id: preview.id,
            preview_digest: preview.digest,
            confirmed_reconnect_channels: preview.impact.reconnect_channels,
        };
        let intent_digest =
            publication::IntentDigest(Sha256::digest(serde_json::to_vec(&confirmation)?).into());
        let _permit = Arc::new(Semaphore::new(1))
            .try_acquire_owned()
            .map_err(|_| overloaded())?;
        let approved = Approved {
            context,
            candidate,
            confirmation,
            intent_digest,
            _draft: Arc::new(()),
            _permit,
        };
        let input =
            request_input_fixture::input(&self.original, || approved).map_err(|_| overloaded())?;
        self.commission(input).await.into_parts().value?;
        let publication = self
            .publication_store
            .current(id)
            .await?
            .ok_or(NGError::ServiceUnavailable)?;
        let configuration = self
            .activation_store
            .view(id)
            .await?
            .ok_or(NGError::ServiceUnavailable)?;
        assert_eq!(publication.preview_digest, preview.digest);
        Ok(PublicationReceipt {
            publication,
            configuration,
            contract,
        })
    }
}

#[tokio::test]
async fn startup_and_manual_recovery_wait_for_existing_sqlite_writer_before_reading_snapshot(
) -> Result<(), Box<dyn StdError>> {
    for startup in [true, false] {
        let directory = TempDir::new()?;
        let path = directory.path().join("recovery.db");
        let config = Sqlite {
            path: path
                .to_str()
                .ok_or("recovery database path is not UTF-8")?
                .into(),
            max_read_connections: 4,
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
        let startup_context = startup_context(fixture.receiving.budget())?;
        let mut recovery = tokio::spawn(async move {
            if startup {
                coordinator.restore(startup_context).await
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
                    return Ok::<_, Box<dyn StdError>>(());
                }
                if state.state == ConfigurationState::Failed {
                    return Err(format!("recovery failed: {state:?}").into());
                }
                task::yield_now().await;
            }
        })
        .await??;
        fixture.coordinator.shutdown().await?;
        fixture.db.clone().close().await?;
    }
    Ok(())
}

/// A real retirement commit may lose its response on either side of Active.
/// A temporary inability to read it must also be recoverable by the next operator.
#[tokio::test]
async fn retired_installation_lost_return_cannot_deadlock_the_explicit_next_attempt(
) -> Result<(), Box<dyn StdError>> {
    for (active, lost_read) in [(false, false), (false, true), (true, false), (true, true)] {
        let fixture = Fixture::new(Southward::default()).await?;
        let coordinator = &fixture.coordinator;
        coordinator.reactivate(1, 1).await?;
        let original = coordinator
            .runtime
            .get_channel(1)
            .ok_or("missing channel")?
            .ingress
            .generation()?;
        let owner = coordinator
            .activation_store
            .update(1, 1, ActivationUpdate::Activating)
            .await?;
        if active {
            coordinator
                .activation_store
                .update(1, 1, ActivationUpdate::Active(owner))
                .await?;
        }
        coordinator.runtime.revoke_channel_ingress(1)?;
        fixture
            .controls
            .lose_retired_once
            .store(true, Ordering::Release);
        fixture
            .controls
            .deny_progress
            .store(lost_read, Ordering::Release);
        assert!(coordinator
            .confirm_installation(owner, Some(original), None)
            .await
            .is_err());
        assert!(!fixture.controls.lose_retired_once.load(Ordering::Acquire));
        assert_eq!(fixture.state(1).await?.state, ConfigurationState::Failed);
        assert_eq!(fixture.controls.created.load(Ordering::Acquire), 1);
        if lost_read {
            assert!(coordinator.reactivate(1, 1).await.is_err());
        }
        fixture
            .controls
            .deny_progress
            .store(false, Ordering::Release);
        assert_eq!(
            coordinator.activation_store.progress(owner).await?,
            ActivationProgress::Failed
        );
        for wrong in [
            Attempt {
                boot_id: Uuid::new_v4(),
                ..owner
            },
            Attempt {
                number: owner.number + 1,
                ..owner
            },
            Attempt {
                revision: 2,
                ..owner
            },
            Attempt {
                channel_id: 2,
                ..owner
            },
        ] {
            assert!(coordinator.activation_store.progress(wrong).await.is_err());
        }
        assert_eq!(fixture.controls.created.load(Ordering::Acquire), 1);
        coordinator.reactivate(1, 1).await?;
        assert_eq!(fixture.controls.created.load(Ordering::Acquire), 2);
        assert_eq!(fixture.state(1).await?.state, ConfigurationState::Active);
        assert!(coordinator
            .activation_store
            .update(1, 1, ActivationUpdate::Retired(owner, "late"))
            .await
            .is_err());
        assert!(coordinator
            .activation_store
            .update(1, 1, ActivationUpdate::Active(owner))
            .await
            .is_err());
        assert_eq!(fixture.state(1).await?.state, ConfigurationState::Active);
        assert!(coordinator
            .runtime
            .get_channel(1)
            .ok_or("lost successor")?
            .confirmation
            .is_none());
        coordinator.shutdown().await?;
    }
    Ok(())
}

#[tokio::test]
async fn unavailable_blocked_write_preserves_confirmation_in_operator_views(
) -> Result<(), Box<dyn StdError>> {
    let settings = serde_json::from_value(serde_json::json!({"start_timeout_ms":120}))?;
    let fixture = Fixture::new(settings).await?;
    let c = &fixture.coordinator;
    fixture
        .controls
        .pause_active_after_commit
        .store(true, Ordering::Release);
    fixture
        .controls
        .lose_active_once
        .store(true, Ordering::Release);
    fixture
        .controls
        .refuse_publication_blocked
        .store(true, Ordering::Release);
    let revision = ConfigurationRevision::try_from(1u64)?;
    let visible =
        |stored| SouthwardManager::activation_state(c.runtime.as_ref(), 1, revision, stored);
    let fault = async {
        fixture.controls.active_committed.notified().await;
        assert_eq!(
            visible(ConfigurationState::Active),
            ConfigurationState::Confirming
        );
        fixture
            .controls
            .deny_progress
            .store(true, Ordering::Release);
        fixture.controls.resume_confirmation.notify_one();
    };
    let (result, ()) = time::timeout(Duration::from_secs(5), async {
        tokio::join!(c.reactivate(1, 1), fault)
    })
    .await?;
    result?;
    let durable = fixture.state(1).await?;
    assert_eq!(durable.state, ConfigurationState::Active);
    assert_eq!(visible(durable.state), ConfigurationState::Blocked);
    assert!(c.reactivate(1, 1).await.is_err());
    fixture
        .controls
        .deny_progress
        .store(false, Ordering::Release);
    c.confirm(1, 1).await?;
    assert_eq!(
        visible(ConfigurationState::Active),
        ConfigurationState::Active
    );
    assert_eq!(fixture.controls.active_writes.load(Ordering::Acquire), 1);
    assert_eq!(fixture.controls.created.load(Ordering::Acquire), 1);
    assert_eq!(fixture.controls.stopped.load(Ordering::Acquire), 0);
    assert!(c
        .runtime
        .get_channel(1)
        .ok_or("missing owner")?
        .confirmation
        .is_none());
    c.shutdown().await?;
    Ok(())
}
