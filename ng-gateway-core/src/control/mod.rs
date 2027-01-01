//! Own control requests independently of HTTP lifetimes, with durable phase fencing.

use crate::southward::state::ChannelStateStore;
use chrono::Utc;
use feedback::Owner;
use futures::FutureExt;
use ng_gateway_common::settings::resource_quotas::{
    confirm_live_source, SOURCE_OBSERVATION_RESERVATION_BYTES,
};
use ng_gateway_domain::{
    authentication::{AuthenticatedPrincipal, AuthenticationAuthority, ControlAuthorizationLease},
    domain::{
        control::{
            feedback::Dispatch, intent::OriginalIntent, BrokerDelivery, ControlCapacity,
            ControlOperation, ControlReconciliation, ControlRegistration, ControlTransition,
            OperationStage,
        },
        control_request::{CancelControlRequest, ControlServiceStatus},
        resource_quota::{
            control_admission::{ControlAdmissionQuotaPatch, ControlAdmissionQuotaSnapshot},
            QuotaPolicyWitness,
        },
    },
    error::{storage::WriterError, NGError, NGResult},
    json_copy::{self, Source},
    ports::{
        control_history::ControlHistoryReader, control_recovery::ControlRecoveryStore,
        runtime_quotas::QuotaApplyContext,
    },
    settings::{BrokerLimits, ControlAdmissionQuotaLimits, ControlSettings, Settings},
    web::input::{InputRetention, RequestInput},
};
use ng_gateway_models::{
    broker::{IngressReceipt, Refusal},
    control::{
        phase::ControlSendPhase,
        runtime::{LiveControlRegistry, LiveRegistryError},
        state::ControlOperationState,
    },
    identity::{BusinessKey, IntentFingerprint, OperationId},
};
use ng_gateway_native::control_progress::HostControlContext;
use ng_gateway_repository::control_operation::{
    feedback::Decision, ControlError, RegistrationOutcome, SqliteControlOperations,
};
use ng_gateway_runtime::{
    admission::{blocking::BlockingWork, task::TaskSet, ByteBudget, ByteLease, DataLease},
    allocation::{BackingOwner, Shared},
};
use ng_gateway_sdk::{
    control::{
        ControlIdentity, ControlOutcome, ControlProgress, ControlTarget, ProtocolCompletion,
    },
    error::{DriverError, DriverResult},
    ingress::IngressGeneration,
};
use serde_json::Value;
use std::{
    fmt::{Display, Formatter, Result as FmtResult, Write},
    future::Future,
    panic::AssertUnwindSafe,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex as StdMutex, Weak,
    },
    time::{Duration, Instant},
};
use tokio::{
    runtime::Handle,
    sync::{oneshot, Mutex, Notify},
    task::JoinError,
    time::{self, Instant as TimeInstant},
};
use tokio_util::{sync::CancellationToken, task::AbortOnDropHandle};
use tracing::{error, warn};

pub(crate) mod admission;
mod evidence;
pub(crate) mod feedback;
use self::{
    admission::{ControlAdmission, ControlAdmissionOwner, Refused, Stage},
    evidence::{CompletionWrite, EvidenceBudget},
};

/// One admitted, resolved intent and its exact runtime authority.
pub(crate) struct ControlUserAuthorization {
    pub authority: Arc<dyn AuthenticationAuthority>,
    pub lease: Arc<ControlAuthorizationLease>,
}

/// Retain one original execution reservation for either authenticated caller kind.
pub(crate) enum ControlExecution {
    User(ControlUserAuthorization),
    App { _admission: ControlAdmission },
}

impl ControlExecution {
    pub(crate) fn authorization_cancellation(&self) -> Option<CancellationToken> {
        match self {
            Self::User(user) => Some(user.lease.cancellation.clone()),
            Self::App { .. } => None,
        }
    }
}

/// The coordinator retains the exact admitted execution through native completion.
pub(crate) struct ControlLaunch {
    pub feedback_store: Weak<ChannelStateStore>,
    pub execution: ControlExecution,
    pub registration: ControlRegistration,
    pub target: ControlTarget,
    pub deadline: Instant,
    pub source_cancel: Option<CancellationToken>,
    /// Revalidate the exact live runtime and authenticated source before and after a durable grant.
    pub check_authority: Arc<dyn Fn() -> DriverResult<()> + Send + Sync>,
    /// Original ingress credit transfers to the real invocation without replacing its control token.
    pub input_credit: Shared<DataLease>,
}

/// Whole capture preserves data-before-credit destruction even before the first task poll.
struct RetainedControlInvocation<F> {
    /// Resolved registration and authority data retire before original storage credit.
    launch: ControlLaunch,
    /// Captured native arguments also retire before the transferred receipt.
    execute: F,
    /// The original receipt is always the last field retired from an unstarted invocation.
    input_credit: Shared<DataLease>,
}
impl<F> RetainedControlInvocation<F> {
    /// A consuming method keeps closure capture whole; the local credit binding is created first.
    fn into_parts(self) -> (Shared<DataLease>, ControlLaunch, F) {
        (self.input_credit, self.launch, self.execute)
    }
}

type ControlTasks = TaskSet<BackingOwner<NGResult<()>, Shared<DataLease>>>;

/// A bounded owner for registration, execution, completion and crash recovery.
pub(crate) struct ControlCoordinator {
    store: Arc<SqliteControlOperations>,
    /// The process original is shared by HTTP, application ingress and physical completion.
    pub(crate) original: ByteBudget,
    settings: ControlSettings,
    capacity: ControlCapacity,
    evidence: EvidenceBudget,
    admission: Arc<ControlAdmissionOwner>,
    tasks: Mutex<ControlTasks>,
    feedback: Arc<Owner>,
    cancel: CancellationToken,
    ready: Arc<AtomicBool>,
    /// Prevent new registrations without revoking an accepted physical owner.
    admission_closed: AtomicBool,
    fault: Arc<ControlFault>,
    runtime: Handle,
    changed: Arc<Notify>,
    /// Entries exist only while their bounded, joinable original invocation is retained.
    active: Arc<LiveControlRegistry<OperationProgress>>,
}

/// Result of the original operator lookup. It cannot authorize dispatch.
pub(crate) struct CancellationCandidate {
    id: OperationId,
    user_id: i32,
    requested: bool,
}

impl ControlCoordinator {
    pub(crate) fn new(
        store: Arc<SqliteControlOperations>,
        settings: ControlSettings,
        original: ByteBudget,
    ) -> NGResult<Arc<Self>> {
        settings.validate()?;
        let capacity = ControlCapacity::from(&settings);
        let evidence = EvidenceBudget::new(&capacity)?;
        let limits = ControlAdmissionQuotaLimits::from(&settings);
        let task_capacity = limits.task_capacity()?;
        let tasks =
            TaskSet::new(&original, task_capacity).map_err(|_| NGError::ServiceUnavailable)?;
        let runtime = Handle::try_current()
            .map_err(|error| NGError::InitializationError(error.to_string()))?;
        let fault = Arc::new(ControlFault::new(&original)?);
        let feedback = Arc::new(Owner::new(
            Arc::clone(&store),
            runtime.clone(),
            &original,
            &settings,
        )?);
        Ok(Arc::new(Self {
            store,
            original,
            runtime,
            changed: Arc::new(Notify::new()),
            feedback,
            capacity,
            evidence,
            admission: Arc::new(ControlAdmissionOwner::new(limits, task_capacity)),
            settings,
            tasks: Mutex::new(tasks),
            cancel: CancellationToken::new(),
            ready: Arc::new(AtomicBool::new(false)),
            admission_closed: AtomicBool::new(false),
            fault,
            active: Arc::new(LiveControlRegistry::new(task_capacity)),
        }))
    }

    /// Reclaim actual handles before one physical task factory; never retry allocation.
    async fn prepare_task_slot(&self, tasks: &mut ControlTasks, deadline: Instant) -> NGResult<()> {
        while let Some(result) = tasks.try_join_next() {
            match result {
                Ok(result) => {
                    drop(result.map(|result| {
                        if let Err(error) = result {
                            error!(%error, "Control owner retained an unconfirmed durable outcome");
                        }
                    }));
                }
                Err(error) => {
                    self.fail_storage(&format_args!("Control owner ended unexpectedly: {error}"))
                }
            }
        }
        while tasks.len() >= tasks.capacity() {
            let result = time::timeout_at(deadline.into(), tasks.join_next())
                .await
                .map_err(|_| NGError::Timeout(Duration::ZERO))?
                .ok_or(NGError::ServiceUnavailable)?;
            match result {
                Ok(result) => {
                    drop(result.map(|result| {
                        if let Err(error) = result {
                            error!(%error, "Control owner retained an unconfirmed durable outcome");
                        }
                    }));
                }
                Err(error) => {
                    self.fail_storage(&format_args!("Control owner ended unexpectedly: {error}"))
                }
            }
        }
        // A send/storage fault fences new physical controls, while explicit operator
        // repair keeps the original database mutation availability. Shutdown is terminal.
        if self.cancel.is_cancelled() {
            return Err(NGError::ServiceUnavailable);
        }
        Ok(())
    }

