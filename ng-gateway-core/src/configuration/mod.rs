//! Persist desired topology transactionally, then activate fenced runtime generations.

use crate::{
    capability::CapabilityOwner,
    collector::NGCollector,
    commissioning::verification::Owner,
    engineering::service::EngineeringService,
    southward::{
        bus::SouthwardDataBus,
        index::ChannelGate,
        native_material::PreparedChannelMaterial,
        topology::{
            topology_validation_error, ChannelActivationState, PreparedChannelActivation,
            ValidatedChannelConfiguration,
        },
        NGSouthwardManager,
    },
};
use chrono::Utc;
use commissioning::{Approved, ApprovedEdit, GrantChange};
use isolation::Destinations;
use ng_gateway_domain::{
    domain::{
        commissioning::limits::Assessed,
        configuration::{
            edit::{Activation, Review, RuntimeBinding, Submission},
            ConfigurationChange, MAX_ACTIVATION_ERROR_BYTES,
        },
        control::ControlCapacity,
        resource_quota::{
            southward_configuration::SouthwardConfigurationQuotaSnapshot, QuotaAmount, QuotaUsage,
        },
    },
    error::{NGError, NGResult},
    lifecycle::StartupContext,
    ports::{
        channel_activation::{ActivationUpdate, Attempt, ChannelActivationStore},
        channel_restoration::{ChannelRestoration, PendingRevision, ReactivationRuntime},
        commissioning::CommissioningStore,
        configuration_write::{
            CommittedConfiguration, ConfigurationCommitAuthority, ConfigurationRuntime,
            ConfigurationWrite, ConfigurationWriter, EditPhase, Evaluation,
        },
        engineering_publication::PublicationMeter,
        topology::ChannelTopologyInput,
    },
    settings::{EngineeringPublicationQuotaLimits, Southward},
    web::input::{RequestInput, RequestOrigin},
};
use ng_gateway_repository::engineering_publication::EngineeringPublicationStore;
use ng_gateway_runtime::{
    admission::{task::TaskSet, ByteBudget, DataLease},
    allocation::Shared,
};
use oneshot::Sender;
use serde::Serialize;
use std::{
    collections::{BTreeMap, BTreeSet},
    future::Future,
    io::{Error as IoError, ErrorKind as StdErrorKind, Result as StdResult, Write},
    sync::{
        atomic::{AtomicBool, AtomicU64, Ordering},
        Arc, Mutex as StdMutex, OnceLock,
    },
    time::{Duration, Instant},
};
use tokio::{
    runtime::Handle,
    sync::{oneshot, Mutex, OwnedRwLockWriteGuard},
    time::timeout,
};
use tokio_util::sync::CancellationToken;
use tracing::{debug, error, warn};
use uuid::Uuid;

pub(crate) mod commissioning;
mod isolation;
pub(crate) mod publication;

#[derive(Serialize)]
enum Operation {
    Change(ApprovedEdit),
    Commission(Box<Approved>),
    ControlAccess(Box<GrantChange>),
    Confirm {
        channel_id: i32,
        revision: u64,
    },
    Reactivate {
        channel_id: i32,
        expected_desired: u64,
    },
    Restore(#[serde(skip)] StartupContext),
}

enum FailureStage<'a> {
    RecoveryValidation,
    Activation(&'a BTreeMap<i32, Attempt>),
}

#[derive(Default)]
struct AdmissionState {
    count: usize,
    bytes: usize,
    count_peak: usize,
    bytes_peak: usize,
    refused_count: u64,
    refused_bytes: u64,
}

struct Admission {
    owner_id: Uuid,
    state: StdMutex<AdmissionState>,
    refused_payload: AtomicU64,
}

struct AdmissionPermit {
    admission: Arc<Admission>,
    bytes: usize,
}

impl Drop for AdmissionPermit {
    fn drop(&mut self) {
        match self.admission.state.lock() {
            Ok(mut state) => {
                state.count = state.count.saturating_sub(1);
                state.bytes = state.bytes.saturating_sub(self.bytes);
            }
            Err(_) => error!("configuration admission accounting is poisoned"),
        }
    }
}

struct DesiredActivation {
    configuration: ValidatedChannelConfiguration,
    revision: u64,
}

struct ConfigurationChangeRuntime<'a> {
    coordinator: &'a ConfigurationCoordinator,
    context: &'a RequestInput<()>,
    permits: &'a mut Vec<OwnedRwLockWriteGuard<ChannelGate>>,
    materials: BTreeMap<i32, Option<PreparedChannelMaterial>>,
    validated: Vec<ValidatedChannelConfiguration>,
}

