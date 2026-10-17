//! Own control requests independently of HTTP lifetimes, with durable phase fencing.

use chrono::Utc;
use futures::FutureExt;
use ng_gateway_error::{NGError, NGResult};
use ng_gateway_models::{
    authentication::{AuthenticatedPrincipal, AuthenticationAuthority, ControlAuthorizationLease},
    domain::control::{
        ControlCapacity, ControlOperation, ControlOperationEvent, ControlReconciliation,
        ControlRegistration, ControlTransition,
    },
    domain::control_request::CancelControlRequest,
    settings::ControlSettings,
};
use ng_gateway_repository::control_operation::{
    ControlError, ControlOperationRepository, RegistrationOutcome,
};
use ng_gateway_sdk::{
    control::{
        ControlContext, ControlIdentity, ControlOutcome, ControlProgress, ControlSendPhase,
        ControlTarget, ProtocolCompletion,
    },
    control_operation::ControlOperationState,
    error::{DriverError, DriverResult},
};
use sea_orm::{DatabaseConnection, DbErr, RuntimeErr, TransactionTrait};
use serde_json::{json, Value};
use std::{
    collections::BTreeMap,
    future::Future,
    panic::AssertUnwindSafe,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex as StdMutex, Weak,
    },
    time::{Duration, Instant},
};
use tokio::{
    sync::{oneshot, Mutex, Notify, Semaphore},
    task::JoinSet,
};
use tokio_util::sync::CancellationToken;
use tracing::{error, warn};
use uuid::Uuid;

/// All fields are resolved by the authenticated host, never copied from a client authority claim.
pub(crate) struct ControlAdmission {
    count: tokio::sync::OwnedSemaphorePermit,
    bytes: tokio::sync::OwnedSemaphorePermit,
}

impl ControlAdmission {
    pub(crate) fn release(self) {
        let Self { count, bytes } = self;
        drop(bytes);
        drop(count);
    }
}

/// One admitted, resolved intent and its exact runtime authority.
pub(crate) struct ControlUserAuthorization {
    pub authority: Arc<dyn AuthenticationAuthority>,
    pub lease: Arc<ControlAuthorizationLease>,
}

/// The coordinator retains user authority until native execution is fully concluded.
pub(crate) struct ControlLaunch {
    pub user_authority: Option<ControlUserAuthorization>,
    pub admission: ControlAdmission,
    pub registration: ControlRegistration,
    pub target: ControlTarget,
    pub deadline: Instant,
    pub source_cancel: Option<CancellationToken>,
    /// Revalidate the exact live runtime and authenticated source before and after a durable grant.
    pub check_authority: Arc<dyn Fn() -> DriverResult<()> + Send + Sync>,
}

/// A bounded owner for registration, execution, completion and crash recovery.
pub(crate) struct ControlCoordinator {
    db: DatabaseConnection,
    settings: ControlSettings,
    capacity: ControlCapacity,
    pending: Arc<Semaphore>,
    preflight_pending: Arc<Semaphore>,
    preflight_bytes: Arc<Semaphore>,
    bytes: Arc<Semaphore>,
    tasks: Mutex<JoinSet<NGResult<()>>>,
    cancel: CancellationToken,
    ready: Arc<AtomicBool>,
    fault: Arc<StdMutex<Option<String>>>,
    runtime: tokio::runtime::Handle,
    changed: Arc<Notify>,
    /// Entries exist only while their bounded, joinable original invocation is retained.
    active: Arc<StdMutex<BTreeMap<Uuid, Weak<OperationProgress>>>>,
}

/// Drop removes only this invocation's live cancellation eligibility.
struct ActiveControl {
    id: Uuid,
    progress: Weak<OperationProgress>,
    registry: Arc<StdMutex<BTreeMap<Uuid, Weak<OperationProgress>>>>,
}

impl Drop for ActiveControl {
    fn drop(&mut self) {
        match self.registry.lock() {
            Ok(mut entries) => {
                if entries
                    .get(&self.id)
                    .is_some_and(|entry| Weak::ptr_eq(entry, &self.progress))
                {
                    entries.remove(&self.id);
                }
            }
            Err(error) => error!(%error, "Active control registry is poisoned"),
        }
    }
}

impl ControlCoordinator {
    pub(crate) fn new(db: DatabaseConnection, settings: ControlSettings) -> NGResult<Arc<Self>> {
        settings.validate()?;
        let runtime = tokio::runtime::Handle::try_current()
            .map_err(|error| NGError::InitializationError(error.to_string()))?;
        Ok(Arc::new(Self {
            db,
            runtime,
            changed: Arc::new(Notify::new()),
            capacity: ControlCapacity::from(&settings),
            pending: Arc::new(Semaphore::new(settings.max_pending)),
            preflight_pending: Arc::new(Semaphore::new(settings.max_preflight)),
            preflight_bytes: Arc::new(Semaphore::new(settings.max_preflight_bytes)),
            bytes: Arc::new(Semaphore::new(settings.max_pending_bytes)),
            settings,
            tasks: Mutex::new(JoinSet::new()),
            cancel: CancellationToken::new(),
            ready: Arc::new(AtomicBool::new(false)),
            fault: Arc::new(StdMutex::new(None)),
            active: Arc::new(StdMutex::new(BTreeMap::new())),
        }))
    }

    /// Must finish before enabling any new control entry point in this process.
    pub(crate) async fn recover(&self) -> NGResult<()> {
        ControlOperationRepository::recover_after_restart(&self.db, Utc::now())
            .await
            .map_err(NGError::from)?;
        self.ready.store(true, Ordering::Release);
        Ok(())
    }