    /// The actual preflight/mutation task owns data and both outcomes after HTTP disconnects.
    pub(crate) async fn owned_input<T, U, Make, Work>(
        self: &Arc<Self>,
        input: RequestInput<T>,
        make: Make,
    ) -> RequestInput<NGResult<U>>
    where
        T: Send + 'static,
        U: Send + 'static,
        Make: FnOnce(T, Arc<Self>, RequestInput<()>) -> Work + Send + 'static,
        Work: Future<Output = NGResult<U>> + Send + 'static,
    {
        let failed = input.context();
        let prepared = (|| {
            if !input
                .origin()
                .allocation_budget()
                .is_same_domain(&self.original)
                || input.check().is_err()
            {
                return Err(NGError::ServiceUnavailable);
            }
            let configured = input
                .origin()
                .received_at()
                .checked_add(Duration::from_millis(self.settings.max_timeout_ms))
                .ok_or(NGError::Timeout(Duration::ZERO))?;
            let deadline = input
                .origin()
                .deadline()
                .map_or(configured, |resource| resource.min(configured));
            if Instant::now() >= deadline {
                return Err(NGError::Timeout(Duration::ZERO));
            }
            let admission = self.admit_preflight(input.storage_credit())?;
            let channel = oneshot::channel();
            Ok::<_, NGError>((deadline, admission, channel))
        })();
        let (deadline, admission, (send, receive)) = match prepared {
            Ok(value) => value,
            Err(error) => return input.map(|_| Err(error)),
        };
        {
            let mut tasks = match time::timeout_at(deadline.into(), self.tasks.lock()).await {
                Ok(tasks) => tasks,
                Err(_) => return input.map(|_| Err(NGError::Timeout(Duration::ZERO))),
            };
            if let Err(error) = self.prepare_task_slot(&mut tasks, deadline).await {
                return input.map(|_| Err(error));
            }
            let owner = Arc::clone(self);
            let context = input.context();
            let task_receiving = input.storage_credit().clone();
            if tasks
                .try_spawn_on(&self.runtime, move || async move {
                    let result = input.then(|value| make(value, owner, context)).await;
                    drop(send.send(result));
                    admission.release();
                    BackingOwner::new(Ok(()), task_receiving)
                })
                .is_err()
            {
                return failed.map(|()| Err(NGError::ServiceUnavailable));
            }
        }
        match time::timeout_at(deadline.into(), receive).await {
            Ok(Ok(value)) => value,
            Ok(Err(_)) => failed.map(|()| {
                Err(NGError::ShutdownError(
                    "Control mutation owner ended before replying".into(),
                ))
            }),
            Err(_) => failed.map(|()| Err(NGError::Timeout(Duration::ZERO))),
        }
    }

    /// Must finish before enabling any new control entry point in this process.
    pub(crate) async fn recover(
        &self,
        recovery: &dyn ControlRecoveryStore,
        receiving: &Shared<DataLease>,
    ) -> NGResult<()> {
        self.live_registry_ready()?;
        recovery
            .recover_after_restart(Utc::now(), receiving)
            .await?;
        self.live_registry_ready()?;
        self.ready.store(true, Ordering::Release);
        Ok(())
    }

    /// Refuse future execution registrations without affecting pending completions.
    pub(crate) fn close_admission(&self) {
        self.admission_closed.store(true, Ordering::Release);
    }

    pub(crate) fn new_execution_available(&self) -> bool {
        !self.admission_closed.load(Ordering::Acquire) && self.execution_available()
    }

    /// A short-lived lookup budget remains independent from unfinished physical executions.
    pub(crate) fn admit_preflight(&self, receiving: &DataLease) -> NGResult<ControlAdmission> {
        self.admission.reserve(Stage::Preflight).map_err(|reason| {
            let label = match reason {
                Refused::Count => "Control preflight requests",
                Refused::Bytes => "Control preflight bytes",
            };
            receiving
                .format(format_args!("{label}"))
                .map(NGError::ResourceExhausted)
                .unwrap_or(NGError::DataAdmission)
        })
    }

    /// Bound accepted resolution/execution; release only after native completion is recorded.
    pub(crate) fn admit(&self) -> NGResult<ControlAdmission> {
        if self.admission_closed.load(Ordering::Acquire) {
            return Err(NGError::ServiceUnavailable);
        }
        self.live_registry_ready()?;
        self.admission.reserve(Stage::Execution).map_err(|reason| {
            NGError::ResourceExhausted(
                match reason {
                    Refused::Count => "Pending controls",
                    Refused::Bytes => "Pending control request bytes",
                }
                .into(),
            )
        })
    }

    pub(crate) fn quota_snapshot(&self) -> ControlAdmissionQuotaSnapshot {
        self.admission.snapshot(
            !self.admission_closed.load(Ordering::Acquire)
                && self.live_registry_ready().is_ok()
                && !self.cancel.is_cancelled(),
        )
    }

    /// Refuse an expansion whose simultaneous old and new backing cannot be admitted.
    pub(crate) fn validate_quota_growth(
        &self,
        limits: ControlAdmissionQuotaLimits,
    ) -> NGResult<()> {
        let current = self.admission.registry_capacity();
        let desired = limits.task_capacity()?;
        if desired <= current {
            return Ok(());
        }
        let too_large = || {
            NGError::ConfigurationError(
                "Control registry expansion cannot fit the original runtime storage limit".into(),
            )
        };
        let new_bytes = ControlTasks::storage_bytes(desired).map_err(|_| too_large())?;
        let existing_bytes = ControlTasks::storage_bytes(current).map_err(|_| too_large())?;
        let root_bytes = ByteBudget::control_bytes()?;
        if new_bytes
            .saturating_add(existing_bytes)
            .saturating_add(root_bytes)
            > self.original.limit()
        {
            return Err(too_large());
        }
        if new_bytes
            > self
                .original
                .limit()
                .saturating_sub(self.original.used_bytes())
        {
            return Err(NGError::DataAdmission);
        }
        Ok(())
    }

    /// Publish only after ensuring actual retained handles can fit the enlarged policy.
    pub(crate) async fn publish_quota(
        &self,
        expected: QuotaPolicyWitness,
        limits: ControlAdmissionQuotaLimits,
        context: QuotaApplyContext,
        settings: &Settings,
    ) -> NGResult<u64> {
        context.check()?;
        if self.cancel.is_cancelled() {
            return Err(NGError::ServiceUnavailable);
        }
        let allow = || {
            if self.cancel.is_cancelled() {
                return Err(NGError::ServiceUnavailable);
            }
            context.check()
        };
        let slots = limits.task_capacity()?;
        let physical = self.admission.validate(expected, limits)?;
        if slots <= physical {
            return self.admission.publish(expected, limits, physical, allow);
        }
        let origin = context.request.origin();
        let bound = origin.received_at() + Duration::from_millis(self.settings.max_timeout_ms);
        let deadline = origin
            .deadline()
            .map_or(bound, |deadline| deadline.min(bound));
        let mut tasks = time::timeout_at(deadline.into(), self.tasks.lock())
            .await
            .map_err(|_| NGError::Timeout(Duration::ZERO))?;
        self.admission.validate(expected, limits)?;
        context.check()?;
        if self.cancel.is_cancelled() {
            return Err(NGError::ServiceUnavailable);
        }
        tasks.try_grow(slots).map_err(|_| NGError::DataAdmission)?;
        let physical = tasks.capacity();
        let growth = self.active.grow(physical);
        self.admission.observe_task_capacity(physical);
        drop(tasks);
        growth.map_err(|failure| self.registry_error(failure))?;

        // A local writer can ignore the advisory lock during an awaited registry growth.
        // Use the original request's native work bound and recheck its exact after-image.
        let storage = origin.allocation_budget();
        let output = origin.output_owner()?;
        let credit = storage
            .reserve(SOURCE_OBSERVATION_RESERVATION_BYTES)
            .ok_or(NGError::DataAdmission)?;
        let settings = settings.clone();
        let hash = context.confirmed_source_hash.clone();
        let (work, result) = BlockingWork::new(storage, move || {
            move || {
                let _credit = credit;
                Ok(confirm_live_source::<ControlAdmissionQuotaPatch>(
                    &settings, &hash,
                ))
            }
        })?;
        output.spawn_blocking(work)?.await?;
        if result.await?? != limits {
            return Err(NGError::ConfigurationConflict(
                "Control startup policy changed during registry growth".into(),
            ));
        }
        self.admission.publish(expected, limits, physical, allow)
    }

    pub(crate) fn timeout(&self, requested: Option<u64>) -> NGResult<Duration> {
        let milliseconds = requested.unwrap_or(self.settings.default_timeout_ms);
        if milliseconds == 0 || milliseconds > self.settings.max_timeout_ms {
            return Err(NGError::ConfigurationError(format!(
                "Control timeout must be in 1..={}",
                self.settings.max_timeout_ms
            )));
        }
        Ok(Duration::from_millis(milliseconds))
    }

    /// Receive this status copy in the original caller's data domain.
    pub(crate) fn status(&self, receiving: &DataLease) -> NGResult<ControlServiceStatus> {
        let (active_operations, maximum_active_operations) = self.admission.execution_counts();
        Ok(ControlServiceStatus {
            available: self.new_execution_available(),
            fault: self.fault.snapshot(receiving)?,
            active_operations,
            maximum_active_operations,
        })
    }

    /// Receive the full status after the original operational snapshot succeeds.
    pub(crate) fn status_with_credentials(
        &self,
        receiving: &DataLease,
        credential_ready: impl FnOnce() -> bool,
    ) -> NGResult<ControlServiceStatus> {
        let mut status = self.status(receiving)?;
        if let Some(message) = status.apply_credential_readiness(credential_ready()) {
            status.fault = Some(
                receiving
                    .format(format_args!("{message}"))
                    .map_err(|_| NGError::DataAdmission)?,
            );
        }
        Ok(status)
    }

    pub(crate) fn capacity(&self) -> &ControlCapacity {
        &self.capacity
    }

    /// Historical or recovered operations never acquire a new cancellation owner.
    pub(crate) fn has_live_owner(&self, id: OperationId) -> bool {
        match self.active.lookup(id) {
            Ok(invocation) => invocation.is_some(),
            Err(failure) => {
                let _ = self.registry_error(failure);
                false
            }
        }
    }

    /// A failed cancellation registry closes physical control admission.
    fn live_registry_ready(&self) -> NGResult<()> {
        if self
            .fault
            .observe_registry(&self.active, &self.ready, &self.cancel)
        {
            Ok(())
        } else {
            Err(NGError::ServiceUnavailable)
        }
    }