impl ConfigurationRuntime for ConfigurationChangeRuntime<'_> {
    fn binding(&self, channel: i32, driver: i32) -> NGResult<RuntimeBinding> {
        let owner = &self.coordinator.runtime;
        let registration = owner
            .southward_registry
            .get(&driver)
            .map(|item| Arc::clone(item.value()))
            .ok_or_else(|| NGError::ConfigurationConflict("the driver is not installed".into()))?;
        let driver_digest = hex::decode(&registration.identity().checksum)
            .ok()
            .and_then(|bytes| bytes.try_into().ok())
            .ok_or_else(|| {
                NGError::ConfigurationError("invalid installed driver checksum".into())
            })?;
        let current = owner.runtime.index.channels.get(&channel);
        let generation = current
            .as_ref()
            .map(|prior| prior.ingress.installed(prior.configuration_revision))
            .transpose()?;
        let extend_reads = generation.is_some_and(|v| v.has_session())
            && current.is_some_and(|prior| {
                Arc::ptr_eq(&prior.registration, &registration)
                    && prior.state.phase.is_connected()
                    && prior.is_enabled()
                    && !prior.config.collectable()
            })
            && registration.can_extend_reads()?;
        Ok(RuntimeBinding {
            driver_digest,
            generation,
            extend_reads,
        })
    }

    fn commit_authority(&self) -> ConfigurationCommitAuthority {
        ConfigurationCommitAuthority {
            request: self.context.origin().clone(),
            stopping: self.coordinator.before_commit_stop.clone(),
        }
    }
    fn claim_channel(&mut self, channel_id: i32) -> NGResult<()> {
        // Creation has no discoverable identity before INSERT.
        let permit = self
            .coordinator
            .runtime
            .runtime
            .index
            .channel_gate(channel_id)
            .try_write_owned()
            .map_err(|_| {
                NGError::ConfigurationConflict(format!(
                    "new channel {channel_id} already has an operation owner"
                ))
            })?;
        self.permits.push(permit);
        Ok(())
    }

    fn validate(&mut self, topology: ChannelTopologyInput, created: bool) -> NGResult<()> {
        let key = if created {
            0
        } else {
            topology.channel.channel_id
        };
        self.coordinator.check_destination(&topology.channel)?;
        let mut configuration = self
            .coordinator
            .runtime
            .validate_staged_topology(topology)
            .map_err(topology_validation_error)?;
        let material = self.materials.get(&key).ok_or_else(|| {
            NGError::ConfigurationError("channel material preparation is absent".into())
        })?;
        configuration.attach_materials(material.clone())?;
        self.validated.push(configuration);
        Ok(())
    }

    fn before_commit(&self) -> NGResult<()> {
        check_input(Some(self.context))?;
        if self.coordinator.before_commit_stop.is_cancelled() {
            return Err(stopping());
        }
        Ok(())
    }

    fn discard_validation(&mut self) {
        self.validated = Vec::new();
    }
}

struct ChannelReactivation<'a> {
    coordinator: &'a ConfigurationCoordinator,
    material: Option<PreparedChannelMaterial>,
    configuration: Option<ValidatedChannelConfiguration>,
}

impl ReactivationRuntime for ChannelReactivation<'_> {
    fn stop_signal(&self) -> CancellationToken {
        self.coordinator.before_commit_stop.clone()
    }
    fn validate(&mut self, topology: ChannelTopologyInput) -> NGResult<()> {
        self.coordinator.check_destination(&topology.channel)?;
        let mut configuration = self
            .coordinator
            .runtime
            .validate_staged_topology(topology)
            .map_err(topology_validation_error)?;
        configuration.attach_materials(self.material.take())?;
        self.configuration = Some(configuration);
        Ok(())
    }

    fn discard_validation(&mut self) {
        drop(self.configuration.take());
    }

    fn check_stopping(&self) -> NGResult<()> {
        if self.coordinator.before_commit_stop.is_cancelled() {
            return Err(stopping());
        }
        Ok(())
    }
}

struct CommittedChange {
    desired: Vec<DesiredActivation>,
    deleted: Vec<i32>,
    affected: Vec<i32>,
    revoke_errors: Vec<String>,
    // The owned worker holds these through the final durable activation outcome.
    channel_guards: Vec<OwnedRwLockWriteGuard<ChannelGate>>,
}

/// Owned mutation work survives an HTTP caller dropping its response future.
/// A single writer failure fences later commits. Keep the exact prepared images,
/// channel permits and original data admission until process retirement and durable recovery.
enum HeldTopology {
    Change {
        _validated: Vec<ValidatedChannelConfiguration>,
        _materials: BTreeMap<i32, Option<PreparedChannelMaterial>>,
    },
    Reactivation {
        _configuration: Option<ValidatedChannelConfiguration>,
        _material: Option<PreparedChannelMaterial>,
    },
}

struct UnconfirmedConfiguration {
    receipt: Uuid,
    _topology: HeldTopology,
    _channel_guards: Vec<OwnedRwLockWriteGuard<ChannelGate>>,
    _input: Option<Shared<DataLease>>,
    permit: OnceLock<AdmissionPermit>,
}

pub(crate) struct ConfigurationCoordinator {
    unconfirmed: OnceLock<UnconfirmedConfiguration>,
    host_runtime: Handle,
    original: ByteBudget,
    pub(crate) verification: OnceLock<Owner>,
    activation_store: Arc<dyn ChannelActivationStore>,
    restoration: Arc<dyn ChannelRestoration>,
    writer: Arc<dyn ConfigurationWriter>,
    publication_store: Arc<dyn EngineeringPublicationStore>,
    pub(crate) commissioning: Arc<dyn CommissioningStore>,
    runtime: Arc<NGSouthwardManager>,
    collector: Arc<NGCollector>,
    capabilities: Option<Arc<CapabilityOwner>>,
    bus: Arc<SouthwardDataBus>,
    settings: Arc<Southward>,
    pub(crate) engineering: Option<Arc<EngineeringService>>,
    /// Durable policy of the coordinator that commits reviewed publications.
    publications: Arc<PublicationMeter>,
    control_capacity: ControlCapacity,
    commit: Mutex<()>,
    lab: Destinations,
    tasks: Mutex<TaskSet<()>>,
    admission: Arc<Admission>,
    stopping: AtomicBool,
    before_commit_stop: CancellationToken,
}

