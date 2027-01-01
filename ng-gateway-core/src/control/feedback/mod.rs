//! Bounded feedback tasks do not own any southward transport. The operation journal
//! can commit a terminal service response while passive feedback is still pending.

pub(crate) mod tracking;

use self::tracking::Watch;
use crate::southward::state::ChannelStateStore;
use ng_gateway_domain::{
    domain::control::feedback::{Baseline, MAX_CONDITIONS, MAX_ORIGINAL},
    error::{NGError, NGResult},
    settings::ControlSettings,
};
use ng_gateway_models::{
    control::phase::ControlSendPhase,
    identity::{OperationId, PointId},
};
use ng_gateway_repository::control_operation::{
    feedback::{Decision, FeedbackCompletion, PendingCursor},
    ControlError, SqliteControlOperations,
};
use ng_gateway_runtime::{
    admission::{task::TaskSet, ByteBudget, ByteLease, DataLease},
    allocation::Shared,
};
use ng_gateway_sdk::{
    error::{DriverError, DriverResult},
    ingress::IngressGeneration,
};
use std::{
    collections::VecDeque,
    sync::{Arc, Weak},
    time::{Duration, Instant},
};
use tokio::{
    runtime::Handle,
    sync::{
        mpsc::{self, OwnedPermit, Receiver, Sender},
        oneshot::{self, Receiver as OneshotReceiver, Sender as OneshotSender},
        Mutex, Notify,
    },
    time::{self, MissedTickBehavior},
};
use tokio_util::sync::CancellationToken;
use tracing::error;

pub(super) struct Owner {
    tasks: Mutex<TaskSet<()>>,
    recovery: Mutex<Recovery>,
    stop_recovery: CancellationToken,
    runtime: Handle,
    cancel: CancellationToken,
    budget: ByteBudget,
    storage: Arc<SqliteControlOperations>,
    retries: usize,
    retry_ms: u64,
}

/// Created only when a command has actual observation conditions. Work slots and
/// the retry queue are funded before any dispatch can grant a physical effect.
struct Recovery {
    tasks: TaskSet<bool>,
    sender: Option<Sender<FeedbackCompletion>>,
    capacity: usize,
}

pub(super) struct Prepared {
    operation: OperationId,
    store: Arc<ChannelStateStore>,
    watches: Vec<Watch>,
    armed: OneshotSender<bool>,
}

impl Prepared {
    /// A failed arm denies the send and closes all granted feedback rows as uncertain.
    pub(super) fn arm(self) -> DriverResult<()> {
        let installed = self.store.begin_feedback(self.watches);
        if self.armed.send(installed).is_err() {
            if installed {
                self.store.retire_feedback(self.operation);
            }
            return Err(DriverError::ServiceUnavailable);
        }
        if installed {
            Ok(())
        } else {
            Err(DriverError::InvalidStateError(
                "feedback scope changed while authorizing dispatch".into(),
            ))
        }
    }
}

/// Every active observation reserves a handoff slot. A cancelled observer
/// cannot lose a pending database row between removal and durable completion.
struct Settlement {
    pending: Option<(OwnedPermit<FeedbackCompletion>, FeedbackCompletion)>,
}

impl Drop for Settlement {
    fn drop(&mut self) {
        if let Some((permit, completion)) = self.pending.take() {
            drop(permit.send(completion));
        }
    }
}

struct Target {
    settlement: Settlement,
    point: PointId,
    local: u32,
    until: Instant,
}

struct Worker {
    operation: OperationId,
    targets: Vec<Target>,
    store: Weak<ChannelStateStore>,
    changed: Arc<Notify>,
    cancellation: CancellationToken,
    retries: usize,
    retry_ms: u64,
    _credit: ByteLease,
}

impl Owner {
    pub(super) fn new(
        storage: Arc<SqliteControlOperations>,
        runtime: Handle,
        original: &ByteBudget,
        settings: &ControlSettings,
    ) -> NGResult<Self> {
        let budget = original.category(settings.max_pending_bytes)?;
        let capacity = settings
            .max_pending
            .checked_mul(MAX_CONDITIONS)
            .ok_or(NGError::DataAdmission)?;
        Ok(Self {
            recovery: Mutex::new(Recovery {
                tasks: TaskSet::new(&budget, 1)?,
                sender: None,
                capacity,
            }),
            stop_recovery: CancellationToken::new(),
            tasks: Mutex::new(TaskSet::new(&budget, settings.max_pending)?),
            runtime,
            cancel: CancellationToken::new(),
            budget,
            storage,
            retries: settings.persistence_max_attempts,
            retry_ms: settings.persistence_retry_ms,
        })
    }