    /// Gate the original execution entry points with current registry health.
    pub(crate) fn execution_available(&self) -> bool {
        self.live_registry_ready().is_ok()
            && self.ready.load(Ordering::Acquire)
            && !self.cancel.is_cancelled()
    }

    /// Preserve capacity refusal and publish permanent registry faults to the coordinator.
    fn registry_error(&self, failure: LiveRegistryError) -> NGError {
        match failure {
            LiveRegistryError::Capacity => {
                NGError::ResourceExhausted("Live control registrations".into())
            }
            LiveRegistryError::Unavailable => {
                let _ = self.live_registry_ready();
                NGError::ServiceUnavailable
            }
        }
    }

    /// The read is an admission hint only. The original writer verifies the
    /// authenticated principal, original fingerprint and exact cancellation.
    pub(crate) async fn cancellation_requested(
        &self,
        id: OperationId,
        user_id: i32,
        receiving: &Shared<DataLease>,
    ) -> NGResult<CancellationCandidate> {
        self.store
            .cancellation_owner(id, user_id)
            .await
            .map_err(|error| error.into_received_error(receiving))?
            .map(|requested| CancellationCandidate {
                id,
                user_id,
                requested,
            })
            .ok_or_else(|| {
                receiving
                    .format(format_args!("Original control operation is absent"))
                    .map(NGError::ConfigurationError)
                    .unwrap_or(NGError::DataAdmission)
            })
    }

    /// The request remains owned through SQL commit even when HTTP leaves.
    pub(crate) async fn request_cancellation(
        self: &Arc<Self>,
        candidate: CancellationCandidate,
        request: RequestInput<CancelControlRequest>,
        principal: AuthenticatedPrincipal,
        policy_revision: i64,
    ) -> RequestInput<NGResult<ControlOperation>> {
        self.owned_input(request, move |request, owner, context| async move {
            if !owner.execution_available() || candidate.user_id != principal.user_id {
                return Err(NGError::ServiceUnavailable);
            }
            let id = candidate.id;
            request.validate()?;
            let invocation = owner
                .active
                .lookup(id)
                .map_err(|failure| owner.registry_error(failure))?;
            let progress = invocation.as_ref().map(|invocation| invocation.owner());
            if progress.is_none()
                && !candidate.requested
                && !owner
                    .cancellation_requested(id, principal.user_id, context.storage_credit())
                    .await?
                    .requested
            {
                return Err(NGError::ConfigurationConflict(
                    "Original control invocation is no longer retained".into(),
                ));
            }
            let guard = match &progress {
                Some(progress) => Some(progress.updates.lock().await),
                None => None,
            };
            if let Some(invocation) = &invocation {
                let progress = invocation.owner();
                if !progress
                    .load()
                    .await
                    .map_err(|error| error.into_received_error(context.storage_credit()))?
                    .cancellation_requested
                {
                    if !owner.execution_available()
                        || progress.cancellation.is_cancelled()
                        || !invocation
                            .is_current()
                            .map_err(|failure| owner.registry_error(failure))?
                    {
                        return Err(NGError::ConfigurationConflict(
                            "Original control authority is no longer live".into(),
                        ));
                    }
                    (progress.check_authority)().map_err(|error| {
                        context
                            .storage_credit()
                            .format(format_args!("{error}"))
                            .map(NGError::ConfigurationConflict)
                            .unwrap_or(NGError::DataAdmission)
                    })?;
                }
            }
            context.check().map_err(|_| NGError::ServiceUnavailable)?;
            let result = owner
                .store
                .request_cancellation(
                    id,
                    &request,
                    &principal,
                    policy_revision,
                    context.storage_credit(),
                )
                .await
                .map_err(|error| error.into_received_error(context.storage_credit()))?;
            if let Some(progress) = &progress {
                progress.changed.notify_one();
                progress.all_changed.notify_waiters();
            }
            drop(guard);
            Ok(result)
        })
        .await
    }

    pub(crate) fn broker_limits(&self) -> BrokerLimits {
        self.settings.broker
    }

    pub(crate) async fn reject_delivery(
        &self,
        delivery: &BrokerDelivery,
        reason: Refusal,
        key: Option<&BusinessKey>,
    ) -> IngressReceipt {
        match self.store.reject_delivery(delivery, reason, key).await {
            Ok(receipt) => receipt,
            Err(cause) => {
                warn!(%cause, app_id=%delivery.app, "Broker refusal remains unconfirmed");
                IngressReceipt::Unknown
            }
        }
    }

    pub(crate) async fn existing(
        &self,
        principal: &str,
        scope: &str,
        key: &BusinessKey,
        request: &OriginalIntent,
        broker: Option<&BrokerDelivery>,
        receiving: &Shared<DataLease>,
    ) -> NGResult<Option<BackingOwner<ControlOperation, ByteLease>>> {
        let found = self
            .store
            .get_by_idempotency(principal, scope, key, request, &self.capacity, receiving)
            .await
            .map_err(|error| match error {
                ControlError::IdempotencyConflict if broker.is_some() => {
                    NGError::BrokerRefused(Refusal::ConflictingIntent)
                }
                other => other.into_received_error(receiving),
            })?;
        if let (Some(operation), Some(source)) = (&found, broker) {
            self.store
                .link_redelivery(source, operation)
                .await
                .map_err(|error| error.into_received_error(receiving))?;
        }
        Ok(found)
    }

    pub(crate) async fn find(
        &self,
        history: &dyn ControlHistoryReader,
        principal: &str,
        key: &BusinessKey,
        retention: &InputRetention,
    ) -> NGResult<Option<OperationId>> {
        let preflight = self.admit_preflight(retention.storage_credit())?;
        let result = history
            .find_identity(principal, "control", key, &self.capacity, retention)
            .await;
        preflight.release();
        result
    }

    /// Receive one complete persisted operation under a temporary original-domain owner.
    pub(crate) async fn get(
        &self,
        id: OperationId,
        receiving: &Shared<DataLease>,
    ) -> NGResult<Option<BackingOwner<ControlOperation, ByteLease>>> {
        self.store
            .read_operation(id, receiving)
            .await
            .map_err(|error| error.into_received_error(receiving))
    }

    /// Wait for durable execution evidence without holding a protocol receive loop.
    pub(crate) async fn wait(
        &self,
        id: OperationId,
        deadline: Instant,
        receiving: &Shared<DataLease>,
    ) -> NGResult<BackingOwner<ControlOperation, ByteLease>> {
        loop {
            let notified = self.changed.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            let operation = self.get(id, receiving).await?.ok_or_else(|| {
                receiving
                    .format(format_args!("Control operation is missing"))
                    .map(NGError::ConfigurationError)
                    .unwrap_or(NGError::DataAdmission)
            })?;
            if operation.state.is_terminal()
                || operation.state == ControlOperationState::Indeterminate
                || Instant::now() >= deadline
            {
                return Ok(operation);
            }
            tokio::select! {
                _ = self.cancel.cancelled() => return Ok(operation),
                _ = time::sleep_until(TimeInstant::from_std(deadline)) => {},
                _ = notified => {},
            }
        }
    }

    pub(crate) async fn reconcile(
        &self,
        id: OperationId,
        principal: String,
        expected_fingerprint: IntentFingerprint,
        reason: String,
        evidence: Value,
        receiving: &Shared<DataLease>,
    ) -> NGResult<ControlOperation> {
        let operation = self.get(id, receiving).await?.ok_or_else(|| {
            receiving
                .format(format_args!("Control operation does not exist"))
                .map(NGError::ConfigurationError)
                .unwrap_or(NGError::DataAdmission)
        })?;
        if operation.fingerprint != expected_fingerprint {
            return Err(NGError::ConfigurationConflict(
                "Displayed operation fingerprint does not match the operation being verified"
                    .into(),
            ));
        }
        self.store
            .reconcile_unresolved(
                id,
                ControlReconciliation::Operator {
                    principal,
                    reason,
                    evidence,
                },
                receiving,
            )
            .await
            .map_err(|error| error.into_received_error(receiving))
    }