/// Explicit lifetime owners assembled before accepting HTTP configuration requests.
pub(crate) struct ConfigurationCoordinatorParams {
    pub activation_store: Arc<dyn ChannelActivationStore>,
    pub restoration: Arc<dyn ChannelRestoration>,
    pub writer: Arc<dyn ConfigurationWriter>,
    pub publication_store: Arc<dyn EngineeringPublicationStore>,
    pub commissioning: Arc<dyn CommissioningStore>,
    pub runtime: Arc<NGSouthwardManager>,
    pub collector: Arc<NGCollector>,
    /// The management observation owner when the application serves native capabilities.
    pub capabilities: Option<Arc<CapabilityOwner>>,
    pub bus: Arc<SouthwardDataBus>,
    pub settings: Arc<Southward>,
    pub engineering: Option<Arc<EngineeringService>>,
    /// Original engineering publication limits captured from the same startup source.
    pub publication_limits: EngineeringPublicationQuotaLimits,
    pub control_capacity: ControlCapacity,
    pub host_runtime: Handle,
    pub original: ByteBudget,
}

impl ConfigurationCoordinator {
    pub(crate) fn new(params: ConfigurationCoordinatorParams) -> NGResult<Arc<Self>> {
        let ConfigurationCoordinatorParams {
            activation_store,
            restoration,
            writer,
            publication_store,
            commissioning,
            runtime,
            collector,
            capabilities,
            bus,
            settings,
            engineering,
            publication_limits,
            control_capacity,
            host_runtime,
            original,
        } = params;
        publication_limits.validate()?;
        let tasks = TaskSet::new(&original, settings.configuration_max_pending())
            .map_err(|_| overloaded())?;
        Ok(Arc::new(Self {
            verification: OnceLock::new(),
            unconfirmed: OnceLock::new(),
            host_runtime,
            original,
            activation_store,
            restoration,
            writer,
            publication_store,
            commissioning,
            runtime,
            collector,
            capabilities,
            bus,
            settings,
            engineering,
            publications: Arc::new(PublicationMeter {
                limits: publication_limits,
                count: AtomicU64::new(0),
                bytes: AtomicU64::new(0),
            }),
            control_capacity,
            commit: Mutex::new(()),
            lab: Destinations::default(),
            tasks: Mutex::new(tasks),
            admission: Arc::new(Admission {
                owner_id: Uuid::new_v4(),
                state: StdMutex::new(AdmissionState::default()),
                refused_payload: AtomicU64::new(0),
            }),
            stopping: AtomicBool::new(false),
            before_commit_stop: CancellationToken::new(),
        }))
    }

    /// Read the actual original count and encoded-byte charges from one owner.
    pub(crate) fn quota_snapshot(&self) -> NGResult<SouthwardConfigurationQuotaSnapshot> {
        let current = self
            .admission
            .state
            .lock()
            .map_err(|_| NGError::ServiceUnavailable)?;
        let usage = |limit: usize, used: usize, peak: usize| QuotaUsage {
            limit: limit.into(),
            used: used.into(),
            peak: peak.into(),
            available: limit.saturating_sub(used).into(),
        };
        Ok(SouthwardConfigurationQuotaSnapshot {
            owner_id: self.admission.owner_id,
            policy_revision: QuotaAmount(1),
            sampled_at: Utc::now(),
            accepting: !self.stopping.load(Ordering::Acquire),
            pending: usage(
                self.settings.configuration_max_pending(),
                current.count,
                current.count_peak,
            ),
            bytes: usage(
                self.settings.configuration_max_pending_bytes(),
                current.bytes,
                current.bytes_peak,
            ),
            refused_pending: QuotaAmount(current.refused_count),
            refused_bytes: QuotaAmount(current.refused_bytes),
            refused_payload: QuotaAmount(self.admission.refused_payload.load(Ordering::Relaxed)),
        })
    }

    /// A form never queues its proposed command as a runtime change.
    pub(crate) async fn stage_edit(
        &self,
        change: ConfigurationChange,
        phase: EditPhase,
        context: &RequestInput<()>,
    ) -> NGResult<Assessed<Review>> {
        check_input(Some(context))?;
        let EditPhase::Propose { .. } = phase else {
            return Err(NGError::ConfigurationConflict(
                "expected an edit proposal".into(),
            ));
        };
        let actual = self.writer.affected_channels(&change).await?;
        if phase.basis().channels.keys().ne(actual.iter()) {
            return Err(NGError::ConfigurationConflict(
                "the selected channel scope has changed".into(),
            ));
        }
        let materials = self.prepare_change_materials(&change, &actual).await?;
        let mut permits = Vec::new();
        let mut runtime = ConfigurationChangeRuntime {
            coordinator: self,
            context,
            permits: &mut permits,
            materials,
            validated: Vec::new(),
        };
        let reply = self
            .writer
            .evaluate(
                ConfigurationWrite {
                    change,
                    phase,
                    original_channels: &actual,
                    control_capacity: &self.control_capacity,
                    receiving: context.storage_credit(),
                },
                &mut runtime,
            )
            .await?;
        match reply {
            Evaluation::Reviewed(review) => Ok(review),
            Evaluation::Committed(_) => Err(NGError::InvalidStateError(
                "a proposal reached the committing writer".into(),
            )),
        }
    }

    pub(crate) async fn apply(
        self: &Arc<Self>,
        change: RequestInput<ApprovedEdit>,
    ) -> RequestInput<NGResult<()>> {
        self.submit_input(change.map(Operation::Change)).await
    }

    /// Retry only the in-memory owner's confirmation. There is no fallback to activation.
    pub(crate) async fn confirm(self: &Arc<Self>, channel_id: i32, revision: u64) -> NGResult<()> {
        self.submit(Operation::Confirm {
            channel_id,
            revision,
        })
        .await
    }

