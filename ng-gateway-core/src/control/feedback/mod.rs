//! Bounded feedback tasks do not own any southward transport. The operation journal
//! can commit a terminal service response while passive feedback is still pending.

pub(crate) mod tracking;

use self::tracking::Watch;
use crate::southward::state::ChannelStateStore;
use ng_gateway_domain::{
    domain::control::{
        feedback::{Baseline, Verdict, MAX_ORIGINAL},
        ControlOperation,
    },
    error::{NGError, NGResult},
    settings::ControlSettings,
};
use ng_gateway_models::control::phase::ControlSendPhase;
use ng_gateway_repository::control_operation::SqliteControlOperations;
use ng_gateway_runtime::{
    admission::{task::TaskSet, ByteBudget, ByteLease, DataLease},
    allocation::Shared,
};
use ng_gateway_sdk::{
    error::{DriverError, DriverResult},
    ingress::IngressGeneration,
};
use serde_json::value::to_raw_value;
use std::{
    sync::{Arc, Weak},
    time::{Duration, Instant},
};
use tokio::{
    runtime::Handle,
    sync::{oneshot, Mutex, Notify},
    time,
};
use tokio_util::sync::CancellationToken;
use tracing::error;
use uuid::Uuid;

pub(super) struct Owner {
    tasks: Mutex<TaskSet<()>>,
    runtime: Handle,
    cancel: CancellationToken,
    budget: ByteBudget,
    storage: Arc<SqliteControlOperations>,
    retries: usize,
    retry_ms: u64,
}

pub(super) struct Prepared {
    store: Arc<ChannelStateStore>,
    watches: Vec<Watch>,
    armed: oneshot::Sender<bool>,
}

impl Prepared {
    /// A failed arm denies the send and closes all granted feedback rows as uncertain.
    pub(super) fn arm(self) -> DriverResult<()> {
        let installed = self.store.begin_feedback(self.watches);
        self.armed
            .send(installed)
            .map_err(|_| DriverError::ServiceUnavailable)?;
        if installed {
            Ok(())
        } else {
            Err(DriverError::InvalidStateError(
                "feedback scope changed while authorizing dispatch".into(),
            ))
        }
    }
}

struct Target {
    point: i32,
    local: u32,
    until: Instant,
}

struct Worker {
    operation: Uuid,
    targets: Vec<Target>,
    store: Weak<ChannelStateStore>,
    changed: Arc<Notify>,
    cancellation: CancellationToken,
    storage: Arc<SqliteControlOperations>,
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
        Ok(Self {
            tasks: Mutex::new(TaskSet::new(&budget, settings.max_pending)?),
            runtime,
            cancel: CancellationToken::new(),
            budget,
            storage,
            retries: settings.persistence_max_attempts,
            retry_ms: settings.persistence_retry_ms,
        })
    }

    /// Before the write transaction, validate the actual logical request and reserve all
    /// observation slots. Only an effective phase can activate the prepared window.
    pub(super) async fn prepare(
        &self,
        operation: &ControlOperation,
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
        let id = operation.operation_id;
        let rules = self
            .storage
            .feedback_plan(id, receiving)
            .await
            .map_err(|e| e.into_received_driver_error(receiving))?;
        if rules.is_empty() {
            return Ok((Vec::new(), None));
        }
        let store = store.upgrade().ok_or(DriverError::ServiceUnavailable)?;
        let credit = self
            .budget
            .reserve(rules.len() * (size_of::<Watch>() + MAX_ORIGINAL * 6 + 8192) + 65536)
            .ok_or(DriverError::DataAdmission)?;
        let changed = Arc::new(Notify::new());
        let mut watches = Vec::with_capacity(rules.len());
        let mut baselines = Vec::with_capacity(rules.len());
        let mut targets = Vec::with_capacity(rules.len());
        {
            let version = store.load();
            for binding in rules {
                let (baseline, watch) = Watch::prepare(
                    operation,
                    binding,
                    &version,
                    generation,
                    Arc::clone(&changed),
                )?;
                targets.push(Target {
                    point: watch.point_id,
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
            storage: Arc::clone(&self.storage),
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
        if failed {
            return Err(NGError::ShutdownError("feedback drain interrupted".into()));
        }
        Ok(())
    }
}

impl Worker {
    async fn run(mut self, issued: oneshot::Receiver<bool>) {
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
                let point = target.point;
                self.targets.swap_remove(index);
                self.commit(point, completed, active).await;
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

    async fn commit(&self, point: i32, watch: Option<Watch>, active: bool) {
        let original = match watch {
            Some(watch) => watch.result(),
            None => {
                to_raw_value(&"feedback_owner_lost").map(|original| (Verdict::Uncertain, original))
            }
        };
        let (verdict, original) = match original {
            Ok(result) => result,
            Err(cause) => {
                error!(%cause,point,operation_id=%self.operation,"Feedback encoding failed");
                return;
            }
        };
        for attempt in 1..=self.retries {
            match self
                .storage
                .conclude_feedback(self.operation, point, verdict, original.clone())
                .await
            {
                Ok(()) => return,
                Err(cause)
                    if cause.is_write_retryable()
                        && attempt < self.retries
                        && !self.cancellation.is_cancelled() =>
                {
                    time::sleep(Duration::from_millis(self.retry_ms)).await;
                }
                Err(cause) => {
                    if active {
                        error!(%cause,point,operation_id=%self.operation,"Feedback outcome remains unconfirmed");
                    }
                    return;
                }
            }
        }
    }
}