    /// Persist and acknowledge registration; the owned task survives caller disconnection.
    pub(crate) fn launch<F, Fut>(
        self: &Arc<Self>,
        launch: ControlLaunch,
        execute: F,
    ) -> impl Future<Output = NGResult<ControlOperation>> + '_
    where
        F: FnOnce(HostControlContext) -> Fut + Send + 'static,
        Fut: Future<Output = DriverResult<ControlOutcome>> + Send + 'static,
    {
        let retained = RetainedControlInvocation {
            input_credit: launch.input_credit.clone(),
            launch,
            execute,
        };
        async move {
            let (input_credit, launch, execute) = retained.into_parts();
            if !input_credit.is_admitted_by(&self.original) {
                return Err(NGError::ServiceUnavailable);
            }
            if !self.new_execution_available() {
                return Err(NGError::ServiceUnavailable);
            }
            if launch.registration.target_snapshot.association != launch.target.generation
                || launch.registration.channel_id != launch.target.channel_id
                || launch
                    .registration
                    .target_snapshot
                    .protocol(&launch.registration.binding)
                    != &launch.target.binding
                || launch.registration.configuration_revision
                    != launch.target.configuration_revision
                || launch.registration.authority_binding_revision
                    != launch.target.authority_binding_revision
                || launch.registration.device_id != launch.target.device_id
            {
                return Err(NGError::ConfigurationError(
                    "Control authority does not match its durable target".into(),
                ));
            }
            let deadline = launch.deadline;
            let (reply, result) = oneshot::channel();
            let owner = Arc::clone(self);
            let mut tasks = time::timeout_at(TimeInstant::from_std(deadline), self.tasks.lock())
                .await
                .map_err(|_| NGError::Timeout(Duration::ZERO))?;
            self.prepare_task_slot(&mut tasks, deadline).await?;
            if !self.new_execution_available() {
                return Err(NGError::ServiceUnavailable);
            }
            let retained = RetainedControlInvocation {
                launch,
                execute,
                input_credit,
            };
            let task_receiving = retained.input_credit.clone();
            tasks.try_spawn_on(&self.runtime, move || async move {
            let task_result = async move {
            let (receiving, launch, execute) = retained.into_parts();
            let execution_admission = launch.execution;
            let registration = match Shared::try_new(receiving.budget(), || launch.registration) {
                Ok(registration) => registration,
                Err(_) => {
                    let _ = reply.send(Err(NGError::DataAdmission));
                    return Ok(());
                }
            };
            let (operation,decisions) = match owner.store.register(registration.clone(), &owner.capacity, &receiving).await {
                Ok(RegistrationOutcome::Existing(operation)) => {
                    let result = operation.transfer(&receiving).map_err(|_| NGError::DataAdmission);
                    let _ = reply.send(result);
                    return Ok(());
                }
                Ok(RegistrationOutcome::Created{operation,feedback}) => (operation,feedback),
                Err(error) => {
                    let uncertain_commit = matches!(error, ControlError::Database(_) | ControlError::Writer(WriterError::CommitUnknown { .. } | WriterError::RollbackUnconfirmed { .. }));
                    let _ = reply.send(Err(error.into_received_error(&receiving)));
                    if uncertain_commit { owner.cancel_unacknowledged_registration(&registration, &receiving).await?; }
                    return Ok(());
                }
            };
            let operation = match operation.transfer(&receiving) {
                Ok(operation) => operation,
                Err(_) => {
                    let _ = reply.send(Err(NGError::DataAdmission));
                    owner.cancel_unacknowledged_registration(&registration, &receiving).await?;
                    return Ok(());
                }
            };
            let cancellation = launch.source_cancel.map(|source| source.child_token())
                .unwrap_or_else(|| owner.cancel.child_token());
            let progress = Arc::new(OperationProgress {
                decisions,
                evidence: owner.evidence,
                feedback:Arc::clone(&owner.feedback), feedback_store:launch.feedback_store,generation:launch.target.generation,
                store: Arc::clone(&owner.store), id: operation.operation_id, updates: Mutex::new(()), changed: Notify::new(), all_changed: Arc::clone(&owner.changed),
                execution: execution_admission, check_authority: launch.check_authority, fault: Arc::clone(&owner.fault),
                cancellation: cancellation.clone(), owner_cancel: owner.cancel.clone(), ready: Arc::clone(&owner.ready),
                receiving: receiving.clone(), registry: Arc::clone(&owner.active),
            });
            let context = HostControlContext::new(ControlIdentity {
                operation_id: operation.operation_id,
                principal: Arc::from(operation.principal.as_str()), scope: Arc::from(operation.scope.as_str()),
                idempotency_key: operation.idempotency_key.clone(),
            }, launch.target, launch.deadline, cancellation, Arc::new(HostControlProgress { runtime: owner.runtime.clone(), inner: Arc::clone(&progress) }), receiving.clone());
            let _active = match owner.active.register(progress.id, &progress) {
                Ok(active) => active,
                Err(failure) => {
                    let _ = reply.send(Err(owner.registry_error(failure)));
                    owner.cancel_unacknowledged_registration(&registration, &receiving).await?;
                    return Ok(());
                }
            };
            let _ = reply.send(Ok(operation));
            let mut early_persistence_failure = None;
            let result = if let Err(error) = context.remaining() {
                Err(error)
            } else {
                let execution_context = context.clone();
                let execution = AssertUnwindSafe(async move { execute(execution_context).await }).catch_unwind();
                tokio::pin!(execution);
                let interrupted = tokio::select! {
                    biased;
                    _ = owner.cancel.cancelled() => Some(true),
                    _ = context.cancellation().cancelled() => Some(true),
                    _ = time::sleep_until(context.deadline().into()) => Some(false),
                    result = &mut execution => {
                        // This branch returns its result without dropping an unfinished driver owner.
                        let completed = owner.complete_operation(&progress, &context, result.unwrap_or_else(|_| Err(DriverError::ExecutionError("Control executor panicked; dispatched effects are unknown".into()))), None).await;
                        return completed;
                    },
                };
                if let Some(cancelled) = interrupted {
                    context.cancellation().cancel();
                    early_persistence_failure = owner.expire_owned(&progress, cancelled).await.err();
                }
                // The send deadline is over. Keep the completion owner and its resource reservation
                // until native cleanup finishes; this wait cannot grant another network operation.
                execution.await.unwrap_or_else(|_| Err(DriverError::ExecutionError("Control executor panicked; dispatched effects are unknown".into())))
            };
            let completed = owner.complete_operation(&progress, &context, result, early_persistence_failure).await;
            completed

            }.await;
            BackingOwner::new(task_result, task_receiving)
        }).map_err(|_| NGError::ServiceUnavailable)?;
            drop(tasks);
            tokio::select! {
                biased;
                _ = self.cancel.cancelled() => Err(NGError::ServiceUnavailable),
                _ = time::sleep_until(TimeInstant::from_std(deadline)) => Err(NGError::Timeout(Duration::ZERO)),
                result = result => result.map_err(|_| NGError::ShutdownError("Control registration owner ended; retry using the same idempotency key".into()))?,
            }
        }
    }

    /// Cancellation revokes sending immediately; only persistence may be retried here.
    async fn expire_owned(&self, progress: &OperationProgress, cancelled: bool) -> NGResult<()> {
        for attempt in 1..=self.settings.persistence_max_attempts {
            match progress.expire(cancelled).await {
                Ok(_) => return Ok(()),
                Err(error)
                    if error.is_write_retryable()
                        && attempt < self.settings.persistence_max_attempts =>
                {
                    time::sleep(Duration::from_millis(self.settings.persistence_retry_ms)).await;
                }
                Err(error) => {
                    self.fail_storage(&error);
                    return Err(error.into_received_error(&progress.receiving));
                }
            }
        }
        Err(NGError::InvalidStateError(
            "Control persistence retry policy is invalid".into(),
        ))
    }

    /// One completion report may arrive after an unknown result; it is audit evidence, not a new send.
    async fn complete_operation(
        &self,
        progress: &OperationProgress,
        context: &HostControlContext,
        result: DriverResult<ControlOutcome>,
        early_persistence_failure: Option<NGError>,
    ) -> NGResult<()> {
        let owner = self;
        let result = if progress.evidence.accepts(&result) {
            result
        } else {
            // No protocol outcome has been committed yet. A malformed completion cannot
            // authorize the next send or discard the original physical occupancy.
            error!(operation_id=%progress.id, "Control result violated its preflight budget");
            Err(EvidenceBudget::violation())
        };
        // No retry invokes execute again: only durable evidence can be retried.
        let mut attempts = 0;
        let mut expired = false;
        let mut completion = CompletionWrite::default();
        loop {
            attempts += 1;
            let persisted = async {
                let state = if expired {
                    progress
                        .expire(context.cancellation().is_cancelled())
                        .await?
                } else {
                    progress
                        .finish(
                            &result,
                            context.deadline(),
                            context.cancellation().is_cancelled(),
                        )
                        .await?
                };
                if completion
                    .persist(|| {
                        let evidence = match &result {
                            Ok(outcome) => json_copy::field(
                                &progress.receiving,
                                "driverCompletion",
                                Source::Outcome(outcome),
                            )?,
                            Err(error) => {
                                let text = progress
                                    .receiving
                                    .budget()
                                    .format(format_args!("{error}"))
                                    .map_err(|_| ControlError::ReceivingCapacity)?;
                                json_copy::field(
                                    &progress.receiving,
                                    "driverCompletionError",
                                    Source::Text(&text),
                                )?
                            }
                        };
                        owner
                            .store
                            .prepare_completion(progress.id, evidence, &progress.receiving)
                    })
                    .await?
                {
                    progress.all_changed.notify_waiters();
                }
                Ok::<_, ControlError>(state)
            }
            .await;
            match persisted {
                Ok(ControlOperationState::AwaitingTermination) => {
                    tokio::select! {
                        biased;
                        _ = owner.cancel.cancelled() => { context.cancellation().cancel(); },
                        _ = context.cancellation().cancelled() => {},
                        _ = time::sleep_until(TimeInstant::from_std(context.deadline())) => {},
                        _ = progress.changed.notified() => continue,
                    }
                    expired = true;
                    attempts = 0;
                    continue;
                }
                Ok(_) => {
                    return match early_persistence_failure {
                        Some(error) => Err(error),
                        None => Ok(()),
                    }
                }
                Err(error)
                    if error.is_write_retryable()
                        && attempts < owner.settings.persistence_max_attempts
                        && !owner.cancel.is_cancelled() =>
                {
                    warn!(operation_id=%progress.id, %error, "Control evidence remains unconfirmed; retrying persistence only");
                    tokio::select! {
                        _ = owner.cancel.cancelled() => return Err(error.into_received_error(&progress.receiving)),
                        _ = time::sleep(Duration::from_millis(owner.settings.persistence_retry_ms)) => {}
                    }
                }
                Err(error) => {
                    if matches!(
                        error,
                        ControlError::InvalidInput(_)
                            | ControlError::Encoding(_)
                            | ControlError::CompletionEvidenceConflict(_)
                    ) {
                        return match progress.quarantine(&error).await {
                            Ok(_) => Ok(()),
                            Err(cause) => {
                                owner.fail_storage(&cause);
                                Err(cause.into_received_error(&progress.receiving))
                            }
                        };
                    }
                    owner.fail_storage(&error);
                    return Err(error.into_received_error(&progress.receiving));
                }
            }
        }
    }