    async fn recovery_sender(&self) -> DriverResult<Sender<FeedbackCompletion>> {
        let mut state = self.recovery.lock().await;
        if self.cancel.is_cancelled() {
            return Err(DriverError::ServiceUnavailable);
        }
        if let Some(sender) = &state.sender {
            return if sender.is_closed() {
                Err(DriverError::ServiceUnavailable)
            } else {
                Ok(sender.clone())
            };
        }
        let capacity = state.capacity;
        let bytes = capacity
            .checked_mul(
                size_of::<FeedbackCompletion>() + size_of::<(Instant, FeedbackCompletion)>(),
            )
            .ok_or(DriverError::DataAdmission)?;
        let credit = self
            .budget
            .reserve(bytes)
            .ok_or(DriverError::DataAdmission)?;
        let mut retrying = VecDeque::new();
        retrying
            .try_reserve_exact(capacity)
            .map_err(|_| DriverError::DataAdmission)?;
        let (sender, receiver) = mpsc::channel(capacity);
        let closing = self.stop_recovery.clone();
        let retry = Duration::from_millis(self.retry_ms);
        let storage = Arc::clone(&self.storage);
        state
            .tasks
            .try_spawn_on(&self.runtime, move || {
                recover_lost(receiver, closing, retry, retrying, credit, storage)
            })
            .map_err(|_| DriverError::DataAdmission)?;
        state.sender = Some(sender.clone());
        Ok(sender)
    }

    /// Before the write transaction, validate the actual logical request and reserve all
    /// observation slots. Only an effective phase can activate the prepared window.
    pub(super) async fn prepare(
        &self,
        id: OperationId,
        decisions: Option<&Shared<[Decision]>>,
        phase: ControlSendPhase,
        store: &Weak<ChannelStateStore>,
        generation: IngressGeneration,
        receiving: &Shared<DataLease>,
    ) -> DriverResult<(Vec<Baseline>, Option<Prepared>)> {
        if !matches!(
            phase,
            ControlSendPhase::ParameterWrite | ControlSendPhase::Action | ControlSendPhase::Operate
        ) {
            return Ok((Vec::new(), None));
        }
        let Some(rules) = decisions else {
            return Ok((Vec::new(), None));
        };
        if rules.is_empty() || rules.iter().any(|rule| rule.operation != id) {
            return Err(DriverError::InvalidStateError(
                "feedback decision owner changed".into(),
            ));
        }
        let store = store.upgrade().ok_or(DriverError::ServiceUnavailable)?;
        let recover = self.recovery_sender().await?;
        let credit = self
            .budget
            .reserve(
                rules.len() * (size_of::<Watch>() + size_of::<Target>() + MAX_ORIGINAL * 6 + 8192)
                    + 65536,
            )
            .ok_or(DriverError::DataAdmission)?;
        let changed = Arc::new(Notify::new());
        let mut watches = Vec::with_capacity(rules.len());
        let mut baselines = Vec::with_capacity(rules.len());
        let mut targets = Vec::with_capacity(rules.len());
        {
            store
                .repair_loss()
                .map_err(|_| DriverError::DataAdmission)?;
            let version = store.load();
            if store.has_pending_loss() {
                return Err(DriverError::DataAdmission);
            }
            for index in 0..rules.len() {
                let (baseline, watch) = Watch::prepare(
                    rules.clone().map(|items| &items[index]),
                    &version,
                    generation,
                    Arc::clone(&changed),
                )?;
                let permit = recover
                    .clone()
                    .try_reserve_owned()
                    .map_err(|_| DriverError::DataAdmission)?;
                let completion = self
                    .storage
                    .reserve_feedback(id, &baseline)
                    .map_err(|error| error.into_received_driver_error(receiving))?;
                targets.push(Target {
                    settlement: Settlement {
                        pending: Some((permit, completion)),
                    },
                    point: baseline.point_id,
                    local: watch.meta.local_slot,
                    until: watch.until,
                });
                watches.push(watch);
                baselines.push(baseline);
            }
        }
        let worker = Worker {
            operation: id,
            targets,
            store: Arc::downgrade(&store),
            changed,
            cancellation: self.cancel.clone(),
            retries: self.retries,
            retry_ms: self.retry_ms,
            _credit: credit,
        };
        let (armed, issued) = oneshot::channel();
        let mut tasks = self.tasks.lock().await;
        while let Some(result) = tasks.try_join_next() {
            if let Err(cause) = result {
                error!(%cause,"Feedback task lost its completion owner");
            }
        }
        if self.cancel.is_cancelled() {
            return Err(DriverError::ServiceUnavailable);
        }
        tasks
            .try_spawn_on(&self.runtime, move || worker.run(issued))
            .map_err(|_| DriverError::DataAdmission)?;
        Ok((
            baselines,
            Some(Prepared {
                operation: id,
                store,
                watches,
                armed,
            }),
        ))
    }

    pub(super) async fn shutdown(&self) -> NGResult<()> {
        self.cancel.cancel();
        let mut tasks = self.tasks.lock().await;
        let mut failed = false;
        while let Some(result) = tasks.join_next().await {
            if let Err(cause) = result {
                error!(%cause,"Feedback drain interrupted");
                failed = true;
            }
        }
        tasks.close()?;
        drop(tasks);
        self.stop_recovery.cancel();
        let mut recovery = self.recovery.lock().await;
        recovery.sender.take();
        while let Some(result) = recovery.tasks.join_next().await {
            if !matches!(result, Ok(true)) {
                failed = true;
            }
        }
        recovery.tasks.close()?;
        if failed {
            return Err(NGError::ShutdownError("feedback drain interrupted".into()));
        }
        Ok(())
    }
}