    /// Retry the saved desired revision without manufacturing a new desired state.
    pub(crate) async fn reactivate(
        self: &Arc<Self>,
        channel_id: i32,
        expected_desired: u64,
    ) -> NGResult<()> {
        self.submit(Operation::Reactivate {
            channel_id,
            expected_desired,
        })
        .await
        .map(|_| ())
    }

    /// Return after old process statuses are durably Pending; owned recovery continues.
    pub(crate) async fn restore(self: &Arc<Self>, startup: StartupContext) -> NGResult<()> {
        startup.check()?;
        self.submit(Operation::Restore(startup)).await
    }

    fn reserve(&self, operation: &Operation) -> NGResult<AdmissionPermit> {
        if self.stopping.load(Ordering::Acquire) {
            return Err(stopping());
        }
        let mut counter = PayloadCounter {
            used: 0,
            limit: self.settings.configuration_max_pending_bytes(),
        };
        serde_json::to_writer(&mut counter, operation).map_err(|error| {
            let _ = self.admission.refused_payload.try_update(
                Ordering::Relaxed,
                Ordering::Relaxed,
                |value| Some(value.saturating_add(1)),
            );
            debug!(%error, "Configuration admission payload rejected");
            NGError::ServiceUnavailable
        })?;
        let mut state = self
            .admission
            .state
            .lock()
            .map_err(|_| NGError::Error("configuration admission is unavailable".into()))?;
        let bytes = state.bytes.checked_add(counter.used).ok_or_else(|| {
            state.refused_bytes = state.refused_bytes.saturating_add(1);
            overloaded()
        })?;
        if state.count >= self.settings.configuration_max_pending() {
            state.refused_count = state.refused_count.saturating_add(1);
            return Err(overloaded());
        }
        if bytes > self.settings.configuration_max_pending_bytes() {
            state.refused_bytes = state.refused_bytes.saturating_add(1);
            return Err(overloaded());
        }
        state.count += 1;
        state.bytes = bytes;
        state.count_peak = state.count_peak.max(state.count);
        state.bytes_peak = state.bytes_peak.max(bytes);
        Ok(AdmissionPermit {
            admission: Arc::clone(&self.admission),
            bytes: counter.used,
        })
    }

    async fn submit(self: &Arc<Self>, operation: Operation) -> NGResult<()> {
        let permit = self.reserve(&operation)?;
        let (reply, response) = oneshot::channel();
        {
            let mut tasks = self.tasks.lock().await;
            if self.stopping.load(Ordering::Acquire) {
                return Err(stopping());
            }
            while let Some(result) = tasks.try_join_next() {
                if let Err(error) = result {
                    error!(%error, "configuration worker ended unexpectedly");
                }
            }
            let coordinator = Arc::clone(self);
            tasks
                .try_spawn_on(&self.host_runtime, move || async move {
                    coordinator.run(operation, reply, permit).await;
                })
                .map_err(|_| overloaded())?;
        }
        response.await.map_err(|_| {
            NGError::Error(
                "configuration worker ended before replying; inspect persisted desired state"
                    .into(),
            )
        })?
    }

    /// The actual accepted worker owns both typed input and its outcome after HTTP leaves.
    async fn submit_input(
        self: &Arc<Self>,
        operation: RequestInput<Operation>,
    ) -> RequestInput<NGResult<()>> {
        if !operation
            .origin()
            .allocation_budget()
            .is_same_domain(&self.original)
        {
            return operation.map(|_| Err(stopping()));
        }
        if let Err(error) = check_input_origin(&**operation.origin()) {
            return operation.map(|_| Err(error));
        }
        let permit = match self.reserve(&operation) {
            Ok(permit) => permit,
            Err(error) => return operation.map(|_| Err(error)),
        };
        let (reply, response) = oneshot::channel();
        let failed = operation.context();
        {
            let mut tasks = self.tasks.lock().await;
            if self.stopping.load(Ordering::Acquire) {
                return operation.map(|_| Err(stopping()));
            }
            if let Err(error) = check_input_origin(&**operation.origin()) {
                return operation.map(|_| Err(error));
            }
            while let Some(result) = tasks.try_join_next() {
                if let Err(error) = result {
                    error!(%error, "configuration worker ended unexpectedly");
                }
            }
            let coordinator = Arc::clone(self);
            let context = operation.context();
            if tasks
                .try_spawn_on(&self.host_runtime, move || async move {
                    let result = operation
                        .then(|operation| async move {
                            coordinator.execute(operation, permit, Some(&context)).await
                        })
                        .await;
                    drop(reply.send(result));
                })
                .is_err()
            {
                return failed.map(|_| Err(overloaded()));
            }
        }
        match response.await {
            Ok(result) => result,
            Err(_) => failed.map(|_| {
                Err(NGError::Error(
                    "configuration worker ended before replying; inspect persisted desired state"
                        .into(),
                ))
            }),
        }
    }

    /// Internal recovery keeps its original early acknowledgement; data jobs share execution.
    async fn run(
        self: &Arc<Self>,
        operation: Operation,
        reply: Sender<NGResult<()>>,
        permit: AdmissionPermit,
    ) {
        if let Operation::Restore(startup) = operation {
            self.restore_owned(startup, reply).await;
            drop(permit);
        } else {
            let result = self.execute(operation, permit, None).await;
            if reply.send(result).is_err() {
                debug!("configuration worker completed after its caller disconnected");
            }
        }
    }