    async fn cancel_unacknowledged_registration(
        &self,
        registration: &ControlRegistration,
        receiving: &Shared<DataLease>,
    ) -> NGResult<()> {
        let id = registration.operation_id;
        let mut attempts = 0;
        loop {
            attempts += 1;
            let attempt =
                async {
                    let Some(operation) = self
                        .store
                        .get_by_idempotency(
                            &registration.principal,
                            &registration.scope,
                            &registration.idempotency_key,
                            &registration.client_request,
                            &self.capacity,
                            receiving,
                        )
                        .await?
                    else {
                        return Ok(());
                    };
                    if operation.operation_id != id
                        || operation.state != ControlOperationState::Registered
                    {
                        return Ok(());
                    }
                    self.store.record_transition(id,
                    operation.state,
                    operation.phase,
                    ControlTransition {
                        state: ControlOperationState::Cancelled,
                        reason: "Registration could not be acknowledged; no execution was started"
                            .into(),
                        evidence: None,
                    },
                    receiving,
                )
                .await?;
                    Ok::<(), ControlError>(())
                }
                .await;
            match attempt {
                Ok(()) => return Ok(()),
                Err(error)
                    if error.is_write_retryable()
                        && attempts < self.settings.persistence_max_attempts
                        && !self.cancel.is_cancelled() =>
                {
                    warn!(operation_id=%id, %error, "Unacknowledged registration cleanup awaits durable storage");
                    tokio::select! {
                        _ = self.cancel.cancelled() => return Err(error.into_received_error(receiving)),
                        _ = time::sleep(Duration::from_millis(self.settings.persistence_retry_ms)) => {},
                    }
                }
                Err(error) => {
                    self.fail_storage(&error);
                    return Err(error.into_received_error(receiving));
                }
            }
        }
    }

    fn fail_storage(&self, reason: &(impl Display + ?Sized)) {
        record_storage_fault(&self.ready, &self.fault, reason);
    }

    pub(crate) async fn shutdown(&self) -> NGResult<()> {
        self.close_admission();
        self.ready.store(false, Ordering::Release);
        self.cancel.cancel();
        self.active.close();
        let mut tasks = self.tasks.lock().await;
        let mut failure = None;
        while let Some(result) = tasks.join_next().await {
            match result {
                Ok(result) if result.is_err() && failure.is_none() => {
                    let receiving = result.retained().clone();
                    let error = result.map(|result| match result {
                        Err(error) => match receiving.format(format_args!("{error}")) {
                            Ok(reason) => NGError::ShutdownError(reason),
                            Err(_) => NGError::DataAdmission,
                        },
                        Ok(()) => NGError::DataAdmission,
                    });
                    failure = Some(NGError::StdError(Box::new(error)));
                }
                Ok(result) => drop(result),
                Err(error) => {
                    self.fail_storage(&format_args!("Control owner ended unexpectedly: {error}"));
                    if failure.is_none() {
                        // Formatting refusal must not interrupt joining the remaining real tasks.
                        let received = (|| {
                            let receiving = Shared::try_new(&self.original, || {
                                DataLease::from(ByteLease::new(self.original.clone()))
                            })
                            .map_err(|_| NGError::DataAdmission)?;
                            let reason = receiving
                                .format(format_args!("{error}"))
                                .map_err(|_| NGError::DataAdmission)?;
                            Ok::<_, NGError>(BackingOwner::new(
                                NGError::ShutdownError(reason),
                                receiving,
                            ))
                        })();
                        failure = Some(match received {
                            Ok(error) => NGError::StdError(Box::new(error)),
                            Err(error) => error,
                        });
                    }
                }
            }
        }
        tasks.close().map_err(|_| NGError::ServiceUnavailable)?;
        drop(tasks);
        self.feedback.shutdown().await?;
        match failure {
            Some(error) => Err(error),
            None => Ok(()),
        }
    }
}

struct OperationProgress {
    decisions: Option<Shared<[Decision]>>,
    evidence: EvidenceBudget,
    feedback: Arc<Owner>,
    feedback_store: Weak<ChannelStateStore>,
    generation: IngressGeneration,
    execution: ControlExecution,
    store: Arc<SqliteControlOperations>,
    id: OperationId,
    updates: Mutex<()>,
    changed: Notify,
    all_changed: Arc<Notify>,
    fault: Arc<ControlFault>,
    cancellation: CancellationToken,
    owner_cancel: CancellationToken,
    ready: Arc<AtomicBool>,
    registry: Arc<LiveControlRegistry<OperationProgress>>,
    check_authority: Arc<dyn Fn() -> DriverResult<()> + Send + Sync>,
    /// Original fingerprint data authority, retained with every progress/context clone.
    receiving: Shared<DataLease>,
}

/// A transition either copies borrowed protocol evidence or receives an already admitted copy.
enum TransitionEvidence<'a> {
    Borrowed(Option<&'a Value>),
    Received(BackingOwner<Value, ByteLease>),
}
impl TransitionEvidence<'_> {
    fn receive(
        self,
        receiving: &Shared<DataLease>,
    ) -> Result<BackingOwner<Option<Value>, ByteLease>, ControlError> {
        match self {
            Self::Borrowed(Some(value)) => Ok(json_copy::copy_value(receiving, value)?.map(Some)),
            Self::Borrowed(None) => Ok(BackingOwner::new(
                None,
                ByteLease::new(receiving.budget().clone()),
            )),
            Self::Received(value) => Ok(value.map(Some)),
        }
    }
}

impl OperationProgress {
    /// Preserve the native authorization fence when the registry fails during an await.
    fn dispatch_available(&self) -> bool {
        self.fault
            .observe_registry(&self.registry, &self.ready, &self.owner_cancel)
            && self.ready.load(Ordering::Acquire)
            && !self.cancellation.is_cancelled()
            && !self.owner_cancel.is_cancelled()
    }

    /// Poll only the journal stage. The original resolution lives with this invocation.
    async fn load(&self) -> Result<OperationStage, ControlError> {
        self.store.stage(self.id).await
    }

    async fn transition(
        &self,
        operation: &OperationStage,
        state: ControlOperationState,
        reason: String,
        evidence: Option<Value>,
    ) -> Result<OperationStage, ControlError> {
        let result = self
            .store
            .record_transition(
                self.id,
                operation.state,
                operation.phase,
                ControlTransition {
                    state,
                    reason,
                    evidence,
                },
                &self.receiving,
            )
            .await?;
        self.changed.notify_one();
        self.all_changed.notify_waiters();
        Ok(result)
    }

    /// Keep the actual reason/evidence copies until the original persistence boundary consumes them.
    async fn transition_received(
        &self,
        operation: &OperationStage,
        state: ControlOperationState,
        reason: &(impl Display + Sync + ?Sized),
        evidence: TransitionEvidence<'_>,
    ) -> Result<OperationStage, ControlError> {
        let reason = self
            .receiving
            .budget()
            .format(format_args!("{reason}"))
            .map_err(|_| ControlError::ReceivingCapacity)?;
        let evidence = evidence.receive(&self.receiving)?;
        reason
            .consume(|reason| async {
                evidence
                    .consume(|evidence| self.transition(operation, state, reason, evidence))
                    .await
            })
            .await
    }

    /// Project only the state consumed by the coordinator after full reads and persistence.
    async fn quarantine(
        &self,
        reason: &(impl Display + Sync + ?Sized),
    ) -> Result<ControlOperationState, ControlError> {
        let update_guard = self.updates.lock().await;
        let operation = self.load().await?;
        if operation.state.is_terminal()
            || matches!(
                operation.state,
                ControlOperationState::Indeterminate | ControlOperationState::ReleasePendingLate
            )
        {
            return Ok(operation.state);
        }
        let evidence = {
            let text = self
                .receiving
                .budget()
                .format(format_args!("{}", DiagnosticPrefix(reason, 1024)))
                .map_err(|_| ControlError::ReceivingCapacity)?;
            json_copy::field(&self.receiving, "contractViolation", Source::Text(&text))?
        };
        let result = self
            .transition_received(
                &operation,
                ControlOperationState::Indeterminate,
                "Control evidence could not be accepted; no automatic retry is permitted",
                TransitionEvidence::Received(evidence),
            )
            .await;
        drop(update_guard);
        result.map(|operation| operation.state)
    }

    /// Preserve full snapshot checks; callers consume only the final persisted state.
    async fn expire(&self, cancelled: bool) -> Result<ControlOperationState, ControlError> {
        let update_guard = self.updates.lock().await;
        let operation = self.load().await?;
        if operation.state.is_terminal()
            || matches!(
                operation.state,
                ControlOperationState::Indeterminate | ControlOperationState::ReleasePendingLate
            )
        {
            return Ok(operation.state);
        }
        let state = if operation.state == ControlOperationState::Registered {
            if cancelled {
                ControlOperationState::Cancelled
            } else {
                ControlOperationState::Expired
            }
        } else {
            ControlOperationState::Indeterminate
        };
        let result = self
            .transition(
                &operation,
                state,
                "Control cancelled or deadline reached; dispatched effects are not retried".into(),
                None,
            )
            .await;
        drop(update_guard);
        result.map(|operation| operation.state)
    }