    /// A short-lived lookup budget remains independent from unfinished physical executions.
    pub(crate) fn admit_preflight(&self) -> NGResult<ControlAdmission> {
        let count = Arc::clone(&self.preflight_pending)
            .try_acquire_owned()
            .map_err(|_| NGError::ResourceExhausted("Control preflight requests".into()))?;
        let bytes = Arc::clone(&self.preflight_bytes)
            .try_acquire_many_owned(u32::try_from(self.settings.max_request_bytes)?)
            .map_err(|_| NGError::ResourceExhausted("Control preflight bytes".into()))?;
        Ok(ControlAdmission { count, bytes })
    }

    /// Bound accepted resolution/execution; release only after native completion is recorded.
    pub(crate) fn admit(&self) -> NGResult<ControlAdmission> {
        let count = Arc::clone(&self.pending)
            .try_acquire_owned()
            .map_err(|_| NGError::ResourceExhausted("Pending controls".into()))?;
        // Reserve the validated request upper bound, rather than undercounting retained JSON.
        let bytes = Arc::clone(&self.bytes)
            .try_acquire_many_owned(u32::try_from(self.settings.max_request_bytes)?)
            .map_err(|_| NGError::ResourceExhausted("Pending control request bytes".into()))?;
        Ok(ControlAdmission { count, bytes })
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

    pub(crate) fn status(
        &self,
    ) -> ng_gateway_models::domain::control_request::ControlServiceStatus {
        ng_gateway_models::domain::control_request::ControlServiceStatus {
            available: self.ready.load(Ordering::Acquire) && !self.cancel.is_cancelled(),
            fault: self
                .fault
                .lock()
                .map(|fault| fault.clone())
                .unwrap_or_else(|_| Some("Control fault registry is unavailable".into())),
            active_operations: self
                .settings
                .max_pending
                .saturating_sub(self.pending.available_permits()),
            maximum_active_operations: self.settings.max_pending,
        }
    }

    pub(crate) fn capacity(&self) -> &ControlCapacity {
        &self.capacity
    }

    /// Historical or recovered operations never acquire a new cancellation owner.
    pub(crate) fn has_live_owner(&self, id: Uuid) -> bool {
        self.active
            .lock()
            .is_ok_and(|entries| entries.get(&id).and_then(Weak::upgrade).is_some())
    }

    /// The request remains owned through SQL commit even when HTTP leaves.
    pub(crate) async fn request_cancellation(
        self: &Arc<Self>,
        id: Uuid,
        request: CancelControlRequest,
        principal: AuthenticatedPrincipal,
        policy_revision: i64,
    ) -> NGResult<ControlOperation> {
        let admission = self.admit_preflight()?;
        let progress = self
            .active
            .lock()
            .map_err(|_| NGError::ServiceUnavailable)?
            .get(&id)
            .and_then(Weak::upgrade);
        if progress.is_none()
            && self
                .get(id)
                .await?
                .is_none_or(|operation| operation.cancellation.is_none())
        {
            return Err(NGError::ConfigurationConflict(
                "Original control invocation is no longer retained".into(),
            ));
        }
        let (send, receive) = oneshot::channel();
        let owner = Arc::clone(self);
        let mut tasks = self.tasks.lock().await;
        if !self.ready.load(Ordering::Acquire) || self.cancel.is_cancelled() {
            return Err(NGError::ServiceUnavailable);
        }
        tasks.spawn_on(
            async move {
                let guard = match &progress {
                    Some(progress) => Some(progress.updates.lock().await),
                    None => None,
                };
                let result = async {
                    if let Some(progress) = &progress {
                        if progress.load().await?.cancellation.is_none() {
                            if !progress.ready.load(Ordering::Acquire)
                                || progress.owner_cancel.is_cancelled()
                                || progress.cancellation.is_cancelled()
                                || !owner.has_live_owner(id)
                            {
                                return Err(NGError::ConfigurationConflict(
                                    "Original control authority is no longer live".into(),
                                ));
                            }
                            (progress.check_authority)().map_err(|error| {
                                NGError::ConfigurationConflict(error.to_string())
                            })?;
                        }
                    }
                    let result = ControlOperationRepository::request_cancellation(
                        &owner.db,
                        id,
                        &request,
                        &principal,
                        policy_revision,
                    )
                    .await?;
                    if let Some(progress) = &progress {
                        progress.changed.notify_one();
                        progress.all_changed.notify_waiters();
                    }
                    Ok(result)
                }
                .await;
                drop(guard);
                let _ = send.send(result);
                admission.release();
                Ok(())
            },
            &self.runtime,
        );
        drop(tasks);
        receive.await.map_err(|_| {
            NGError::ShutdownError(
                "Cancellation owner ended; query the original operation before retrying".into(),
            )
        })?
    }

    pub(crate) async fn existing(
        &self,
        principal: &str,
        scope: &str,
        key: &str,
        request: &Value,
    ) -> NGResult<Option<ControlOperation>> {
        ControlOperationRepository::get_by_idempotency(
            &self.db,
            principal,
            scope,
            key,
            request,
            &self.capacity,
        )
        .await
        .map_err(NGError::from)
    }

    pub(crate) async fn find(
        &self,
        principal: &str,
        key: &str,
    ) -> NGResult<Option<ControlOperation>> {
        let preflight = self.admit_preflight()?;
        let result = ControlOperationRepository::find_by_identity(
            &self.db,
            principal,
            "control",
            key,
            &self.capacity,
        )
        .await
        .map_err(NGError::from);
        preflight.release();
        result
    }

    pub(crate) async fn get(&self, id: Uuid) -> NGResult<Option<ControlOperation>> {
        ControlOperationRepository::get(&self.db, id)
            .await
            .map_err(NGError::from)
    }

    pub(crate) async fn snapshot(
        &self,
        id: Uuid,
    ) -> NGResult<Option<(ControlOperation, Vec<ControlOperationEvent>)>> {
        let transaction = self.db.begin().await?;
        let operation = ControlOperationRepository::get(&transaction, id)
            .await
            .map_err(NGError::from)?;
        let result = match operation {
            Some(operation) => Some((
                operation,
                ControlOperationRepository::get_events(&transaction, id)
                    .await
                    .map_err(NGError::from)?,
            )),
            None => None,
        };
        transaction.commit().await?;
        Ok(result)
    }

    /// Wait for durable execution evidence without holding a protocol receive loop.
    pub(crate) async fn wait(&self, id: Uuid, deadline: Instant) -> NGResult<ControlOperation> {
        loop {
            let notified = self.changed.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            let operation = self.get(id).await?.ok_or_else(|| {
                NGError::ConfigurationError("Control operation is missing".into())
            })?;
            if operation.state.is_terminal()
                || operation.state == ControlOperationState::Indeterminate
                || Instant::now() >= deadline
            {
                return Ok(operation);
            }
            tokio::select! {
                _ = self.cancel.cancelled() => return Ok(operation),
                _ = tokio::time::sleep_until(tokio::time::Instant::from_std(deadline)) => {},
                _ = notified => {},
            }
        }
    }

    pub(crate) async fn reconcile(
        &self,
        id: Uuid,
        principal: String,
        expected_fingerprint: String,
        reason: String,
        evidence: Value,
    ) -> NGResult<ControlOperation> {
        let operation = self.get(id).await?.ok_or_else(|| {
            NGError::ConfigurationError("Control operation does not exist".into())
        })?;
        if operation.fingerprint != expected_fingerprint {
            return Err(NGError::ConfigurationConflict(
                "Displayed operation fingerprint does not match the operation being verified"
                    .into(),
            ));
        }
        ControlOperationRepository::reconcile_unresolved(
            &self.db,
            id,
            ControlReconciliation::Operator {
                principal,
                reason,
                evidence,
            },
        )
        .await
        .map_err(NGError::from)
    }

    /// Persist and acknowledge registration; the owned task survives caller disconnection.
    pub(crate) async fn launch<F, Fut>(
        self: &Arc<Self>,
        launch: ControlLaunch,
        execute: F,
    ) -> NGResult<ControlOperation>
    where
        F: FnOnce(ControlContext) -> Fut + Send + 'static,
        Fut: Future<Output = DriverResult<ControlOutcome>> + Send + 'static,
    {
        if !self.ready.load(Ordering::Acquire) || self.cancel.is_cancelled() {
            return Err(NGError::ServiceUnavailable);
        }
        if launch.registration.channel_id != launch.target.channel_id
            || launch.registration.binding != launch.target.binding
            || launch.registration.configuration_revision != launch.target.configuration_revision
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
        let mut tasks =
            tokio::time::timeout_at(tokio::time::Instant::from_std(deadline), self.tasks.lock())
                .await
                .map_err(|_| NGError::Timeout(Duration::ZERO))?;
        while let Some(result) = tasks.try_join_next() {
            match result {
                Ok(Ok(())) => {}
                Ok(Err(error)) => {
                    error!(%error, "Control owner retained an unconfirmed durable outcome")
                }
                Err(error) => {
                    self.fail_storage(&format!("Control owner ended unexpectedly: {error}"))
                }
            }
        }
        if !self.ready.load(Ordering::Acquire) || self.cancel.is_cancelled() {
            return Err(NGError::ServiceUnavailable);
        }
        tasks.spawn_on(async move {
            let admission = launch.admission;
            let registration = launch.registration;
            let operation = match ControlOperationRepository::register(&owner.db, registration.clone(), &owner.capacity).await {
                Ok(RegistrationOutcome::Existing(operation)) => {
                    let _ = reply.send(Ok(operation));
                    admission.release();
                    return Ok(());
                }
                Ok(RegistrationOutcome::Created(operation)) => operation,
                Err(error) => {
                    let uncertain_commit = matches!(error, ControlError::Database(_));
                    let _ = reply.send(Err(NGError::from(error)));
                    if uncertain_commit { owner.cancel_unacknowledged_registration(&registration).await?; }
                    admission.release();
                    return Ok(());
                }
            };
            let cancellation = launch.source_cancel.map(|source| source.child_token())
                .unwrap_or_else(|| owner.cancel.child_token());
            let progress = Arc::new(OperationProgress {
                db: owner.db.clone(), id: operation.operation_id, updates: Mutex::new(()), changed: Notify::new(), all_changed: Arc::clone(&owner.changed),
                user_authority: launch.user_authority, check_authority: launch.check_authority, fault: Arc::clone(&owner.fault),
                cancellation: cancellation.clone(), owner_cancel: owner.cancel.clone(), ready: Arc::clone(&owner.ready),
            });
            let context = ControlContext::new(ControlIdentity {
                operation_id: operation.operation_id,
                principal: Arc::from(operation.principal.as_str()), scope: Arc::from(operation.scope.as_str()),
                idempotency_key: Arc::from(operation.idempotency_key.as_str()),
            }, launch.target, launch.deadline, cancellation, Arc::new(HostControlProgress { runtime: owner.runtime.clone(), inner: Arc::clone(&progress) }));
            let _active = {
                let weak = Arc::downgrade(&progress);
                owner.active.lock().map_err(|_| NGError::ServiceUnavailable)?.insert(progress.id, weak.clone());
                ActiveControl { id: progress.id, progress: weak, registry: Arc::clone(&owner.active) }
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
                    _ = tokio::time::sleep_until(context.deadline().into()) => Some(false),
                    result = &mut execution => {
                        // This branch returns its result without dropping an unfinished driver owner.
                        let completed = owner.complete_operation(&progress, &context, result.unwrap_or_else(|_| Err(DriverError::ExecutionError("Control executor panicked; dispatched effects are unknown".into()))), None).await;
                        admission.release();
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
            admission.release();
            completed
        }, &self.runtime);
        drop(tasks);
        tokio::select! {
            biased;
            _ = self.cancel.cancelled() => Err(NGError::ServiceUnavailable),
            _ = tokio::time::sleep_until(tokio::time::Instant::from_std(deadline)) => Err(NGError::Timeout(Duration::ZERO)),
            result = result => result.map_err(|_| NGError::ShutdownError("Control registration owner ended; retry using the same idempotency key".into()))?,
        }
    }

    /// Cancellation revokes sending immediately; only persistence may be retried here.
    async fn expire_owned(&self, progress: &OperationProgress, cancelled: bool) -> NGResult<()> {
        for attempt in 1..=self.settings.persistence_max_attempts {
            match progress.expire(cancelled).await {
                Ok(_) => return Ok(()),
                Err(error)
                    if retryable_storage(&error)
                        && attempt < self.settings.persistence_max_attempts =>
                {
                    tokio::time::sleep(Duration::from_millis(self.settings.persistence_retry_ms))
                        .await;
                }
                Err(error) => {
                    self.fail_storage(&error.to_string());
                    return Err(NGError::from(error));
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
        context: &ControlContext,
        result: DriverResult<ControlOutcome>,
        early_persistence_failure: Option<NGError>,
    ) -> NGResult<()> {
        let owner = self;
        // No retry invokes execute again: only durable evidence can be retried.
        let mut attempts = 0;
        let mut expired = false;
        let mut completion_recorded = false;
        loop {
            attempts += 1;
            let persisted = async {
                let operation = if expired {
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
                if !completion_recorded {
                    let evidence = match &result {
                        Ok(outcome) => json!({"driverCompletion":outcome}),
                        Err(error) => json!({"driverCompletionError":error.to_string()}),
                    };
                    ControlOperationRepository::record_completion_evidence(
                        &owner.db,
                        progress.id,
                        evidence,
                    )
                    .await?;
                    completion_recorded = true;
                    progress.all_changed.notify_waiters();
                }
                Ok::<_, ControlError>(operation)
            }
            .await;
            match persisted {
                Ok(operation) if operation.state == ControlOperationState::AwaitingTermination => {
                    tokio::select! {
                        biased;
                        _ = owner.cancel.cancelled() => { context.cancellation().cancel(); },
                        _ = context.cancellation().cancelled() => {},
                        _ = tokio::time::sleep_until(tokio::time::Instant::from_std(context.deadline())) => {},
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
                    if retryable_storage(&error)
                        && attempts < owner.settings.persistence_max_attempts
                        && !owner.cancel.is_cancelled() =>
                {
                    warn!(operation_id=%progress.id, %error, "Control evidence remains unconfirmed; retrying persistence only");
                    tokio::select! {
                        _ = owner.cancel.cancelled() => return Err(NGError::from(error)),
                        _ = tokio::time::sleep(Duration::from_millis(owner.settings.persistence_retry_ms)) => {}
                    }
                }
                Err(error) => {
                    owner.fail_storage(&error.to_string());
                    if matches!(error, ControlError::Database(_)) {
                        return Err(NGError::from(error));
                    }
                    return progress
                        .quarantine(&error.to_string())
                        .await
                        .map(|_| ())
                        .map_err(NGError::from);
                }
            }
        }
    }

    async fn cancel_unacknowledged_registration(
        &self,
        registration: &ControlRegistration,
    ) -> NGResult<()> {
        let id = registration.operation_id;
        let mut attempts = 0;
        loop {
            attempts += 1;
            let attempt = async {
                let Some(operation) = ControlOperationRepository::get_by_idempotency(
                    &self.db,
                    &registration.principal,
                    &registration.scope,
                    &registration.idempotency_key,
                    &registration.client_request,
                    &self.capacity,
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
                ControlOperationRepository::record_transition(
                    &self.db,
                    id,
                    operation.state,
                    operation.phase,
                    ControlTransition {
                        state: ControlOperationState::Cancelled,
                        reason: "Registration could not be acknowledged; no execution was started"
                            .into(),
                        evidence: None,
                    },
                )
                .await?;
                Ok::<(), ControlError>(())
            }
            .await;
            match attempt {
                Ok(()) => return Ok(()),
                Err(error)
                    if retryable_storage(&error)
                        && attempts < self.settings.persistence_max_attempts
                        && !self.cancel.is_cancelled() =>
                {
                    warn!(operation_id=%id, %error, "Unacknowledged registration cleanup awaits durable storage");
                    tokio::select! {
                        _ = self.cancel.cancelled() => return Err(NGError::from(error)),
                        _ = tokio::time::sleep(Duration::from_millis(self.settings.persistence_retry_ms)) => {},
                    }
                }
                Err(error) => {
                    self.fail_storage(&error.to_string());
                    return Err(NGError::from(error));
                }
            }
        }
    }

    fn fail_storage(&self, reason: &str) {
        record_storage_fault(&self.ready, &self.fault, reason);
    }

    pub(crate) async fn shutdown(&self) -> NGResult<()> {
        self.ready.store(false, Ordering::Release);
        self.cancel.cancel();
        let mut tasks = self.tasks.lock().await;
        let mut failure = None;
        while let Some(result) = tasks.join_next().await {
            match result {
                Ok(Ok(())) => {}
                Ok(Err(error)) => {
                    failure.get_or_insert_with(|| error.to_string());
                }
                Err(error) => {
                    failure.get_or_insert_with(|| error.to_string());
                }
            }
        }
        match failure {
            Some(reason) => Err(NGError::ShutdownError(reason)),
            None => Ok(()),
        }
    }
}

struct OperationProgress {
    user_authority: Option<ControlUserAuthorization>,
    db: DatabaseConnection,
    id: Uuid,
    updates: Mutex<()>,
    changed: Notify,
    all_changed: Arc<Notify>,
    fault: Arc<StdMutex<Option<String>>>,
    cancellation: CancellationToken,
    owner_cancel: CancellationToken,
    ready: Arc<AtomicBool>,
    check_authority: Arc<dyn Fn() -> DriverResult<()> + Send + Sync>,
}

impl OperationProgress {
    async fn load(&self) -> Result<ControlOperation, ControlError> {
        ControlOperationRepository::get(&self.db, self.id)
            .await?
            .ok_or(ControlError::Missing(self.id))
    }

    async fn transition(
        &self,
        operation: &ControlOperation,
        state: ControlOperationState,
        reason: String,
        evidence: Option<Value>,
    ) -> Result<ControlOperation, ControlError> {
        let result = ControlOperationRepository::record_transition(
            &self.db,
            self.id,
            operation.state,
            operation.phase,
            ControlTransition {
                state,
                reason,
                evidence,
            },
        )
        .await?;
        self.changed.notify_one();
        self.all_changed.notify_waiters();
        Ok(result)
    }

    async fn quarantine(&self, reason: &str) -> Result<ControlOperation, ControlError> {
        let update_guard = self.updates.lock().await;
        let operation = self.load().await?;
        if operation.state.is_terminal()
            || matches!(
                operation.state,
                ControlOperationState::Indeterminate | ControlOperationState::ReleasePendingLate
            )
        {
            return Ok(operation);
        }
        let result = self
            .transition(
                &operation,
                ControlOperationState::Indeterminate,
                "Control evidence could not be accepted; no automatic retry is permitted".into(),
                Some(json!({"contractViolation":reason.chars().take(1024).collect::<String>()})),
            )
            .await;
        drop(update_guard);
        result
    }

    async fn expire(&self, cancelled: bool) -> Result<ControlOperation, ControlError> {
        let update_guard = self.updates.lock().await;
        let operation = self.load().await?;
        if operation.state.is_terminal()
            || matches!(
                operation.state,
                ControlOperationState::Indeterminate | ControlOperationState::ReleasePendingLate
            )
        {
            return Ok(operation);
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
        result
    }

    async fn finish(
        &self,
        outcome: &DriverResult<ControlOutcome>,
        deadline: Instant,
        cancelled: bool,
    ) -> Result<ControlOperation, ControlError> {
        let update_guard = self.updates.lock().await;
        let operation = self.load().await?;
        if operation.state.is_terminal() {
            return Ok(operation);
        }
        if operation.state == ControlOperationState::ReleasePendingLate {
            return Ok(operation);
        }
        if operation.state == ControlOperationState::Indeterminate {
            if let Ok(ControlOutcome::SelectionCancelled { evidence }) = outcome {
                if !evidence.is_null() {
                    let operation = ControlOperationRepository::reconcile_unresolved(
                        &self.db,
                        self.id,
                        ControlReconciliation::VerifiedCancelResponse {
                            reason: "Correlated Cancel response arrived after the request deadline"
                                .into(),
                            evidence: evidence.clone(),
                        },
                    )
                    .await?;
                    self.changed.notify_one();
                    self.all_changed.notify_waiters();
                    return Ok(operation);
                }
            }
            if !operation.binding.requires_release {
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
                        let operation = ControlOperationRepository::reconcile_unresolved(
                            &self.db,
                            self.id,
                            ControlReconciliation::VerifiedCompletion {
                                state,
                                reason:
                                    "Verified native completion arrived after the sending deadline"
                                        .into(),
                                evidence: evidence.clone(),
                            },
                        )
                        .await?;
                        self.changed.notify_one();
                        self.all_changed.notify_waiters();
                        return Ok(operation);
                    }
                }
            }
            return Ok(operation);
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
                    self.transition(&operation, state, reason.clone(), Some(evidence.clone()))
                        .await
                }
                Ok(outcome) => {
                    self.transition(
                        &operation,
                        ControlOperationState::Indeterminate,
                        "Driver returned protocol evidence without a durable dispatch grant".into(),
                        Some(json!({"contractViolation": outcome})),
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
                    self.transition(&operation, state, error.to_string(), None)
                        .await
                }
            };
        }
        if operation.binding.requires_release
            && operation.phase_mask & ControlSendPhase::Operate.bit() != 0
        {
            let evidence = match outcome {
                Ok(outcome) => json!({"unreleasedOutcome":outcome}),
                Err(error) => json!({
                    "unreleasedError":error.to_string().chars().take(1024).collect::<String>()
                }),
            };
            let result = self
                .transition(
                    &operation,
                    ControlOperationState::Indeterminate,
                    "Operate result cannot complete while the remote selection is unreleased"
                        .into(),
                    Some(evidence),
                )
                .await;
            drop(update_guard);
            return result;
        }
        let result = match outcome {
            Ok(ControlOutcome::SelectionCancelled { evidence })
                if operation.phase == Some(ControlSendPhase::Cancel) && !evidence.is_null() =>
            {
                self.transition(
                    &operation,
                    ControlOperationState::Cancelled,
                    "Correlated Cancel service accepted".into(),
                    Some(evidence.clone()),
                )
                .await
            }
            Ok(ControlOutcome::SelectionCancelled { evidence }) => {
                self.transition(
                    &operation,
                    ControlOperationState::Indeterminate,
                    "Driver reported Cancel without its phase grant or valid response evidence"
                        .into(),
                    Some(json!({"contractViolation":evidence})),
                )
                .await
            }
            Ok(ControlOutcome::ServiceAccepted { response })
                if operation.phase == Some(ControlSendPhase::Cancel) =>
            {
                self.transition(
                    &operation,
                    ControlOperationState::Indeterminate,
                    "Driver reported Operate acceptance during a Cancel phase".into(),
                    Some(json!({"contractViolation":response})),
                )
                .await
            }
            Ok(ControlOutcome::ServiceAccepted { response })
                if operation.binding.requires_termination =>
            {
                if operation.state == ControlOperationState::AwaitingTermination {
                    return Ok(operation);
                }
                self.transition(
                    &operation,
                    ControlOperationState::AwaitingTermination,
                    "Service accepted; a correlated termination is still required".into(),
                    Some(json!({"serviceResponse":response})),
                )
                .await
            }
            Ok(ControlOutcome::ServiceAccepted { response }) => {
                self.transition(
                    &operation,
                    ControlOperationState::ServiceAccepted,
                    "Remote service accepted the request; field state is separate".into(),
                    response.clone(),
                )
                .await
            }
            Ok(
                ControlOutcome::ProtocolSucceeded { evidence, .. }
                | ControlOutcome::ProtocolRejected { evidence }
                | ControlOutcome::PartialProtocolCompletion { evidence }
                | ControlOutcome::NotSent { evidence, .. },
            ) if evidence.is_null() => {
                self.transition(
                    &operation,
                    ControlOperationState::Indeterminate,
                    "Driver supplied an empty protocol evidence object".into(),
                    Some(json!({"contractViolation":"null protocol evidence"})),
                )
                .await
            }
            Ok(ControlOutcome::ProtocolSucceeded { evidence, response }) => {
                self.transition(
                    &operation,
                    ControlOperationState::ProtocolSucceeded,
                    "Correlated protocol termination succeeded".into(),
                    Some(json!({"termination":evidence,"response":response})),
                )
                .await
            }
            Ok(ControlOutcome::ProtocolRejected { evidence }) => {
                self.transition(
                    &operation,
                    ControlOperationState::ProtocolRejected,
                    "Correlated protocol response rejected the request".into(),
                    Some(evidence.clone()),
                )
                .await
            }
            Ok(ControlOutcome::PartialServiceAcceptance { evidence }) => {
                let state = if operation.binding.requires_termination || evidence.is_null() {
                    ControlOperationState::Indeterminate
                } else {
                    ControlOperationState::PartialServiceAccepted
                };
                self.transition(
                    &operation,
                    state,
                    "Batch has partial service acceptance; no item is automatically repeated"
                        .into(),
                    Some(json!({"partialAcceptance":evidence})),
                )
                .await
            }
            Ok(ControlOutcome::PartialProtocolCompletion { evidence }) => {
                self.transition(
                    &operation,
                    ControlOperationState::PartialProtocolCompleted,
                    "Batch has positive completions and definitive rejected or unsent items".into(),
                    Some(evidence.clone()),
                )
                .await
            }
            Ok(ControlOutcome::NotSent { reason, evidence }) => {
                self.transition(
                    &operation,
                    ControlOperationState::FailedBeforeDispatch,
                    reason.clone(),
                    Some(evidence.clone()),
                )
                .await
            }
            Ok(ControlOutcome::Indeterminate { reason, evidence }) => {
                self.transition(
                    &operation,
                    ControlOperationState::Indeterminate,
                    reason.clone(),
                    evidence.clone(),
                )
                .await
            }
            Ok(ControlOutcome::SentWithoutConfirmation { reason }) => {
                self.transition(
                    &operation,
                    ControlOperationState::Indeterminate,
                    reason.clone(),
                    Some(json!({"confirmation":"unavailable"})),
                )
                .await
            }
            Err(error) => {
                self.transition(
                    &operation,
                    ControlOperationState::Indeterminate,
                    error.to_string(),
                    None,
                )
                .await
            }
        };
        drop(update_guard);
        result
    }
}

#[async_trait::async_trait]
impl ControlProgress for OperationProgress {
    async fn validate_completion_evidence(&self, evidence: Value) -> DriverResult<()> {
        ControlOperationRepository::validate_completion_evidence(&self.db, self.id, evidence)
            .await
            .map_err(progress_error)
    }
    async fn record_dispatch(&self, phase: ControlSendPhase) -> DriverResult<()> {
        let update_guard = self.updates.lock().await;
        if !self.ready.load(Ordering::Acquire)
            || self.cancellation.is_cancelled()
            || self.owner_cancel.is_cancelled()
        {
            return Err(DriverError::InvalidStateError(
                "Control authority has been revoked".into(),
            ));
        }
        (self.check_authority)()?;
        let authorization = match &self.user_authority {
            Some(user) => Some(
                user.authority
                    .dispatch_authorization(&user.lease)
                    .await
                    .map_err(|error| DriverError::InvalidStateError(error.to_string()))?,
            ),
            None => None,
        };
        let operation = self.load().await.map_err(progress_error)?;
        if let Err(error) = ControlOperationRepository::record_dispatch(
            &self.db,
            self.id,
            operation.state,
            operation.phase,
            phase,
            authorization,
        )
        .await
        {
            if matches!(
                error,
                ControlError::Database(_) | ControlError::AuditReservationExhausted
            ) {
                record_storage_fault(&self.ready, &self.fault, &error.to_string());
            }
            return Err(progress_error(error));
        }
        if !self.ready.load(Ordering::Acquire)
            || self.cancellation.is_cancelled()
            || self.owner_cancel.is_cancelled()
        {
            return Err(DriverError::InvalidStateError(
                "Control authority was revoked during dispatch authorization".into(),
            ));
        }
        (self.check_authority)()?;
        self.changed.notify_one();
        self.all_changed.notify_waiters();
        drop(update_guard);
        Ok(())
    }

    async fn record_selected(&self, evidence: Value) -> DriverResult<()> {
        let update_guard = self.updates.lock().await;
        let operation = self.load().await.map_err(progress_error)?;
        self.transition(
            &operation,
            ControlOperationState::Selected,
            "Correlated selection accepted".into(),
            Some(evidence),
        )
        .await
        .map_err(progress_error)?;
        drop(update_guard);
        Ok(())
    }

    async fn record_awaiting_termination(&self, evidence: Value) -> DriverResult<()> {
        let update_guard = self.updates.lock().await;
        let operation = self.load().await.map_err(progress_error)?;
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
        .map_err(progress_error)?;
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
        let operation = self.load().await.map_err(progress_error)?;
        if !operation.binding.requires_termination
            || !matches!(
                operation.phase,
                Some(
                    ControlSendPhase::Operate
                        | ControlSendPhase::Action
                        | ControlSendPhase::ParameterWrite
                )
            )
            || operation
                .phase
                .is_none_or(|phase| operation.phase_mask & phase.bit() == 0)
            || (completion == ProtocolCompletion::Partial
                && (operation.binding.requires_release
                    || operation.phase != Some(ControlSendPhase::Action)))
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
        if operation.binding.requires_release {
            let outcome = if completion == ProtocolCompletion::Succeeded {
                ControlOutcome::ProtocolSucceeded {
                    evidence,
                    response: None,
                }
            } else {
                ControlOutcome::ProtocolRejected { evidence }
            };
            let retained = json!({"operateOutcome":outcome});
            if operation.state == ControlOperationState::Indeterminate {
                ControlOperationRepository::reconcile_unresolved(
                    &self.db,
                    self.id,
                    ControlReconciliation::VerifiedRetainedOutcome {
                        reason: "Verified termination retains the operate-many selection".into(),
                        evidence: retained,
                    },
                )
                .await
                .map_err(progress_error)?;
            } else {
                self.transition(
                    &operation,
                    ControlOperationState::ReleasePending,
                    "Verified termination retains the operate-many selection".into(),
                    Some(retained),
                )
                .await
                .map_err(progress_error)?;
            }
            self.changed.notify_one();
            self.all_changed.notify_waiters();
            drop(update_guard);
            return Ok(());
        }
        if operation.state == ControlOperationState::Indeterminate {
            ControlOperationRepository::reconcile_unresolved(
                &self.db,
                self.id,
                ControlReconciliation::VerifiedCompletion {
                    state,
                    reason,
                    evidence,
                },
            )
            .await
            .map_err(progress_error)?;
        } else {
            self.transition(&operation, state, reason, Some(evidence))
                .await
                .map_err(progress_error)?;
        }
        self.changed.notify_one();
        self.all_changed.notify_waiters();
        drop(update_guard);
        Ok(())
    }

    async fn record_release_pending(&self, outcome: ControlOutcome) -> DriverResult<()> {
        let update_guard = self.updates.lock().await;
        let operation = self.load().await.map_err(progress_error)?;
        if !operation.binding.requires_release
            || operation.phase != Some(ControlSendPhase::Operate)
            || !matches!(
                &outcome,
                ControlOutcome::ServiceAccepted {
                    response: Some(response)
                } if !operation.binding.requires_termination && !response.is_null()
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
        let evidence = json!({"operateOutcome":outcome});
        if operation.state == ControlOperationState::Indeterminate {
            ControlOperationRepository::reconcile_unresolved(
                &self.db,
                self.id,
                ControlReconciliation::VerifiedRetainedOutcome {
                    reason: "Correlated Operate result retains the remote selection".into(),
                    evidence,
                },
            )
            .await
            .map_err(progress_error)?;
        } else {
            self.transition(
                &operation,
                ControlOperationState::ReleasePending,
                "Correlated Operate result retains the remote selection".into(),
                Some(evidence),
            )
            .await
            .map_err(progress_error)?;
        }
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
        let operation = self.load().await.map_err(progress_error)?;
        if !operation.binding.requires_release
            || operation.phase != Some(ControlSendPhase::Cancel)
            || operation.phase_mask & ControlSendPhase::Operate.bit() == 0
        {
            return Err(DriverError::InvalidStateError(
                "Cancel cannot release an unretained control selection".into(),
            ));
        }
        let state = ControlOperationRepository::retained_outcome_state(&self.db, self.id)
            .await
            .map_err(progress_error)?;
        let reason = "Correlated Cancel released the selection after its recorded Operate result";
        let release_evidence = json!({"cancel":evidence,"operateResultState":state});
        if operation.state == ControlOperationState::Indeterminate {
            ControlOperationRepository::reconcile_unresolved(
                &self.db,
                self.id,
                ControlReconciliation::VerifiedReleaseResponse {
                    state,
                    reason: reason.into(),
                    evidence: release_evidence,
                },
            )
            .await
            .map_err(progress_error)?;
        } else {
            self.transition(&operation, state, reason.into(), Some(release_evidence))
                .await
                .map_err(progress_error)?;
        }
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
        let operation = self.load().await.map_err(progress_error)?;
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
            ControlOperationRepository::reconcile_unresolved(
                &self.db,
                self.id,
                ControlReconciliation::VerifiedCancelResponse {
                    reason: reason.into(),
                    evidence,
                },
            )
            .await
            .map_err(progress_error)?;
        } else {
            self.transition(
                &operation,
                ControlOperationState::Cancelled,
                reason.into(),
                Some(evidence),
            )
            .await
            .map_err(progress_error)?;
        }
        self.changed.notify_one();
        self.all_changed.notify_waiters();
        drop(update_guard);
        Ok(())
    }
}

/// Freeze new sending after a durable-storage failure without discarding any current owner.
fn record_storage_fault(ready: &AtomicBool, fault: &StdMutex<Option<String>>, reason: &str) {
    ready.store(false, Ordering::Release);
    let reason = reason.chars().take(1024).collect::<String>();
    error!(%reason, "New control dispatch is blocked by a durable progress failure");
    if let Ok(mut fault) = fault.lock() {
        fault.get_or_insert(reason);
    }
}

fn progress_error(error: ControlError) -> DriverError {
    DriverError::ExecutionError(format!("Durable control progress failed: {error}"))
}

fn retryable_storage(error: &ControlError) -> bool {
    let ControlError::Database(
        DbErr::Conn(RuntimeErr::SqlxError(error))
        | DbErr::Exec(RuntimeErr::SqlxError(error))
        | DbErr::Query(RuntimeErr::SqlxError(error)),
    ) = error
    else {
        return false;
    };
    error
        .as_database_error()
        .and_then(|error| error.code())
        .and_then(|code| code.parse::<i32>().ok())
        .is_some_and(|code| matches!(code & 0xff, 5 | 6))
}

/// Cross the dynamic-library runtime boundary before using host SQLx or Tokio resources.
struct HostControlProgress {
    runtime: tokio::runtime::Handle,
    inner: Arc<OperationProgress>,
}

#[async_trait::async_trait]
impl ControlProgress for HostControlProgress {
    async fn validate_completion_evidence(&self, evidence: Value) -> DriverResult<()> {
        let inner = Arc::clone(&self.inner);
        tokio_util::task::AbortOnDropHandle::new(
            self.runtime
                .spawn(async move { inner.validate_completion_evidence(evidence).await }),
        )
        .await
        .map_err(|error| {
            DriverError::ExecutionError(format!("Host audit preflight task failed: {error}"))
        })?
    }
    async fn record_dispatch(&self, phase: ControlSendPhase) -> DriverResult<()> {
        let inner = Arc::clone(&self.inner);
        tokio_util::task::AbortOnDropHandle::new(
            self.runtime
                .spawn(async move { inner.record_dispatch(phase).await }),
        )
        .await
        .map_err(|error| {
            DriverError::ExecutionError(format!("Host dispatch journal task failed: {error}"))
        })?
    }
    async fn record_selected(&self, evidence: Value) -> DriverResult<()> {
        let inner = Arc::clone(&self.inner);
        tokio_util::task::AbortOnDropHandle::new(
            self.runtime
                .spawn(async move { inner.record_selected(evidence).await }),
        )
        .await
        .map_err(|error| {
            DriverError::ExecutionError(format!("Host selection journal task failed: {error}"))
        })?
    }
    async fn record_awaiting_termination(&self, evidence: Value) -> DriverResult<()> {
        let inner = Arc::clone(&self.inner);
        tokio_util::task::AbortOnDropHandle::new(
            self.runtime
                .spawn(async move { inner.record_awaiting_termination(evidence).await }),
        )
        .await
        .map_err(|error| {
            DriverError::ExecutionError(format!("Host acceptance journal task failed: {error}"))
        })?
    }
    async fn record_termination(
        &self,
        completion: ProtocolCompletion,
        evidence: Value,
    ) -> DriverResult<()> {
        let inner = Arc::clone(&self.inner);
        tokio_util::task::AbortOnDropHandle::new(
            self.runtime
                .spawn(async move { inner.record_termination(completion, evidence).await }),
        )
        .await
        .map_err(|error| {
            DriverError::ExecutionError(format!("Host termination journal task failed: {error}"))
        })?
    }

    async fn record_release_pending(&self, outcome: ControlOutcome) -> DriverResult<()> {
        let inner = Arc::clone(&self.inner);
        tokio_util::task::AbortOnDropHandle::new(
            self.runtime
                .spawn(async move { inner.record_release_pending(outcome).await }),
        )
        .await
        .map_err(|error| {
            DriverError::ExecutionError(format!("Host retained-result task failed: {error}"))
        })?
    }

    async fn record_selection_released(&self, evidence: Value) -> DriverResult<()> {
        let inner = Arc::clone(&self.inner);
        tokio_util::task::AbortOnDropHandle::new(
            self.runtime
                .spawn(async move { inner.record_selection_released(evidence).await }),
        )
        .await
        .map_err(|error| {
            DriverError::ExecutionError(format!("Host selection-release task failed: {error}"))
        })?
    }

    async fn record_selection_cancelled(&self, evidence: Value) -> DriverResult<()> {
        let inner = Arc::clone(&self.inner);
        tokio_util::task::AbortOnDropHandle::new(
            self.runtime
                .spawn(async move { inner.record_selection_cancelled(evidence).await }),
        )
        .await
        .map_err(|error| {
            DriverError::ExecutionError(format!("Host selection-cancel task failed: {error}"))
        })?
    }
}

#[cfg(test)]
#[path = "control_tests.rs"]
pub(crate) mod tests;