    /// Accepted data stays live through commit, activation and the typed reply.
    async fn execute(
        self: &Arc<Self>,
        operation: Operation,
        permit: AdmissionPermit,
        context: Option<&RequestInput<()>>,
    ) -> NGResult<()> {
        check_input(context)?;
        let result = match operation {
            Operation::ControlAccess(change) => {
                self.apply_grants(*change, context.ok_or(NGError::DataAdmission)?)
                    .await
            }
            Operation::Commission(approved) => {
                self.install_approved(*approved, context.ok_or(NGError::DataAdmission)?)
                    .await
            }
            Operation::Change(change) => match self
                .commit_change(change.command, context.ok_or(NGError::DataAdmission)?)
                .await
            {
                Ok(committed) => {
                    if let Some(change) = committed {
                        self.activate(change).await;
                    }
                    Ok(())
                }
                Err(error) => Err(error),
            },
            Operation::Confirm {
                channel_id,
                revision,
            } => self.retry_confirmation(channel_id, revision).await,
            Operation::Reactivate {
                channel_id,
                expected_desired,
            } => match self.commit_reactivation(channel_id, expected_desired).await {
                Ok(committed) => {
                    self.activate(committed).await;
                    Ok(())
                }
                Err(error) => {
                    if matches!(
                        error,
                        NGError::ConfigurationError(_)
                            | NGError::Material(_)
                            | NGError::Engineering(_)
                    ) {
                        self.fail_batch(
                            &BTreeMap::from([(channel_id, expected_desired)]),
                            &format!("recovery validation failed: {error}"),
                            FailureStage::RecoveryValidation,
                        )
                        .await;
                    }
                    Err(error)
                }
            },
            Operation::Restore(_) => Err(NGError::InvalidStateError(
                "startup recovery requires its original acknowledgement owner".into(),
            )),
        };
        if let Some(candidate) = self.unconfirmed.get().filter(|candidate| {
            result.as_ref().err().and_then(NGError::unconfirmed_write) == Some(candidate.receipt)
        }) {
            let _prior_permit = candidate.permit.set(permit);
        } else {
            drop(permit);
        }
        result
    }

    async fn channel_permits(
        &self,
        ids: &BTreeSet<i32>,
    ) -> NGResult<Vec<OwnedRwLockWriteGuard<ChannelGate>>> {
        let permits = self.exclusive_channels(ids).await?;
        for &id in ids {
            self.require_released_installation(id).await?;
        }
        Ok(permits)
    }

    async fn exclusive_channels(
        &self,
        ids: &BTreeSet<i32>,
    ) -> NGResult<Vec<OwnedRwLockWriteGuard<ChannelGate>>> {
        let mut permits = Vec::with_capacity(ids.len());
        for id in ids {
            let gate = self.runtime.runtime.index.channel_gate(*id);
            let permit = tokio::select! {
                biased;
                _ = self.before_commit_stop.cancelled() => return Err(stopping()),
                guard = gate.write_owned() => guard,
            };
            permits.push(permit);
        }
        Ok(permits)
    }

    /// One absolute budget covers the entire pre-transaction material stage.
    fn material_deadline(&self) -> NGResult<Instant> {
        Instant::now()
            .checked_add(Duration::from_millis(
                self.runtime.runtime.material_quota.prepare_timeout_ms(),
            ))
            .ok_or_else(|| {
                NGError::ConfigurationError("material preparation deadline overflow".into())
            })
    }

    async fn prepare_change_materials(
        &self,
        change: &ConfigurationChange,
        original: &BTreeSet<i32>,
    ) -> NGResult<BTreeMap<i32, Option<PreparedChannelMaterial>>> {
        let deadline = self.material_deadline()?;
        let channels = self.writer.material_inputs(change, original).await?;
        let mut materials = BTreeMap::new();
        for (id, channel) in channels {
            let value = self
                .runtime
                .prepare_channel_materials(channel, deadline, self.before_commit_stop.child_token())
                .await?;
            materials.insert(id, value);
        }
        Ok(materials)
    }