    /// Keep the original complete read and mutation paths before projecting their Copy state.
    async fn finish(
        &self,
        outcome: &DriverResult<ControlOutcome>,
        deadline: Instant,
        cancelled: bool,
    ) -> Result<ControlOperationState, ControlError> {
        let update_guard = self.updates.lock().await;
        let operation = self.load().await?;
        if operation.state.is_terminal() {
            return Ok(operation.state);
        }
        if operation.state == ControlOperationState::ReleasePendingLate {
            return Ok(operation.state);
        }
        if operation.state == ControlOperationState::Indeterminate {
            if let Ok(ControlOutcome::SelectionCancelled { evidence }) = outcome {
                if !evidence.is_null() {
                    let operation = json_copy::copy_value(&self.receiving, evidence)?.consume(|received_evidence| self.store.reconcile_unresolved(self.id,
                        ControlReconciliation::VerifiedCancelResponse {
                            reason: "Correlated Cancel response arrived after the request deadline".into(),
                            evidence: received_evidence,
                        },
                        &self.receiving,
                    ))
                    .await?;
                    self.changed.notify_one();
                    self.all_changed.notify_waiters();
                    return Ok(operation.state);
                }
            }
            if !operation.requires_release {
                let completion = match outcome {
                    Ok(ControlOutcome::ProtocolSucceeded { evidence, .. }) => {
                        Some((ControlOperationState::ProtocolSucceeded, evidence))
                    }
                    Ok(ControlOutcome::ProtocolRejected { evidence }) => {
                        Some((ControlOperationState::ProtocolRejected, evidence))
                    }
                    Ok(ControlOutcome::PartialProtocolCompletion { evidence }) => {
                        Some((ControlOperationState::PartialProtocolCompleted, evidence))
                    }
                    Ok(ControlOutcome::NotSent { evidence, .. }) => {
                        Some((ControlOperationState::FailedBeforeDispatch, evidence))
                    }
                    _ => None,
                };
                if let Some((state, evidence)) = completion {
                    if !evidence.is_null() {
                        let operation = json_copy::copy_value(&self.receiving, evidence)?.consume(|received_evidence| self.store.reconcile_unresolved(self.id,
                            ControlReconciliation::VerifiedCompletion {
                                state,
                                reason:
                                    "Verified native completion arrived after the sending deadline".into(),
                                evidence: received_evidence,
                            },
                            &self.receiving,
                        ))
                        .await?;
                        self.changed.notify_one();
                        self.all_changed.notify_waiters();
                        return Ok(operation.state);
                    }
                }
            }
            return Ok(operation.state);
        }
        if operation.state == ControlOperationState::Registered {
            return match outcome {
                Ok(ControlOutcome::NotSent { reason, evidence }) if !evidence.is_null() => {
                    let state = if cancelled {
                        ControlOperationState::Cancelled
                    } else if Instant::now() >= deadline {
                        ControlOperationState::Expired
                    } else {
                        ControlOperationState::FailedBeforeDispatch
                    };
                    self.transition_received(
                        &operation,
                        state,
                        reason,
                        TransitionEvidence::Borrowed(Some(evidence)),
                    )
                    .await
                }
                Ok(outcome) => {
                    self.transition_received(
                        &operation,
                        ControlOperationState::Indeterminate,
                        "Driver returned protocol evidence without a durable dispatch grant",
                        TransitionEvidence::Received(json_copy::field(
                            &self.receiving,
                            "contractViolation",
                            Source::Outcome(outcome),
                        )?),
                    )
                    .await
                }
                Err(error) => {
                    let state = if cancelled {
                        ControlOperationState::Cancelled
                    } else if Instant::now() >= deadline {
                        ControlOperationState::Expired
                    } else {
                        ControlOperationState::FailedBeforeDispatch
                    };
                    self.transition_received(
                        &operation,
                        state,
                        error,
                        TransitionEvidence::Borrowed(None),
                    )
                    .await
                }
            }
            .map(|operation| operation.state);
        }
        if operation.requires_release && operation.phase_mask & ControlSendPhase::Operate.bit() != 0
        {
            let evidence = match outcome {
                Ok(outcome) => json_copy::field(
                    &self.receiving,
                    "unreleasedOutcome",
                    Source::Outcome(outcome),
                )?,
                Err(error) => {
                    let text = self
                        .receiving
                        .budget()
                        .format(format_args!("{}", DiagnosticPrefix(error, 1024)))
                        .map_err(|_| ControlError::ReceivingCapacity)?;
                    json_copy::field(&self.receiving, "unreleasedError", Source::Text(&text))?
                }
            };
            let result = self
                .transition_received(
                    &operation,
                    ControlOperationState::Indeterminate,
                    "Operate result cannot complete while the remote selection is unreleased",
                    TransitionEvidence::Received(evidence),
                )
                .await;
            drop(update_guard);
            return result.map(|operation| operation.state);
        }
        let result = match outcome {
            Ok(ControlOutcome::SelectionCancelled { evidence })
                if operation.phase == Some(ControlSendPhase::Cancel) && !evidence.is_null() =>
            {
                self.transition_received(
                    &operation,
                    ControlOperationState::Cancelled,
                    "Correlated Cancel service accepted",
                    TransitionEvidence::Borrowed(Some(evidence)),
                )
                .await
            }
            Ok(ControlOutcome::SelectionCancelled { evidence }) => {
                self.transition_received(
                    &operation,
                    ControlOperationState::Indeterminate,
                    "Driver reported Cancel without its phase grant or valid response evidence",
                    TransitionEvidence::Received(json_copy::field(
                        &self.receiving,
                        "contractViolation",
                        Source::Value(evidence),
                    )?),
                )
                .await
            }
            Ok(ControlOutcome::ServiceAccepted { response })
                if operation.phase == Some(ControlSendPhase::Cancel) =>
            {
                self.transition_received(
                    &operation,
                    ControlOperationState::Indeterminate,
                    "Driver reported Operate acceptance during a Cancel phase",
                    TransitionEvidence::Received(json_copy::field(
                        &self.receiving,
                        "contractViolation",
                        Source::Value(response.as_ref().unwrap_or(&Value::Null)),
                    )?),
                )
                .await
            }
            Ok(ControlOutcome::ServiceAccepted { response }) if operation.requires_termination => {
                if operation.state == ControlOperationState::AwaitingTermination {
                    return Ok(operation.state);
                }
                self.transition_received(
                    &operation,
                    ControlOperationState::AwaitingTermination,
                    "Service accepted; a correlated termination is still required",
                    TransitionEvidence::Received(json_copy::field(
                        &self.receiving,
                        "serviceResponse",
                        Source::Value(response.as_ref().unwrap_or(&Value::Null)),
                    )?),
                )
                .await
            }
            Ok(ControlOutcome::ServiceAccepted { response }) => {
                self.transition_received(
                    &operation,
                    ControlOperationState::ServiceAccepted,
                    "Remote service accepted the request; field state is separate",
                    TransitionEvidence::Borrowed(response.as_ref()),
                )
                .await
            }
            Ok(
                ControlOutcome::ProtocolSucceeded { evidence, .. }
                | ControlOutcome::ProtocolRejected { evidence }
                | ControlOutcome::PartialProtocolCompletion { evidence }
                | ControlOutcome::NotSent { evidence, .. },
            ) if evidence.is_null() => {
                self.transition_received(
                    &operation,
                    ControlOperationState::Indeterminate,
                    "Driver supplied an empty protocol evidence object",
                    TransitionEvidence::Received(json_copy::field(
                        &self.receiving,
                        "contractViolation",
                        Source::Text("null protocol evidence"),
                    )?),
                )
                .await
            }
            Ok(ControlOutcome::ProtocolSucceeded { evidence, response }) => {
                self.transition_received(
                    &operation,
                    ControlOperationState::ProtocolSucceeded,
                    "Correlated protocol termination succeeded",
                    TransitionEvidence::Received(json_copy::fields(
                        &self.receiving,
                        &[
                            ("termination", Source::Value(evidence)),
                            (
                                "response",
                                Source::Value(response.as_ref().unwrap_or(&Value::Null)),
                            ),
                        ],
                    )?),
                )
                .await
            }
            Ok(ControlOutcome::ProtocolRejected { evidence }) => {
                self.transition_received(
                    &operation,
                    ControlOperationState::ProtocolRejected,
                    "Correlated protocol response rejected the request",
                    TransitionEvidence::Borrowed(Some(evidence)),
                )
                .await
            }
            Ok(ControlOutcome::PartialServiceAcceptance { evidence }) => {
                let state = if operation.requires_termination || evidence.is_null() {
                    ControlOperationState::Indeterminate
                } else {
                    ControlOperationState::PartialServiceAccepted
                };
                self.transition_received(
                    &operation,
                    state,
                    "Batch has partial service acceptance; no item is automatically repeated",
                    TransitionEvidence::Received(json_copy::field(
                        &self.receiving,
                        "partialAcceptance",
                        Source::Value(evidence),
                    )?),
                )
                .await
            }
            Ok(ControlOutcome::PartialProtocolCompletion { evidence }) => {
                self.transition_received(
                    &operation,
                    ControlOperationState::PartialProtocolCompleted,
                    "Batch has positive completions and definitive rejected or unsent items",
                    TransitionEvidence::Borrowed(Some(evidence)),
                )
                .await
            }
            Ok(ControlOutcome::NotSent { reason, evidence }) => {
                self.transition_received(
                    &operation,
                    ControlOperationState::FailedBeforeDispatch,
                    reason,
                    TransitionEvidence::Borrowed(Some(evidence)),
                )
                .await
            }
            Ok(ControlOutcome::Indeterminate { reason, evidence }) => {
                self.transition_received(
                    &operation,
                    ControlOperationState::Indeterminate,
                    reason,
                    TransitionEvidence::Borrowed(evidence.as_ref()),
                )
                .await
            }
            Ok(ControlOutcome::SentWithoutConfirmation { reason }) => {
                self.transition_received(
                    &operation,
                    ControlOperationState::Indeterminate,
                    reason,
                    TransitionEvidence::Received(json_copy::field(
                        &self.receiving,
                        "confirmation",
                        Source::Text("unavailable"),
                    )?),
                )
                .await
            }
            Err(error) => {
                self.transition_received(
                    &operation,
                    ControlOperationState::Indeterminate,
                    error,
                    TransitionEvidence::Borrowed(None),
                )
                .await
            }
        };
        drop(update_guard);
        result.map(|operation| operation.state)
    }
}

