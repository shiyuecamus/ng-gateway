//! Persist desired topology transactionally, then activate fenced runtime generations.

use crate::{
    collector::NGCollector,
    engineering::service::EngineeringService,
    southward::{
        bus::SouthwardDataBus,
        topology::{
            ChannelActivationState, PreparedChannelActivation, ValidatedChannelConfiguration,
        },
        NGSouthwardManager,
    },
};
use chrono::Utc;
use dashmap::DashMap;
use fallible_collections::FallibleBox;
use ng_gateway_error::{NGError, NGResult};
use ng_gateway_models::web::input::RequestInput;
use ng_gateway_models::{
    domain::{
        channel::NewChannel,
        control::ControlCapacity,
        resource_quota::{
            southward_configuration::SouthwardConfigurationQuotaSnapshot, QuotaAmount, QuotaUsage,
        },
    },
    entities::channel_configuration::MAX_ACTIVATION_ERROR_BYTES,
    enums::common::Status,
    settings::{EngineeringPublicationQuotaLimits, Southward},
};
use ng_gateway_repository::{
    channel_configuration::ChannelConfigurationRepository,
    configuration_change::{all_channel_ids, load_channels, ConfigurationChange},
    control_authority::ControlAuthorityRepository,
    engineering_publication::EngineeringPublicationRepository,
};
use ng_gateway_runtime::admission::{task::TaskSet, ByteBudget};
use sea_orm::{DatabaseConnection, SqliteTransactionMode, TransactionOptions, TransactionTrait};
use serde::Serialize;
use std::{
    collections::{BTreeMap, BTreeSet},
    future::Future,
    io::{self, Write},
    sync::{
        atomic::{AtomicBool, AtomicU64, Ordering},
        Arc, Mutex as StdMutex,
    },
    time::Duration,
};
use tokio::{
    sync::{oneshot, Mutex, OwnedRwLockWriteGuard, RwLock},
    time::timeout,
};
use tokio_util::sync::CancellationToken;
use tracing::{debug, error};
use uuid::Uuid;

pub(crate) mod publication;

use ng_gateway_models::domain::engineering_publication::PublicationReceipt;
use publication::PreparedPublication;

/// Configuration changes, writes and actions share the same per-channel owner.
#[derive(Default)]
pub(crate) struct ChannelOperationGates {
    channels: DashMap<i32, Arc<RwLock<()>>>,
}

impl ChannelOperationGates {
    pub(crate) fn lock_for(&self, channel_id: i32) -> Arc<RwLock<()>> {
        Arc::clone(
            self.channels
                .entry(channel_id)
                .or_insert_with(|| Arc::new(RwLock::new(())))
                .value(),
        )
    }
}

#[derive(Serialize)]
enum Operation {
    Change(ConfigurationChange),
    Publish(Box<PreparedPublication>),
    Reactivate {
        channel_id: i32,
        expected_desired: u64,
    },
    Restore,
}

enum OperationReply {
    Applied,
    Published(Box<PublicationReceipt>),
}