    async fn commit_change(
        &self,
        submission: Submission,
        context: &RequestInput<()>,
    ) -> NGResult<Option<CommittedChange>> {
        let Submission { change, approval } = submission;
        let original = self.writer.affected_channels(&change).await?;
        if approval.basis.channels.keys().ne(original.iter()) {
            return Err(NGError::ConfigurationConflict(
                "the acknowledged channel scope changed".into(),
            ));
        }
        let mut permits = self.channel_permits(&original).await?;
        let commit = tokio::select! {
            biased;
            _ = self.before_commit_stop.cancelled() => return Err(stopping()),
            guard = self.commit.lock() => guard,
        };
        if self.writer.affected_channels(&change).await? != original {
            return Err(NGError::ConfigurationConflict(
                "ownership changed while awaiting channel gates".into(),
            ));
        }
        // Compile native resources before acquiring the writer. Attach them to
        // the exact topology the repository stages under that fence.
        let materials = self.prepare_change_materials(&change, &original).await?;
        check_input(Some(context))?;
        let capacity = original.len().saturating_add(usize::from(matches!(
            &change,
            ConfigurationChange::CreateChannel(_)
        )));
        let mut runtime = ConfigurationChangeRuntime {
            coordinator: self,
            context,
            permits: &mut permits,
            materials,
            validated: Vec::with_capacity(capacity),
        };
        let extension = match approval.review.impact.channels.as_slice() {
            [target] if target.activation == Activation::InSession => {
                let prior = self
                    .runtime
                    .runtime
                    .index
                    .channels
                    .get(&target.channel_id)
                    .ok_or(NGError::ServiceUnavailable)?;
                let prior = prior.ingress.installed(prior.configuration_revision)?;
                if !prior.has_session() {
                    return Err(NGError::ConfigurationConflict(
                        "installed session closed".into(),
                    ));
                }
                Some(prior)
            }
            _ => None,
        };
        let publication = self.runtime.runtime.index.publication.lock().await;
        let committed = self
            .writer
            .evaluate(
                ConfigurationWrite {
                    change,
                    phase: EditPhase::Confirm(approval),
                    original_channels: &original,
                    control_capacity: &self.control_capacity,
                    receiving: context.storage_credit(),
                },
                &mut runtime,
            )
            .await;
        drop(publication);
        let ConfigurationChangeRuntime {
            validated,
            materials: _materials,
            ..
        } = runtime;
        let CommittedConfiguration {
            revisions,
            deleted,
            affected,
        } = match committed {
            Ok(Evaluation::Committed(value)) => value,
            Ok(Evaluation::Reviewed(_)) => {
                return Err(NGError::ConfigurationConflict(
                    "confirmed edit was not committed".into(),
                ))
            }
            Err(error) => {
                if let Some(receipt) = error.unconfirmed_write() {
                    self.quarantine(UnconfirmedConfiguration {
                        receipt,
                        _topology: HeldTopology::Change {
                            _validated: validated,
                            _materials,
                        },
                        _channel_guards: permits,
                        _input: Some(context.storage_credit().clone()),
                        permit: OnceLock::new(),
                    });
                }
                return Err(error);
            }
        };
        if validated.len() != revisions.len() {
            return Err(NGError::InvalidStateError(
                "committed configuration has a different activation footprint".into(),
            ));
        }
        let desired = validated
            .into_iter()
            .zip(revisions)
            .map(|(configuration, entry)| {
                if configuration.channel_id() != entry.channel_id {
                    return Err(NGError::InvalidStateError(
                        "committed configuration has an unexpected activation identity".into(),
                    ));
                }
                Ok(DesiredActivation {
                    configuration,
                    revision: entry.revision,
                })
            })
            .collect::<NGResult<Vec<_>>>()?;
        if let Some(expected) = extension {
            drop(commit);
            let [entry]: [DesiredActivation; 1] = desired
                .try_into()
                .map_err(|_| NGError::InvalidStateError("ambiguous in-session change".into()))?;
            self.install_extension(entry.configuration, entry.revision, expected)
                .await?;
            drop(permits);
            return Ok(None);
        }
        let revoke_errors = self.revoke_all(&affected);
        drop(commit);
        Ok(Some(CommittedChange {
            desired,
            deleted,
            affected,
            revoke_errors,
            channel_guards: permits,
        }))
    }

    async fn commit_reactivation(
        &self,
        channel_id: i32,
        expected: u64,
    ) -> NGResult<CommittedChange> {
        let ids = BTreeSet::from([channel_id]);
        let permits = self.channel_permits(&ids).await?;
        let commit = tokio::select! {
            biased;
            _ = self.before_commit_stop.cancelled() => return Err(stopping()),
            guard = self.commit.lock() => guard,
        };
        let material_channel = self.restoration.material_input(channel_id).await?;
        let deadline = self.material_deadline()?;
        if let Some(publication) = self.publication_store.current(channel_id).await? {
            if publication.desired_revision != expected.to_string() {
                return Err(NGError::ConfigurationConflict(
                    "desired revision changed before recovery".into(),
                ));
            }
            let engineering = self.engineering.as_ref().ok_or_else(|| {
                NGError::ConfigurationError("engineering original verification unavailable".into())
            })?;
            tokio::select! {
                biased;
                _ = self.before_commit_stop.cancelled() => return Err(stopping()),
                result = engineering.verify_publication_originals(channel_id, expected, deadline) => result?,
            }
        }
        let material = self
            .runtime
            .prepare_channel_materials(
                material_channel,
                deadline,
                self.before_commit_stop.child_token(),
            )
            .await?;
        let mut runtime = ChannelReactivation {
            coordinator: self,
            material,
            configuration: None,
        };
        if let Err(error) = self
            .restoration
            .prepare_reactivation(channel_id, expected, &mut runtime)
            .await
        {
            if let Some(receipt) = error.unconfirmed_write() {
                self.quarantine(UnconfirmedConfiguration {
                    receipt,
                    _topology: HeldTopology::Reactivation {
                        _configuration: runtime.configuration,
                        _material: runtime.material,
                    },
                    _channel_guards: permits,
                    _input: None,
                    permit: OnceLock::new(),
                });
            }
            return Err(error);
        }
        let configuration = runtime.configuration.ok_or_else(|| {
            NGError::InvalidStateError("committed recovery configuration is absent".into())
        })?;
        let affected = vec![channel_id];
        let revoke_errors = self.revoke_all(&affected);
        drop(commit);
        Ok(CommittedChange {
            desired: vec![DesiredActivation {
                configuration,
                revision: expected,
            }],
            deleted: Vec::new(),
            affected,
            revoke_errors,
            channel_guards: permits,
        })
    }

    fn revoke_all(&self, ids: &[i32]) -> Vec<String> {
        ids.iter()
            .filter_map(|id| {
                self.runtime.runtime.index.publish_grants(*id, None);
                self.runtime
                    .revoke_channel_ingress(*id)
                    .err()
                    .map(|error| format!("channel {id} ingress revocation failed: {error}"))
            })
            .collect()
    }