#[async_trait::async_trait]
impl ControlProgress for OperationProgress {
    async fn validate_completion_evidence(&self, evidence: Value) -> DriverResult<()> {
        self.evidence.preflight(&evidence)
    }
    async fn record_dispatch(&self, phase: ControlSendPhase) -> DriverResult<()> {
        let update_guard = self.updates.lock().await;
        if !self.dispatch_available() {
            return Err(DriverError::InvalidStateError(
                "Control authority has been revoked".into(),
            ));
        }
        (self.check_authority)()?;
        let authorization = match &self.execution {
            ControlExecution::User(user) => Some(
                user.authority
                    .dispatch_authorization(&user.lease)
                    .await
                    .map_err(|error| DriverError::InvalidStateError(error.to_string()))?,
            ),
            ControlExecution::App { .. } => None,
        };
        let operation = self
            .load()
            .await
            .map_err(|error| error.into_received_driver_error(&self.receiving))?;
        let (baselines, prepared) = self
            .feedback
            .prepare(
                self.id,
                self.decisions.as_ref(),
                phase,
                &self.feedback_store,
                self.generation,
                &self.receiving,
            )
            .await?;
        if let Err(error) = self
            .store
            .record_dispatch(
                self.id,
                operation.state,
                operation.phase,
                phase,
                Dispatch {
                    authorization,
                    baselines,
                },
                &self.receiving,
            )
            .await
        {
            if matches!(
                error,
                ControlError::Database(_) | ControlError::AuditReservationExhausted
            ) {
                record_storage_fault(&self.ready, &self.fault, &error);
            }
            return Err(error.into_received_driver_error(&self.receiving));
        }
        if !self.dispatch_available() {
            return Err(DriverError::InvalidStateError(
                "Control authority was revoked during dispatch authorization".into(),
            ));
        }
        (self.check_authority)()?;
        if let Some(prepared) = prepared {
            prepared.arm()?;
        }
        self.changed.notify_one();
        self.all_changed.notify_waiters();
        drop(update_guard);
        Ok(())
    }

    async fn record_selected(&self, evidence: Value) -> DriverResult<()> {
        if evidence.is_null() {
            return Err(DriverError::ValidationError(
                "Null selection evidence is not accepted".into(),
            ));
        }
        let update_guard = self.updates.lock().await;
        let operation = self
            .load()
            .await
            .map_err(|error| error.into_received_driver_error(&self.receiving))?;
        if operation.state == ControlOperationState::Indeterminate {
            self.store
                .reconcile_unresolved(
                    self.id,
                    ControlReconciliation::VerifiedSelectionResponse {
                        reason: "Correlated late Select accepted; sending authority remains closed"
                            .into(),
                        evidence,
                    },
                    &self.receiving,
                )
                .await
                .map_err(|error| error.into_received_driver_error(&self.receiving))?;
            self.changed.notify_one();
            self.all_changed.notify_waiters();
        } else {
            self.transition(
                &operation,
                ControlOperationState::Selected,
                "Correlated selection accepted".into(),
                Some(evidence),
            )
            .await
            .map_err(|error| error.into_received_driver_error(&self.receiving))?;
        }
        drop(update_guard);
        Ok(())
    }

    async fn record_awaiting_termination(&self, evidence: Value) -> DriverResult<()> {
        let update_guard = self.updates.lock().await;
        let operation = self
            .load()
            .await
            .map_err(|error| error.into_received_driver_error(&self.receiving))?;
        if operation.state.is_terminal()
            || matches!(
                operation.state,
                ControlOperationState::Indeterminate | ControlOperationState::AwaitingTermination
            )
        {
            return Ok(());
        }
        self.transition(
            &operation,
            ControlOperationState::AwaitingTermination,
            "Service accepted; correlated protocol completion remains required".into(),
            Some(evidence),
        )
        .await
        .map_err(|error| error.into_received_driver_error(&self.receiving))?;
        drop(update_guard);
        Ok(())
    }

    async fn record_termination(
        &self,
        completion: ProtocolCompletion,
        evidence: Value,
    ) -> DriverResult<()> {
        if evidence.is_null() {
            return Err(DriverError::ValidationError(
                "Null termination evidence is not accepted".into(),
            ));
        }
        let update_guard = self.updates.lock().await;
        let operation = self
            .load()
            .await
            .map_err(|error| error.into_received_driver_error(&self.receiving))?;
        let rejected_selection = completion == ProtocolCompletion::Rejected
            && matches!(
                operation.phase,
                Some(ControlSendPhase::Select | ControlSendPhase::SelectWithValue)
            );
        if !operation.requires_termination
            || !(matches!(
                operation.phase,
                Some(
                    ControlSendPhase::Operate
                        | ControlSendPhase::Action
                        | ControlSendPhase::ParameterWrite
                )
            ) || rejected_selection)
            || operation
                .phase
                .is_none_or(|phase| operation.phase_mask & phase.bit() == 0)
            || (completion == ProtocolCompletion::Partial
                && (operation.requires_release
                    || !matches!(
                        operation.phase,
                        Some(ControlSendPhase::Action | ControlSendPhase::Operate)
                    )))
        {
            return Err(DriverError::InvalidStateError(
                "Protocol completion requires the original termination-bearing dispatch grant"
                    .into(),
            ));
        }
        let state = match completion {
            ProtocolCompletion::Succeeded => ControlOperationState::ProtocolSucceeded,
            ProtocolCompletion::Rejected => ControlOperationState::ProtocolRejected,
            ProtocolCompletion::Partial => ControlOperationState::PartialProtocolCompleted,
        };
        if operation.state == state {
            return Ok(());
        }
        let reason =
            "Verified termination bound to the original association and command".to_string();
        if operation.requires_release && !rejected_selection {
            let outcome = if completion == ProtocolCompletion::Succeeded {
                ControlOutcome::ProtocolSucceeded {
                    evidence,
                    response: None,
                }
            } else {
                ControlOutcome::ProtocolRejected { evidence }
            };
            self.store
                .retain_operate(
                    self.id,
                    operation.state,
                    outcome,
                    "Verified termination retains the operate-many selection",
                    &self.receiving,
                )
                .await
                .map_err(|error| error.into_received_driver_error(&self.receiving))?;
            self.changed.notify_one();
            self.all_changed.notify_waiters();
            drop(update_guard);
            return Ok(());
        }
        if operation.state == ControlOperationState::Indeterminate {
            self.store
                .reconcile_unresolved(
                    self.id,
                    ControlReconciliation::VerifiedCompletion {
                        state,
                        reason,
                        evidence,
                    },
                    &self.receiving,
                )
                .await
                .map_err(|error| error.into_received_driver_error(&self.receiving))?;
        } else {
            self.transition(&operation, state, reason, Some(evidence))
                .await
                .map_err(|error| error.into_received_driver_error(&self.receiving))?;
        }
        self.changed.notify_one();
        self.all_changed.notify_waiters();
        drop(update_guard);
        Ok(())
    }

    async fn record_release_pending(&self, outcome: ControlOutcome) -> DriverResult<()> {
        let update_guard = self.updates.lock().await;
        let operation = self
            .load()
            .await
            .map_err(|error| error.into_received_driver_error(&self.receiving))?;
        if !operation.requires_release
            || operation.phase != Some(ControlSendPhase::Operate)
            || !matches!(
                &outcome,
                ControlOutcome::ServiceAccepted {
                    response: Some(response)
                } if !operation.requires_termination && !response.is_null()
            ) && !matches!(
                &outcome,
                ControlOutcome::ProtocolRejected { evidence } if !evidence.is_null()
            )
        {
            return Err(DriverError::InvalidStateError(
                "retained selection requires an exact normal Operate result or service rejection"
                    .into(),
            ));
        }
        self.store
            .retain_operate(
                self.id,
                operation.state,
                outcome,
                "Correlated Operate result retains the remote selection",
                &self.receiving,
            )
            .await
            .map_err(|error| error.into_received_driver_error(&self.receiving))?;
        self.changed.notify_one();
        self.all_changed.notify_waiters();
        drop(update_guard);
        Ok(())
    }

    async fn record_selection_released(&self, evidence: Value) -> DriverResult<()> {
        if evidence.is_null() {
            return Err(DriverError::ValidationError(
                "Null Cancel response evidence is not accepted".into(),
            ));
        }
        let update_guard = self.updates.lock().await;
        let operation = self
            .load()
            .await
            .map_err(|error| error.into_received_driver_error(&self.receiving))?;
        if !operation.requires_release
            || operation.phase != Some(ControlSendPhase::Cancel)
            || operation.phase_mask & ControlSendPhase::Operate.bit() == 0
        {
            return Err(DriverError::InvalidStateError(
                "Cancel cannot release an unretained control selection".into(),
            ));
        }
        let state = self
            .store
            .retained_outcome_state(self.id)
            .await
            .map_err(|error| error.into_received_driver_error(&self.receiving))?;
        let reason = "Correlated Cancel released the selection after its recorded Operate result";
        let release_evidence = json_copy::fields(
            &self.receiving,
            &[
                ("cancel", Source::Value(&evidence)),
                ("operateResultState", Source::State(&state)),
            ],
        )
        .map_err(|error| ControlError::from(error).into_received_driver_error(&self.receiving))?;
        release_evidence
            .consume(|release_evidence| async {
                if operation.state == ControlOperationState::Indeterminate {
                    self.store
                        .reconcile_unresolved(
                            self.id,
                            ControlReconciliation::VerifiedReleaseResponse {
                                state,
                                reason: reason.into(),
                                evidence: release_evidence,
                            },
                            &self.receiving,
                        )
                        .await
                        .map_err(|error| error.into_received_driver_error(&self.receiving))?;
                } else {
                    self.transition(&operation, state, reason.into(), Some(release_evidence))
                        .await
                        .map_err(|error| error.into_received_driver_error(&self.receiving))?;
                }
                Ok::<(), DriverError>(())
            })
            .await?;
        self.changed.notify_one();
        self.all_changed.notify_waiters();
        drop(update_guard);
        Ok(())
    }