impl Drop for Worker {
    fn drop(&mut self) {
        // If this future never starts or is cancelled after arming, retire only
        // its exact in-memory owner. Settlement then hands SQL to recovery.
        if !self.targets.is_empty() {
            if let Some(store) = self.store.upgrade() {
                store.retire_feedback(self.operation);
            }
        }
    }
}

impl Worker {
    async fn run(mut self, issued: OneshotReceiver<bool>) {
        let active = issued.await.unwrap_or(false);
        while !self.targets.is_empty() {
            let stop = self.cancellation.is_cancelled() || !active;
            let mut next = None;
            let mut index = 0;
            while index < self.targets.len() {
                let target = &self.targets[index];
                let mut completed = None;
                if let Some(store) = self.store.upgrade() {
                    completed = store.take_feedback(self.operation, target.local, stop);
                    if completed.is_none()
                        && !stop
                        && store.holds_feedback(self.operation, target.local)
                    {
                        next =
                            Some(next.map_or(target.until, |previous: Instant| {
                                previous.min(target.until)
                            }));
                        index += 1;
                        continue;
                    }
                }
                let mut target = self.targets.swap_remove(index);
                self.commit(&mut target, completed).await;
            }
            if let Some(until) = next {
                tokio::select! {
                    _=self.cancellation.cancelled()=>{},
                    _=self.changed.notified()=>{},
                    _=time::sleep_until(until.into())=>{},
                }
            }
        }
    }

    async fn commit(&mut self, target: &mut Target, watch: Option<Watch>) {
        let point = target.point;
        let Some((_, completion)) = target.settlement.pending.as_mut() else {
            return;
        };
        if let Some(watch) = watch {
            let result =
                watch
                    .result()
                    .map_err(|e| e.to_string())
                    .and_then(|(verdict, observation)| {
                        completion
                            .record(verdict, observation)
                            .map_err(|e| e.to_string())
                    });
            if let Err(cause) = result {
                error!(%cause,%point,operation_id=%self.operation,"Feedback proof lost; recording uncertainty");
            }
        }
        for attempt in 1..=self.retries {
            match completion.persist().await {
                Ok(()) => {
                    target.settlement.pending.take();
                    return;
                }
                Err(cause)
                    if cause.is_write_retryable()
                        && attempt < self.retries
                        && !self.cancellation.is_cancelled() =>
                {
                    tokio::select! {
                        _=self.cancellation.cancelled()=>{},
                        _=time::sleep(Duration::from_millis(self.retry_ms))=>{}
                    }
                }
                Err(cause) => {
                    error!(%cause,%point,operation_id=%self.operation,"Transferring unconfirmed feedback to recovery");
                    return;
                }
            }
        }
    }
}

/// The original completion is the only retry capability. Failed writes rotate
/// behind other work, so an unrelated point cannot be starved by one bad row.
async fn recover_lost(
    mut abandoned: Receiver<FeedbackCompletion>,
    closing: CancellationToken,
    retry: Duration,
    mut retrying: VecDeque<(Instant, FeedbackCompletion)>,
    _credit: ByteLease,
    storage: Arc<SqliteControlOperations>,
) -> bool {
    let mut sweep = time::interval(retry.max(Duration::from_secs(1)));
    sweep.set_missed_tick_behavior(MissedTickBehavior::Skip);
    let mut cursor = PendingCursor::default();
    let mut clean = true;
    let mut draining = false;
    loop {
        if closing.is_cancelled() && !draining {
            abandoned.close();
            draining = true;
        }
        let ready = retrying.front().map(|(next, _)| *next);
        let next = match ready {
            Some(when) if draining || when <= Instant::now() => {
                retrying.pop_front().map(|(_, job)| job)
            }
            _ if draining => abandoned.recv().await,
            _ => tokio::select! {
                _ = closing.cancelled() => continue,
                _ = sweep.tick() => {
                    match storage.recover_feedback_page(&mut cursor).await {
                        Ok(0) => {}
                        Ok(count) => error!(count, "Recovered feedback missing its original observer"),
                        Err(cause) => error!(%cause, "Feedback reconciliation page deferred"),
                    }
                    continue;
                }
                _ = async { if let Some(when) = ready { time::sleep_until(when.into()).await; } }, if ready.is_some() => continue,
                job = abandoned.recv(), if retrying.len() < retrying.capacity() => job,
            },
        };
        let Some(mut completion) = next else {
            if retrying.is_empty() {
                return clean;
            }
            draining = true;
            continue;
        };
        if let Err(cause) = completion.persist().await {
            error!(%cause, "Feedback recovery remains unconfirmed");
            if draining || matches!(cause, ControlError::InvalidInput(_)) {
                clean = false;
            } else {
                retrying.push_back((Instant::now() + retry, completion));
            }
        }
    }
}

#[cfg(test)]
#[path = "../../../tests/unit/control/feedback_interruption.rs"]
mod interruption;