    async fn activate(&self, committed: CommittedChange) {
        let CommittedChange {
            desired,
            deleted,
            affected,
            mut revoke_errors,
            channel_guards,
        } = committed;
        let revisions = desired
            .iter()
            .map(|entry| (entry.configuration.channel_id(), entry.revision))
            .collect::<BTreeMap<_, _>>();
        let mut attempts = BTreeMap::new();
        for (id, revision) in &revisions {
            match self
                .activation_store
                .update(*id, *revision, ActivationUpdate::Activating)
                .await
            {
                Ok(attempt) => {
                    attempts.insert(*id, attempt);
                }
                Err(error) => revoke_errors.push(format!(
                    "channel {id} activation state could not be recorded: {error}"
                )),
            }
        }
        for id in &affected {
            if let Err(error) = self
                .bounded_runtime(self.collector.remove_channel(*id))
                .await
            {
                revoke_errors.push(format!(
                    "channel {id} previous collector could not stop: {error}"
                ));
            }
            if let Err(error) = self
                .bounded_runtime(self.runtime.stop_revoked_channel(*id))
                .await
            {
                revoke_errors.push(format!(
                    "channel {id} previous runtime could not stop: {error}"
                ));
            }
        }
        if !revoke_errors.is_empty() {
            self.fail_batch(
                &revisions,
                &revoke_errors.join("; "),
                FailureStage::Activation(&attempts),
            )
            .await;
            for id in &deleted {
                error!(channel_id = id, errors = ?revoke_errors, "Deleted configuration remains fenced; runtime teardown failed");
            }
            return;
        }
        if !deleted.is_empty() {
            let install_guard = self.runtime.runtime.index.install.write().await;
            if let Err(error) = self.runtime.remove_revoked_channels(&deleted) {
                error!(channels = ?deleted, %error, "Deleted configuration remains fenced; runtime removal failed");
            }
            drop(install_guard);
        }
        let mut prepared = Vec::with_capacity(desired.len());
        for entry in desired {
            let id = entry.configuration.channel_id();
            match self
                .bounded_runtime(self.runtime.prepare_channel_activation(
                    entry.configuration,
                    entry.revision,
                    &self.bus,
                ))
                .await
            {
                Ok(activation) => prepared.push(activation),
                Err(error) => {
                    let cleanup = self.discard(prepared).await;
                    self.fail_batch(
                        &revisions,
                        &format!("channel {id} preparation failed: {error}{cleanup}"),
                        FailureStage::Activation(&attempts),
                    )
                    .await;
                    return;
                }
            }
        }
        let installed = {
            let install_guard = self.runtime.runtime.index.install.write().await;
            let result = self
                .runtime
                .validate_install_batch(prepared)
                .and_then(|validated| self.runtime.install_channel_activations(validated));
            drop(install_guard);
            result
        };
        let installed = match installed {
            Ok(installed) => installed,
            Err(rejected) => {
                let cleanup = self.discard(rejected.prepared).await;
                self.fail_batch(
                    &revisions,
                    &format!("runtime installation failed: {}{cleanup}", rejected.error),
                    FailureStage::Activation(&attempts),
                )
                .await;
                return;
            }
        };
        for id in installed {
            let Some(revision) = revisions.get(&id).copied() else {
                error!(
                    channel_id = id,
                    "Installed channel had no committed revision"
                );
                continue;
            };
            let Some(&attempt) = attempts.get(&id) else {
                error!(
                    channel_id = id,
                    "installed channel lacks an activation owner"
                );
                continue;
            };
            if let Some(capabilities) = &self.capabilities {
                match capabilities.capture_boot_certificate(id, revision).await {
                    Ok(()) => {}
                    Err(error) => {
                        warn!(channel_id = id, revision, %error, "Could not retain the configured public certificate")
                    }
                }
            }
            let ready = self.arm_installed(attempt).await;
            let outcome = self
                .bounded_runtime(
                    self.runtime
                        .start_activated_channel(id, self.settings.start_timeout_ms()),
                )
                .await;
            let result = match outcome {
                Ok(ChannelActivationState::Ready) => match self.collector.add_channel(id).await {
                    Ok(()) => {
                        if let Err(cause) = self.confirm_installation(attempt, None, ready).await {
                            error!(channel_id=id, revision, %cause, "Installed activation remains fenced");
                        }
                        continue;
                    }
                    Err(error) => Err(error),
                },
                Ok(ChannelActivationState::Disabled) => self
                    .activation_store
                    .update(id, revision, ActivationUpdate::Disabled(attempt))
                    .await
                    .map(|_| ())
                    .map_err(NGError::from),
                Err(error) => Err(error),
            };
            if let Err(error) = result {
                let revoke = self.runtime.revoke_channel_ingress(id);
                let collect = self
                    .bounded_runtime(self.collector.remove_channel(id))
                    .await;
                let stop = self
                    .bounded_runtime(self.runtime.stop_revoked_channel(id))
                    .await;
                let details = format!(
                    "activation failed: {error}; revoke={revoke:?}; collect={collect:?}; stop={stop:?}"
                );
                self.fail_batch(
                    &BTreeMap::from([(id, revision)]),
                    &details,
                    FailureStage::Activation(&attempts),
                )
                .await;
            }
        }
        self.bus.notify_lifecycle();
        drop(channel_guards);
    }

    async fn bounded_runtime<T>(&self, future: impl Future<Output = NGResult<T>>) -> NGResult<T> {
        let timeout_ms = self.settings.start_timeout_ms();
        timeout(Duration::from_millis(timeout_ms), future)
            .await
            .map_err(|_| IoError::new(
                StdErrorKind::TimedOut,
                format!("southward runtime stage exceeded general.southward.start_timeout_ms ({timeout_ms} ms)"),
            ))?
    }

    async fn discard(&self, prepared: Vec<PreparedChannelActivation>) -> String {
        match self
            .runtime
            .discard_prepared_channel_activations(prepared)
            .await
        {
            Ok(()) => String::new(),
            Err(error) => format!("; prepared driver cleanup failed: {error}"),
        }
    }