enum FailureStage {
    RecoveryValidation,
    Activation,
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

struct CommittedChange {
    desired: Vec<DesiredActivation>,
    deleted: Vec<i32>,
    affected: Vec<i32>,
    revoke_errors: Vec<String>,
    // The owned worker holds these through the final durable activation outcome.
    channel_guards: Vec<OwnedRwLockWriteGuard<()>>,
}

/// Owned mutation work survives an HTTP caller dropping its response future.
pub(crate) struct ConfigurationCoordinator {
    host_runtime: tokio::runtime::Handle,
    original: ByteBudget,
    db: DatabaseConnection,
    runtime: Arc<NGSouthwardManager>,
    collector: Arc<NGCollector>,
    bus: Arc<SouthwardDataBus>,
    gates: Arc<ChannelOperationGates>,
    settings: Arc<Southward>,
    engineering: Option<Arc<EngineeringService>>,
    /// Durable policy of the coordinator that commits reviewed publications.
    publication_limits: EngineeringPublicationQuotaLimits,
    publication_count_refusals: AtomicU64,
    publication_byte_refusals: AtomicU64,
    control_capacity: ControlCapacity,
    commit: Mutex<()>,
    install: Mutex<()>,
    tasks: Mutex<TaskSet<()>>,
    admission: Arc<Admission>,
    stopping: AtomicBool,
    before_commit_stop: CancellationToken,
}

/// Explicit lifetime owners assembled before accepting HTTP configuration requests.
pub(crate) struct ConfigurationCoordinatorParams {
    pub db: DatabaseConnection,
    pub runtime: Arc<NGSouthwardManager>,
    pub collector: Arc<NGCollector>,
    pub bus: Arc<SouthwardDataBus>,
    pub gates: Arc<ChannelOperationGates>,
    pub settings: Arc<Southward>,
    pub engineering: Option<Arc<EngineeringService>>,
    /// Original engineering publication limits captured from the same startup source.
    pub publication_limits: EngineeringPublicationQuotaLimits,
    pub control_capacity: ControlCapacity,
    pub host_runtime: tokio::runtime::Handle,
    pub original: ByteBudget,
}

impl ConfigurationCoordinator {
    pub(crate) fn new(params: ConfigurationCoordinatorParams) -> NGResult<Arc<Self>> {
        let ConfigurationCoordinatorParams {
            db,
            runtime,
            collector,
            bus,
            gates,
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
            host_runtime,
            original,
            db,
            runtime,
            collector,
            bus,
            gates,
            settings,
            engineering,
            publication_limits,
            publication_count_refusals: AtomicU64::new(0),
            publication_byte_refusals: AtomicU64::new(0),
            control_capacity,
            commit: Mutex::new(()),
            install: Mutex::new(()),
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

    pub(crate) async fn apply(
        self: &Arc<Self>,
        change: RequestInput<ConfigurationChange>,
    ) -> RequestInput<NGResult<()>> {
        self.submit_input(change.map(Operation::Change))
            .await
            .map(|result| result.map(|_| ()))
    }

    pub(crate) async fn publish(
        self: &Arc<Self>,
        proposal: RequestInput<PreparedPublication>,
    ) -> RequestInput<NGResult<PublicationReceipt>> {
        let operation = match proposal.boxed().transpose() {
            Ok(proposal) => proposal.map(Operation::Publish),
            Err(error) => return error.map(|_| Err(overloaded())),
        };
        self.submit_input(operation)
            .await
            .map(|reply| match reply? {
                OperationReply::Published(receipt) => Ok(*receipt),
                OperationReply::Applied => Err(NGError::InvalidStateError(
                    "publication worker returned another operation's reply".into(),
                )),
            })
    }

    pub(crate) async fn create_channel(
        self: &Arc<Self>,
        channel: RequestInput<NewChannel>,
    ) -> RequestInput<NGResult<()>> {
        match channel
            .boxed()
            .map(|result| {
                result
                    .map(ConfigurationChange::CreateChannel)
                    .map_err(|_| overloaded())
            })
            .transpose()
        {
            Ok(change) => self.apply(change).await,
            Err(error) => error.map(Err),
        }
    }

    /// Deletion keeps its actual request receipt through mutation and the final response.
    pub(crate) async fn delete_channel(
        self: &Arc<Self>,
        channel_id: RequestInput<i32>,
    ) -> RequestInput<NGResult<()>> {
        self.apply(channel_id.map(ConfigurationChange::DeleteChannel))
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
    pub(crate) async fn restore(self: &Arc<Self>) -> NGResult<()> {
        self.submit(Operation::Restore).await.map(|_| ())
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

    async fn submit(self: &Arc<Self>, operation: Operation) -> NGResult<OperationReply> {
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
    ) -> RequestInput<NGResult<OperationReply>> {
        if !operation
            .origin()
            .allocation_budget()
            .is_same_domain(&self.original)
            || operation.check().is_err()
        {
            return operation.map(|_| Err(stopping()));
        }
        let permit = match self.reserve(&operation) {
            Ok(permit) => permit,
            Err(error) => return operation.map(|_| Err(error)),
        };
        let (reply, response) = oneshot::channel();
        let failed = operation.context();
        {
            let mut tasks = self.tasks.lock().await;
            if self.stopping.load(Ordering::Acquire) || operation.check().is_err() {
                return operation.map(|_| Err(stopping()));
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
        reply: oneshot::Sender<NGResult<OperationReply>>,
        permit: AdmissionPermit,
    ) {
        if matches!(operation, Operation::Restore) {
            self.restore_owned(reply).await;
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
    ) -> NGResult<OperationReply> {
        check_input(context)?;
        let result = match operation {
            Operation::Publish(proposal) => {
                if let (Some(context), Some(contract)) =
                    (context, proposal.request.acquisition.contract())
                {
                    context
                        .reserve(contract.retained_bytes().map_err(|_| overloaded())?)
                        .map_err(|_| overloaded())?;
                }
                let contract = proposal.request.acquisition.contract().cloned();
                match self.commit_publication(*proposal, context).await {
                    Ok((mut committed, publication)) => {
                        let guards = std::mem::take(&mut committed.channel_guards);
                        self.activate(committed).await;
                        let row =
                            ChannelConfigurationRepository::get(&self.db, publication.channel_id)
                                .await
                                .map_err(configuration_error)?
                                .ok_or_else(|| {
                                    NGError::InvalidStateError(
                                        "committed engineering configuration is absent".into(),
                                    )
                                })?;
                        let configuration =
                            ng_gateway_models::domain::configuration::ConfigurationView::try_from(
                                &row,
                            )
                            .map_err(NGError::from)?;
                        if let Some(context) = context {
                            context
                                .reserve(std::alloc::Layout::new::<PublicationReceipt>().size())
                                .map_err(|_| overloaded())?;
                        }
                        let receipt = <Box<PublicationReceipt> as FallibleBox<_>>::try_new(
                            PublicationReceipt {
                                publication,
                                configuration,
                                contract,
                            },
                        )
                        .map_err(|_| overloaded())?;
                        drop(guards);
                        Ok(OperationReply::Published(receipt))
                    }
                    Err(error) => Err(error),
                }
            }
            Operation::Change(change) => match self
                .commit_change(change, context.ok_or(NGError::DataAdmission)?)
                .await
            {
                Ok(committed) => {
                    self.activate(committed).await;
                    Ok(OperationReply::Applied)
                }
                Err(error) => Err(error),
            },
            Operation::Reactivate {
                channel_id,
                expected_desired,
            } => match self.commit_reactivation(channel_id, expected_desired).await {
                Ok(committed) => {
                    self.activate(committed).await;
                    Ok(OperationReply::Applied)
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
            Operation::Restore => Err(NGError::InvalidStateError(
                "startup recovery requires its original acknowledgement owner".into(),
            )),
        };
        drop(permit);
        result
    }

    async fn channel_permits(
        &self,
        ids: &BTreeSet<i32>,
    ) -> NGResult<Vec<OwnedRwLockWriteGuard<()>>> {
        let mut permits = Vec::with_capacity(ids.len());
        for id in ids {
            let gate = self.gates.lock_for(*id);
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
    fn material_deadline(&self) -> NGResult<std::time::Instant> {
        std::time::Instant::now()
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
    ) -> NGResult<BTreeMap<i32, Option<ng_gateway_sdk::southward::preparation::Prepared>>> {
        let deadline = self.material_deadline()?;
        let mut channels = load_channels(&self.db, original)
            .await?
            .into_iter()
            .map(|topology| (topology.channel.id, topology.channel))
            .collect::<BTreeMap<_, _>>();
        match change {
            ConfigurationChange::CreateChannel(value) => {
                channels.insert(
                    0,
                    ng_gateway_models::entities::channel::Model {
                        id: 1,
                        driver_id: value.driver_id,
                        name: value.name.clone(),
                        collection_type: value.collection_type,
                        period: value.period,
                        report_type: value.report_type,
                        status: Status::Disabled,
                        connection_policy: serde_json::to_value(&value.connection_policy)?,
                        driver_config: value.driver_config.clone(),
                    },
                );
            }
            ConfigurationChange::UpdateChannel(value) => {
                let channel = channels.get_mut(&value.id).ok_or_else(|| {
                    NGError::ConfigurationError("update channel is absent".into())
                })?;
                channel.driver_id = value.driver_id;
                channel.name.clone_from(&value.name);
                channel.collection_type = value.collection_type;
                channel.period = value.period;
                channel.report_type = value.report_type;
                channel.connection_policy = serde_json::to_value(&value.connection_policy)?;
                channel.driver_config.clone_from(&value.driver_config);
            }
            ConfigurationChange::DeleteChannel(id) => {
                channels.remove(id);
            }
            _ => {}
        }
        let mut materials = BTreeMap::new();
        for (id, channel) in channels {
            let value = self
                .runtime
                .prepare_channel_materials(
                    &channel,
                    deadline,
                    self.before_commit_stop.child_token(),
                )
                .await?;
            materials.insert(id, value);
        }
        Ok(materials)
    }

    async fn commit_change(
        &self,
        change: ConfigurationChange,
        context: &RequestInput<()>,
    ) -> NGResult<CommittedChange> {
        let original = change.affected_channels(&self.db).await?;
        let mut permits = self.channel_permits(&original).await?;
        let commit = tokio::select! {
            biased;
            _ = self.before_commit_stop.cancelled() => return Err(stopping()),
            guard = self.commit.lock() => guard,
        };
        if change.affected_channels(&self.db).await? != original {
            return Err(NGError::ConfigurationConflict(
                "ownership changed while awaiting channel gates".into(),
            ));
        }
        // Owned material IO completes before acquiring the SQLite writer. The same
        // compiled resources are attached to the validated post-mutation topology.
        let materials = self.prepare_change_materials(&change, &original).await?;
        check_input(Some(context))?;
        // Reserve the writer before reading the topology snapshot: a deferred
        // read-to-write upgrade cannot wait safely behind another SQLite writer.
        let transaction = self
            .db
            .begin_with_options(TransactionOptions {
                sqlite_transaction_mode: Some(SqliteTransactionMode::Immediate),
                ..TransactionOptions::default()
            })
            .await?;
        let plan = async {
            // Acquire the same SQLite writer fence as durable control admission before
            // reading physical aliases. Channel gates alone cannot cover other routes.
            let routes = ControlAuthorityRepository::guard_configuration_channels(
                &transaction,
                &original,
                context.storage_credit(),
            )
            .await
            .map_err(|error| error.into_received_configuration_error(context.storage_credit()))?;
            if change.affected_channels(&transaction).await? != original {
                return Err(NGError::ConfigurationConflict(
                    "ownership changed before the transaction snapshot".into(),
                ));
            }
            let removed_routes = change.removed_route_devices(&transaction).await?;
            ControlAuthorityRepository::remove_routes(
                &transaction,
                &removed_routes,
                "system:configuration-coordinator",
                "Device route removed by a committed topology change",
                &self.control_capacity,
                context.storage_credit(),
            )
            .await
            .map_err(|error| error.into_received_configuration_error(context.storage_credit()))?;
            let mutation = change.apply(&transaction).await?;
            ControlAuthorityRepository::invalidate_changed_configuration_routes(
                &transaction,
                &routes,
                "system:configuration-coordinator",
                &self.control_capacity,
                context.storage_credit(),
            )
            .await
            .map_err(|error| error.into_received_configuration_error(context.storage_credit()))?;
            let mut affected = original.clone();
            for id in &mutation.created_channels {
                // Creation has no discoverable ID before INSERT. Never wait for
                // a runtime gate while holding a SQLite transaction.
                let permit = self.gates.lock_for(*id).try_write_owned().map_err(|_| {
                    NGError::ConfigurationConflict(format!(
                        "new channel {id} already has an operation owner"
                    ))
                })?;
                permits.push(permit);
                affected.insert(*id);
                ChannelConfigurationRepository::insert_initial(&transaction, *id)
                    .await
                    .map_err(configuration_error)?;
            }
            let remaining = affected
                .difference(&mutation.deleted_channels)
                .copied()
                .collect::<BTreeSet<_>>();
            let desired = self
                .validate_desired(
                    &transaction,
                    &remaining,
                    &mutation.created_channels,
                    &materials,
                )
                .await?;
            check_input(Some(context))?;
            if self.before_commit_stop.is_cancelled() {
                return Err(stopping());
            }
            Ok((
                desired,
                mutation.deleted_channels.into_iter().collect::<Vec<_>>(),
                affected.into_iter().collect::<Vec<_>>(),
            ))
        }
        .await;
        let (desired, deleted, affected) = match plan {
            Ok(plan) => plan,
            Err(error) => {
                transaction.rollback().await?;
                return Err(error);
            }
        };
        transaction.commit().await?;
        let revoke_errors = self.revoke_all(&affected);
        drop(commit);
        Ok(CommittedChange {
            desired,
            deleted,
            affected,
            revoke_errors,
            channel_guards: permits,
        })
    }

    /// Both ordinary changes and engineering publication validate every row before advancing revisions.
    async fn validate_desired(
        &self,
        transaction: &sea_orm::DatabaseTransaction,
        remaining: &BTreeSet<i32>,
        created: &BTreeSet<i32>,
        materials: &BTreeMap<i32, Option<ng_gateway_sdk::southward::preparation::Prepared>>,
    ) -> NGResult<Vec<DesiredActivation>> {
        let topology = load_channels(transaction, remaining).await?;
        let mut validated = Vec::with_capacity(topology.len());
        for channel in topology {
            let mut configuration = self
                .runtime
                .validate_channel_configuration(&channel.channel, &channel.devices)
                .map_err(|error| NGError::ConfigurationError(error.to_string()))?;
            let key = if created.contains(&channel.channel.id) {
                0
            } else {
                channel.channel.id
            };
            let material = materials.get(&key).ok_or_else(|| {
                NGError::ConfigurationError("channel material preparation is absent".into())
            })?;
            configuration.attach_materials(material.clone())?;
            validated.push(configuration);
        }
        let mut desired = Vec::with_capacity(validated.len());
        for configuration in validated {
            let id = configuration.channel_id();
            let previous = ChannelConfigurationRepository::get(transaction, id)
                .await
                .map_err(configuration_error)?
                .ok_or_else(|| {
                    NGError::Error(format!("configuration state missing for channel {id}"))
                })?;
            let revision = if created.contains(&id) {
                previous.desired_revision_value()?
            } else {
                ChannelConfigurationRepository::advance(
                    transaction,
                    id,
                    previous.desired_revision_value()?,
                )
                .await
                .map_err(configuration_error)?
                .desired_revision_value()?
            };
            desired.push(DesiredActivation {
                configuration,
                revision,
            });
        }
        Ok(desired)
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
        let material_channel = load_channels(&self.db, &ids)
            .await?
            .pop()
            .ok_or_else(|| NGError::ConfigurationError("recovery channel is absent".into()))?;
        let deadline = self.material_deadline()?;
        if let Some(publication) =
            EngineeringPublicationRepository::current(&self.db, channel_id).await?
        {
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
                &material_channel.channel,
                deadline,
                self.before_commit_stop.child_token(),
            )
            .await?;
        // Reserve the writer before reading the topology snapshot: a deferred
        // read-to-write upgrade cannot wait safely behind another SQLite writer.
        let transaction = self
            .db
            .begin_with_options(TransactionOptions {
                sqlite_transaction_mode: Some(SqliteTransactionMode::Immediate),
                ..TransactionOptions::default()
            })
            .await?;
        let plan = async {
            let state = ChannelConfigurationRepository::get(&transaction, channel_id)
                .await
                .map_err(configuration_error)?
                .ok_or_else(|| {
                    NGError::Error(format!(
                        "configuration state missing for channel {channel_id}"
                    ))
                })?;
            if state.desired_revision_value()? != expected {
                return Err(NGError::ConfigurationConflict(
                    "desired revision changed before recovery".into(),
                ));
            }
            let mut topology = load_channels(&transaction, &ids).await?;
            let channel = topology
                .pop()
                .ok_or_else(|| NGError::Error("recovery channel is absent".into()))?;
            let mut configuration = self
                .runtime
                .validate_channel_configuration(&channel.channel, &channel.devices)
                .map_err(|error| NGError::ConfigurationError(error.to_string()))?;
            configuration.attach_materials(material)?;
            ChannelConfigurationRepository::mark_activating(&transaction, channel_id, expected)
                .await
                .map_err(configuration_error)?;
            if self.before_commit_stop.is_cancelled() {
                return Err(stopping());
            }
            Ok(configuration)
        }
        .await;
        let configuration = match plan {
            Ok(configuration) => configuration,
            Err(error) => {
                transaction.rollback().await?;
                return Err(error);
            }
        };
        transaction.commit().await?;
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
        for (id, revision) in &revisions {
            if let Err(error) =
                ChannelConfigurationRepository::mark_activating(&self.db, *id, *revision).await
            {
                revoke_errors.push(format!(
                    "channel {id} activation state could not be recorded: {error}"
                ));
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
                FailureStage::Activation,
            )
            .await;
            for id in &deleted {
                error!(channel_id = id, errors = ?revoke_errors, "Deleted configuration remains fenced; runtime teardown failed");
            }
            return;
        }
        if !deleted.is_empty() {
            let install_guard = self.install.lock().await;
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
                        FailureStage::Activation,
                    )
                    .await;
                    return;
                }
            }
        }
        let installed = {
            let install_guard = self.install.lock().await;
            let result = match self.runtime.validate_install_batch(prepared) {
                Ok(validated) => Ok(self.runtime.install_channel_activations(validated)),
                Err(rejected) => Err(rejected),
            };
            drop(install_guard);
            result
        };
        let installed = match installed {
            Ok(installed) => installed,
            Err(rejected) => {
                let cleanup = self.discard(rejected.prepared).await;
                self.fail_batch(
                    &revisions,
                    &format!(
                        "runtime installation preflight failed: {}{cleanup}",
                        rejected.error
                    ),
                    FailureStage::Activation,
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
            let outcome = self
                .bounded_runtime(
                    self.runtime
                        .start_activated_channel(id, self.settings.start_timeout_ms()),
                )
                .await;
            let result = match outcome {
                Ok(ChannelActivationState::Ready) => match self.collector.add_channel(id).await {
                    Ok(()) => ChannelConfigurationRepository::mark_active(&self.db, id, revision)
                        .await
                        .map(|_| ())
                        .map_err(configuration_error),
                    Err(error) => Err(error),
                },
                Ok(ChannelActivationState::Disabled) => {
                    ChannelConfigurationRepository::mark_disabled(&self.db, id, revision)
                        .await
                        .map(|_| ())
                        .map_err(configuration_error)
                }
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
                    FailureStage::Activation,
                )
                .await;
            }
        }
        self.bus.notify_lifecycle();
        drop(channel_guards);
    }

    async fn bounded_runtime<T>(&self, future: impl Future<Output = NGResult<T>>) -> NGResult<T> {
        let budget = Duration::from_millis(self.settings.start_timeout_ms());
        timeout(budget, future)
            .await
            .map_err(|_| NGError::Timeout(budget))?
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

    async fn fail_batch(&self, revisions: &BTreeMap<i32, u64>, reason: &str, stage: FailureStage) {
        let summary = diagnostic(reason);
        for (id, revision) in revisions {
            // Only the committed activation still holds the per-channel gates.
            if matches!(stage, FailureStage::Activation) {
                if let Err(error) = self
                    .runtime
                    .record_activation_failure(*id, *revision, &summary)
                {
                    error!(channel_id = id, desired_revision = revision, %error, "Could not record the fenced activation failure in runtime state");
                }
            }
            if let Err(error) =
                ChannelConfigurationRepository::mark_failed(&self.db, *id, *revision, &summary)
                    .await
            {
                error!(channel_id = id, desired_revision = revision, %error, %summary, "Activation failed and its failure state could not be persisted");
            } else {
                error!(channel_id = id, desired_revision = revision, %summary, "Desired configuration committed but activation failed");
            }
        }
        self.bus.notify_lifecycle();
    }

    async fn restore_owned(self: &Arc<Self>, reply: oneshot::Sender<NGResult<OperationReply>>) {
        let initialization = async {
            let commit_guard = self.commit.lock().await;
            // Reserve the writer before reading the topology snapshot: a deferred
            // read-to-write upgrade cannot wait safely behind another SQLite writer.
            let transaction = self
                .db
                .begin_with_options(TransactionOptions {
                    sqlite_transaction_mode: Some(SqliteTransactionMode::Immediate),
                    ..TransactionOptions::default()
                })
                .await?;
            let ids = all_channel_ids(&transaction).await?;
            let rows = ChannelConfigurationRepository::list(
                &transaction,
                &ids.iter().copied().collect::<Vec<_>>(),
            )
            .await
            .map_err(configuration_error)?;
            if rows.len() != ids.len() {
                return Err(NGError::Error(
                    "configuration state is missing for a persisted channel".into(),
                ));
            }
            let mut revisions = Vec::with_capacity(rows.len());
            for row in rows {
                let revision = row.desired_revision_value()?;
                ChannelConfigurationRepository::mark_pending(
                    &transaction,
                    row.channel_id,
                    revision,
                )
                .await
                .map_err(configuration_error)?;
                revisions.push((row.channel_id, revision));
            }
            transaction.commit().await?;
            drop(commit_guard);
            Ok(revisions)
        }
        .await;
        let revisions = match initialization {
            Ok(revisions) => revisions,
            Err(error) => {
                let _ = reply.send(Err(error));
                return;
            }
        };
        if reply.send(Ok(OperationReply::Applied)).is_err() {
            debug!("configuration restore continues after startup caller disconnected");
        }
        // Recovery stays owned by this task; API service is already available.
        // A failing IED does not prevent other channels or the web UI from starting.
        for (id, revision) in revisions {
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
    pub(crate) async fn shutdown(&self) -> NGResult<()> {
        self.stopping.store(true, Ordering::Release);
        self.before_commit_stop.cancel();
        let mut tasks = self.tasks.lock().await;
        let mut errors = Vec::new();
        while let Some(result) = tasks.join_next().await {
            if let Err(error) = result {
                errors.push(error.to_string());
            }
        }
        tasks.close().map_err(|_| stopping())?;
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

fn configuration_error(
    error: ng_gateway_repository::channel_configuration::ConfigurationError,
) -> NGError {
    match error {
        ng_gateway_repository::channel_configuration::ConfigurationError::Conflict { .. } => {
            NGError::ConfigurationConflict(error.to_string())
        }
        ng_gateway_repository::channel_configuration::ConfigurationError::Database(error) => {
            NGError::from(error)
        }
        other => NGError::ConfigurationError(other.to_string()),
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
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.used = self
            .used
            .checked_add(bytes.len())
            .filter(|used| *used <= self.limit)
            .ok_or_else(|| {
                io::Error::other("configuration request exceeds its serialized byte budget")
            })?;
        Ok(bytes.len())
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

#[cfg(test)]
#[path = "../tests/unit/configuration.rs"]
mod tests;

/// Original request time and authority fence precede transactional publication.
fn check_input(context: Option<&RequestInput<()>>) -> NGResult<()> {
    if let Some(context) = context {
        context.check().map_err(|error| match error.kind() {
            io::ErrorKind::TimedOut => NGError::Timeout(Duration::ZERO),
            _ => stopping(),
        })?;
    }
    Ok(())
}