    async fn record_selection_cancelled(&self, evidence: Value) -> DriverResult<()> {
        if evidence.is_null() {
            return Err(DriverError::ValidationError(
                "Null Cancel response evidence is not accepted".into(),
            ));
        }
        let update_guard = self.updates.lock().await;
        let operation = self
            .load()
            .await
            .map_err(|error| error.into_received_driver_error(&self.receiving))?;
        if operation.phase != Some(ControlSendPhase::Cancel)
            || operation.phase_mask & ControlSendPhase::Cancel.bit() == 0
            || operation.phase_mask
                & (ControlSendPhase::Select.bit() | ControlSendPhase::SelectWithValue.bit())
                == 0
            || operation.phase_mask & ControlSendPhase::Operate.bit() != 0
        {
            return Err(DriverError::InvalidStateError(
                "Cancel cannot conclude a control that was not selected without Operate".into(),
            ));
        }
        let reason = "Correlated Cancel released a selection before Operate";
        if operation.state == ControlOperationState::Indeterminate {
            self.store
                .reconcile_unresolved(
                    self.id,
                    ControlReconciliation::VerifiedCancelResponse {
                        reason: reason.into(),
                        evidence,
                    },
                    &self.receiving,
                )
                .await
                .map_err(|error| error.into_received_driver_error(&self.receiving))?;
        } else {
            self.transition(
                &operation,
                ControlOperationState::Cancelled,
                reason.into(),
                Some(evidence),
            )
            .await
            .map_err(|error| error.into_received_driver_error(&self.receiving))?;
        }
        self.changed.notify_one();
        self.all_changed.notify_waiters();
        drop(update_guard);
        Ok(())
    }
}

/// Stream a bounded number of Unicode scalar values without an intermediate String.
struct DiagnosticPrefix<'a, T: Display + ?Sized>(&'a T, usize);
impl<T: Display + ?Sized> Display for DiagnosticPrefix<'_, T> {
    fn fmt(&self, output: &mut Formatter<'_>) -> FmtResult {
        struct PrefixWriter<'a, W: Write + ?Sized> {
            output: &'a mut W,
            remaining: usize,
        }
        impl<W: Write + ?Sized> Write for PrefixWriter<'_, W> {
            fn write_str(&mut self, value: &str) -> FmtResult {
                let end = value
                    .char_indices()
                    .nth(self.remaining)
                    .map_or(value.len(), |(index, _)| index);
                let prefix = &value[..end];
                self.remaining = self.remaining.saturating_sub(prefix.chars().count());
                self.output.write_str(prefix)
            }
        }
        write!(
            PrefixWriter {
                output,
                remaining: self.1
            },
            "{}",
            self.0
        )
    }
}

/// One actual fixed-capacity receiver for the first bounded control fault.
struct ControlFault {
    state: StdMutex<(bool, String)>,
    _capacity: ByteLease,
}
impl ControlFault {
    fn new(original: &ByteBudget) -> NGResult<Self> {
        // At most 1024 UTF-8 scalar values occupy at most 4096 bytes.
        let capacity = original.reserve(4096).ok_or(NGError::DataAdmission)?;
        let mut text = String::new();
        text.try_reserve_exact(4096)
            .map_err(|_| NGError::DataAdmission)?;
        if text.capacity() != 4096 {
            return Err(NGError::DataAdmission);
        }
        Ok(Self {
            state: StdMutex::new((false, text)),
            _capacity: capacity,
        })
    }
    fn record(&self, reason: &(impl Display + ?Sized)) {
        let prefix = DiagnosticPrefix(reason, 1024);
        error!(reason=%prefix, "New control dispatch is blocked by a durable progress failure");
        self.store_first(&prefix);
    }

    /// Preserve the first diagnostic within its original fixed-capacity backing.
    fn store_first(&self, reason: &impl Display) -> bool {
        let Ok(mut state) = self.state.lock() else {
            return false;
        };
        if state.0 {
            return false;
        }
        state.1.clear();
        if write!(&mut state.1, "{reason}").is_err() {
            state.1.clear();
            state
                .1
                .push_str("Control fault diagnostic formatting failed");
        }
        state.0 = true;
        true
    }

    /// Expose a failed registry on the original status and dispatch admission paths.
    fn observe_registry(
        &self,
        registry: &LiveControlRegistry<OperationProgress>,
        ready: &AtomicBool,
        shutdown: &CancellationToken,
    ) -> bool {
        if registry.is_available() {
            return true;
        }
        ready.store(false, Ordering::Release);
        let reason = "Live control cancellation registry is unavailable";
        if !shutdown.is_cancelled() && self.store_first(&reason) {
            error!(
                reason,
                "New control dispatch is blocked by a registry failure"
            );
        }
        false
    }
    /// Admit the copied diagnostic before allocation while preserving the original lock scope.
    fn snapshot(&self, receiving: &DataLease) -> NGResult<Option<String>> {
        self.state
            .lock()
            .map(|state| {
                state
                    .0
                    .then(|| receiving.format(format_args!("{}", state.1)))
                    .transpose()
            })
            .unwrap_or_else(|_| {
                receiving
                    .format(format_args!("Control fault registry is unavailable"))
                    .map(Some)
            })
            .map_err(|_| NGError::DataAdmission)
    }
}

/// Freeze sending and hand the diagnostic into the actual bounded fault receiver.
fn record_storage_fault(
    ready: &AtomicBool,
    fault: &ControlFault,
    reason: &(impl Display + ?Sized),
) {
    ready.store(false, Ordering::Release);
    fault.record(reason);
}

/// Cross the dynamic-library runtime boundary before using host SQLx or Tokio resources.
struct HostControlProgress {
    runtime: Handle,
    inner: Arc<OperationProgress>,
}

impl HostControlProgress {
    /// Only the existing eight native task labels reach this receiving diagnostic adapter.
    fn task_error(receiving: &DataLease, label: &str, error: JoinError) -> DriverError {
        receiving
            .budget()
            .format(format_args!("Host {label} task failed: {error}"))
            .map(DriverError::received_execution)
            .unwrap_or(DriverError::DataAdmission)
    }
}

#[async_trait::async_trait]
impl ControlProgress for HostControlProgress {
    async fn validate_completion_evidence(&self, evidence: Value) -> DriverResult<()> {
        let inner = Arc::clone(&self.inner);
        AbortOnDropHandle::new(
            self.runtime
                .spawn(async move { inner.validate_completion_evidence(evidence).await }),
        )
        .await
        .map_err(|error| Self::task_error(&self.inner.receiving, "audit preflight", error))?
    }
    async fn record_dispatch(&self, phase: ControlSendPhase) -> DriverResult<()> {
        let inner = Arc::clone(&self.inner);
        AbortOnDropHandle::new(
            self.runtime
                .spawn(async move { inner.record_dispatch(phase).await }),
        )
        .await
        .map_err(|error| Self::task_error(&self.inner.receiving, "dispatch journal", error))?
    }
    async fn record_selected(&self, evidence: Value) -> DriverResult<()> {
        let inner = Arc::clone(&self.inner);
        AbortOnDropHandle::new(
            self.runtime
                .spawn(async move { inner.record_selected(evidence).await }),
        )
        .await
        .map_err(|error| Self::task_error(&self.inner.receiving, "selection journal", error))?
    }
    async fn record_awaiting_termination(&self, evidence: Value) -> DriverResult<()> {
        let inner = Arc::clone(&self.inner);
        AbortOnDropHandle::new(
            self.runtime
                .spawn(async move { inner.record_awaiting_termination(evidence).await }),
        )
        .await
        .map_err(|error| Self::task_error(&self.inner.receiving, "acceptance journal", error))?
    }
    async fn record_termination(
        &self,
        completion: ProtocolCompletion,
        evidence: Value,
    ) -> DriverResult<()> {
        let inner = Arc::clone(&self.inner);
        AbortOnDropHandle::new(
            self.runtime
                .spawn(async move { inner.record_termination(completion, evidence).await }),
        )
        .await
        .map_err(|error| Self::task_error(&self.inner.receiving, "termination journal", error))?
    }

    async fn record_release_pending(&self, outcome: ControlOutcome) -> DriverResult<()> {
        let inner = Arc::clone(&self.inner);
        AbortOnDropHandle::new(
            self.runtime
                .spawn(async move { inner.record_release_pending(outcome).await }),
        )
        .await
        .map_err(|error| Self::task_error(&self.inner.receiving, "retained-result", error))?
    }

    async fn record_selection_released(&self, evidence: Value) -> DriverResult<()> {
        let inner = Arc::clone(&self.inner);
        AbortOnDropHandle::new(
            self.runtime
                .spawn(async move { inner.record_selection_released(evidence).await }),
        )
        .await
        .map_err(|error| Self::task_error(&self.inner.receiving, "selection-release", error))?
    }

    async fn record_selection_cancelled(&self, evidence: Value) -> DriverResult<()> {
        let inner = Arc::clone(&self.inner);
        AbortOnDropHandle::new(
            self.runtime
                .spawn(async move { inner.record_selection_cancelled(evidence).await }),
        )
        .await
        .map_err(|error| Self::task_error(&self.inner.receiving, "selection-cancel", error))?
    }
}

#[cfg(test)]
#[path = "../../tests/unit/control/mod.rs"]
pub(crate) mod tests;

#[cfg(test)]
#[path = "../../tests/unit/control/status.rs"]
mod status_tests;

#[cfg(test)]
#[path = "../../tests/unit/control/history_preflight.rs"]
mod history_preflight_tests;

#[cfg(test)]
#[path = "../../tests/unit/control/read/mod.rs"]
mod read_tests;

#[cfg(test)]
#[path = "../../tests/unit/control/finite_error.rs"]
mod finite_error_tests;