    async fn fail_batch(
        &self,
        revisions: &BTreeMap<i32, u64>,
        reason: &str,
        stage: FailureStage<'_>,
    ) {
        let summary = diagnostic(reason);
        for (id, revision) in revisions {
            // Only the committed activation still holds the per-channel gates.
            if matches!(stage, FailureStage::Activation(_)) {
                if let Err(error) = self
                    .runtime
                    .record_activation_failure(*id, *revision, &summary)
                {
                    error!(channel_id = id, desired_revision = revision, %error, "Could not record the fenced activation failure in runtime state");
                }
            }
            if let Err(error) = self
                .activation_store
                .update(
                    *id,
                    *revision,
                    match &stage {
                        FailureStage::Activation(attempts) => attempts
                            .get(id)
                            .map_or(ActivationUpdate::Invalid(&summary), |&attempt| {
                                ActivationUpdate::Failed(attempt, &summary)
                            }),
                        FailureStage::RecoveryValidation => ActivationUpdate::Invalid(&summary),
                    },
                )
                .await
            {
                error!(channel_id = id, desired_revision = revision, %error, %summary, "Activation failed and its failure state could not be persisted");
            } else {
                error!(channel_id = id, desired_revision = revision, %summary, "Desired configuration committed but activation failed");
            }
        }
        self.bus.notify_lifecycle();
    }

    async fn restore_owned(self: &Arc<Self>, startup: StartupContext, reply: Sender<NGResult<()>>) {
        let initialization = async {
            let _commit = self.commit.lock().await;
            self.restoration.prepare_startup(&startup).await
        }
        .await;
        let revisions = match initialization {
            Ok(revisions) => revisions,
            Err(error) => {
                let _ = reply.send(Err(error));
                return;
            }
        };
        if reply.send(Ok(())).is_err() {
            debug!("configuration restore continues after startup caller disconnected");
        }
        // Recovery stays owned by this task; API service is already available.
        // A failing IED does not prevent other channels or the web UI from starting.
        for PendingRevision {
            channel_id: id,
            revision,
        } in revisions
        {
            if self.before_commit_stop.is_cancelled() {
                break;
            }
            match self.commit_reactivation(id, revision).await {
                Ok(committed) => self.activate(committed).await,
                Err(error) => {
                    if !self.before_commit_stop.is_cancelled() {
                        self.fail_batch(
                            &BTreeMap::from([(id, revision)]),
                            &format!("startup recovery failed: {error}"),
                            FailureStage::RecoveryValidation,
                        )
                        .await;
                    }
                }
            }
        }
    }

    /// Cancel only work that has not committed; join every committed activation.
    fn quarantine(&self, candidate: UnconfirmedConfiguration) {
        self.stopping.store(true, Ordering::Release);
        self.before_commit_stop.cancel();
        let _prior_unknown = self.unconfirmed.set(candidate);
    }

    /// Fence new tasks without interrupting an already admitted configuration owner.
    pub(crate) fn close_admission(&self) {
        self.stopping.store(true, Ordering::Release);
    }

    pub(crate) async fn shutdown(&self) -> NGResult<()> {
        self.close_admission();
        self.before_commit_stop.cancel();
        let mut tasks = self.tasks.lock().await;
        let mut errors = Vec::new();
        while let Some(result) = tasks.join_next().await {
            if let Err(error) = result {
                errors.push(error.to_string());
            }
        }
        tasks.close().map_err(|_| stopping())?;
        if let Some(unconfirmed) = self.unconfirmed.get() {
            errors.push(format!(
                "configuration write {} needs durable recovery",
                unconfirmed.receipt
            ));
        }
        if errors.is_empty() {
            Ok(())
        } else {
            Err(NGError::Error(format!(
                "configuration workers failed during shutdown: {}",
                errors.join("; ")
            )))
        }
    }
}

fn stopping() -> NGError {
    NGError::InvalidStateError("configuration coordinator is shutting down".into())
}
fn overloaded() -> NGError {
    NGError::ServiceUnavailable
}

fn diagnostic(reason: &str) -> String {
    let reason = reason.trim();
    let mut end = reason.len().min(MAX_ACTIVATION_ERROR_BYTES);
    while !reason.is_char_boundary(end) {
        end -= 1;
    }
    if end == reason.len() {
        return if reason.is_empty() {
            "activation failed without a diagnostic".into()
        } else {
            reason.to_owned()
        };
    }
    let suffix = " [truncated]";
    end = MAX_ACTIVATION_ERROR_BYTES - suffix.len();
    while !reason.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}{suffix}", &reason[..end])
}

pub(crate) struct PayloadCounter {
    pub(crate) used: usize,
    pub(crate) limit: usize,
}
impl Write for PayloadCounter {
    fn write(&mut self, bytes: &[u8]) -> StdResult<usize> {
        self.used = self
            .used
            .checked_add(bytes.len())
            .filter(|used| *used <= self.limit)
            .ok_or_else(|| {
                IoError::other("configuration request exceeds its serialized byte budget")
            })?;
        Ok(bytes.len())
    }
    fn flush(&mut self) -> StdResult<()> {
        Ok(())
    }
}

#[cfg(test)]
#[path = "../../tests/unit/configuration/mod.rs"]
mod tests;

/// Original request time and authority fence precede transactional publication.
fn check_input(context: Option<&RequestInput<()>>) -> NGResult<()> {
    if let Some(context) = context {
        check_input_origin(&**context.origin())?;
    }
    Ok(())
}

/// Preserve the original deadline error across each coordinator admission fence.
fn check_input_origin(origin: &dyn RequestOrigin) -> NGResult<()> {
    origin.check().map_err(|error| match error.kind() {
        StdErrorKind::TimedOut => NGError::IoError(error),
        _ => stopping(),
    })
}
