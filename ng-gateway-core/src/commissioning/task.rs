//! Each task owns one permit and one native session. UI polling has no lifecycle effects.

use super::{
    mailbox::{Receiver, Sender, Writers},
    target::{Exclusive, Plan},
    CommissioningService, Right,
};
use crate::{
    engineering::capture,
    southward::commissioning::{Issuer, Session},
};
use chrono::Utc;
use ng_gateway_domain::{
    authentication::{AuthenticatedPrincipal, AuthenticatedSessionLease, SessionProof},
    domain::commissioning::{
        invalid,
        task::{Operation, Phase, Progress, Start},
        Authority, DraftVersion,
    },
    error::{auth::AuthError, engineering::EngineeringError, NGError, NGResult},
    ports::commissioning::Operator,
};
use ng_gateway_runtime::admission::{task::TaskSet, ByteBudget, ByteLease};
use ng_gateway_sdk::southward::commissioning::{Command, Features, Setup};
use parking_lot::Mutex;
use std::{
    collections::{HashMap, VecDeque},
    sync::{Arc, Weak},
    time::{Duration, Instant},
};
use tokio::{
    runtime::Handle,
    sync::{watch::Receiver as WatchReceiver, OwnedSemaphorePermit},
    time,
};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

/// A completed result is retained briefly; the sealed source survives independently.
struct Slot {
    owner: SessionProof,
    exclusive: Exclusive,
    progress: Arc<Mutex<Progress>>,
    commands: Sender<Ordered>,
    stop: CancellationToken,
    _memory: ByteLease,
}

/// Single command mailbox; every variable-size input moves with its own credit.
pub(super) struct Ordered {
    command: Work,
    pub deadline: Instant,
    pub _credit: ByteLease,
}

enum Work {
    Directory(Command),
    Mms(Vec<String>),
}

/// Admission and shutdown share the actual task handles and claim table.
pub(super) struct Registry {
    runtime: Handle,
    tasks: TaskSet<()>,
    slots: VecDeque<Slot>,
    writers: HashMap<Uuid, Weak<()>>,
    stopping: bool,
    failed: bool,
}

impl Registry {
    pub(super) fn new(runtime: Handle, budget: &ByteBudget, limit: usize) -> NGResult<Self> {
        Ok(Self {
            runtime,
            tasks: TaskSet::new(budget, limit)?,
            slots: VecDeque::new(),
            writers: HashMap::new(),
            stopping: false,
            failed: false,
        })
    }

    /// An unreachable terminal is a release failure, never evidence that a connection is gone.
    pub(super) async fn shutdown(&mut self) -> NGResult<()> {
        self.stopping = true;
        for slot in &self.slots {
            slot.stop.cancel();
        }
        while let Some(result) = self.tasks.join_next().await {
            if let Err(cause) = result {
                tracing::error!(%cause,"commissioning task failed during shutdown");
                self.failed = true;
            }
        }
        self.tasks.close()?;
        if self.failed
            || self
                .slots
                .iter()
                .any(|slot| !slot.progress.lock().phase.released())
        {
            return Err(NGError::ShutdownError(
                "commissioning task cleanup is unconfirmed".into(),
            ));
        }
        self.slots.clear();
        Ok(())
    }

    /// Kept by the accepted coordinator worker even if the original HTTP listener leaves.
    pub(super) fn claim(&mut self, draft: Uuid) -> NGResult<Arc<()>> {
        self.writers.retain(|_, weak| weak.strong_count() != 0);
        self.idle(draft)?;
        let owner = Arc::new(());
        self.writers.insert(draft, Arc::downgrade(&owner));
        Ok(owner)
    }

    pub(super) fn idle(&self, draft: Uuid) -> NGResult<()> {
        if self.stopping || self.failed {
            return Err(NGError::ServiceUnavailable);
        }
        if self
            .writers
            .get(&draft)
            .is_some_and(|owner| owner.strong_count() != 0)
        {
            return Err(NGError::ConfigurationConflict(
                "another operation owns this draft".into(),
            ));
        }
        if self.slots.iter().any(|slot| {
            let progress = slot.progress.lock();
            progress.version.draft_id == draft && !progress.phase.released()
        }) {
            return Err(NGError::ConfigurationConflict(
                "stop the active commissioning task before changing its target or publishing"
                    .into(),
            ));
        }
        Ok(())
    }

    fn get(&self, access: Authority, id: Uuid) -> NGResult<&Slot> {
        self.slots
            .iter()
            .find(|slot| slot.owner == access.session && slot.progress.lock().id == id)
            .ok_or_else(|| EngineeringError::NotFound("commissioning task").into())
    }

    pub(super) fn active(&self, access: Authority, draft: Uuid) -> Option<Uuid> {
        self.slots
            .iter()
            .rev()
            .filter(|slot| slot.owner == access.session)
            .find_map(|slot| {
                let progress = slot.progress.lock();
                (progress.version.draft_id == draft && !progress.phase.released())
                    .then_some(progress.id)
            })
    }

    pub(super) fn progress(&self, access: Authority, id: Uuid) -> NGResult<Progress> {
        Ok(self.get(access, id)?.progress.lock().clone())
    }

    pub(super) fn stop(&self, access: Authority, id: Uuid) -> NGResult<Progress> {
        let slot = self.get(access, id)?;
        let mut progress = slot.progress.lock();
        if !progress.phase.released() && progress.phase != Phase::CleanupUnconfirmed {
            progress.phase = Phase::Stopping;
            slot.stop.cancel();
        }
        Ok(progress.clone())
    }

    /// A task accepts at most one operation at a time. Busy or expired requests cannot queue stale work.
    pub(super) fn send(
        &self,
        access: Authority,
        id: Uuid,
        v: DraftVersion,
        op: Operation,
        budget: &ByteBudget,
    ) -> NGResult<Progress> {
        let slot = self.get(access, id)?;
        let mut state = slot.progress.lock();
        if state.version != v || state.phase != Phase::Connected || slot.stop.is_cancelled() {
            return Err(NGError::ConfigurationConflict(
                "the temporary session is not ready for this command".into(),
            ));
        }
        let (command, bytes) = match op {
            Operation::Services if state.services => (Work::Directory(Command::Services), 0),
            Operation::Mms { domains } if state.mms => {
                capture::validate(&domains)?;
                let bytes = domains.capacity() * size_of::<String>()
                    + domains.iter().map(String::capacity).sum::<usize>();
                (Work::Mms(domains), bytes)
            }
            Operation::Browse { parent }
                if state.directory && parent.len() <= 4096 && !parent.contains('\0') =>
            {
                let bytes = parent.capacity();
                (Work::Directory(Command::Browse { parent }), bytes)
            }
            Operation::Interrogate {
                ca,
                qualifier,
                counter,
            } if state.interrogation
                && (1..=65534).contains(&ca)
                && (if counter {
                    (1..=5).contains(&qualifier)
                } else {
                    (20..=36).contains(&qualifier)
                }) =>
            {
                (
                    Work::Directory(Command::Interrogate {
                        ca,
                        qualifier,
                        counter,
                    }),
                    0,
                )
            }
            _ => return Err(invalid("unsupported command or invalid target qualifier")),
        };
        let deadline = access.deadline.ok_or(EngineeringError::Deadline)?;
        if deadline <= Instant::now() {
            return Err(EngineeringError::Deadline.into());
        }
        let credit = budget
            .reserve(bytes)
            .ok_or(EngineeringError::Capacity("commissioning command"))?;
        slot.commands
            .channel
            .try_send(Ordered {
                command,
                deadline,
                _credit: credit,
            })
            .map_err(|_| {
                NGError::ConfigurationConflict("commissioning command is already pending".into())
            })?;
        state.phase = Phase::Reading;
        state.detail = None;
        state.problem = None;
        Ok(state.clone())
    }
}

/// The authorization lease survives without relying on browser liveness.
pub(super) struct Job {
    pub service: Arc<CommissioningService>,
    pub principal: AuthenticatedPrincipal,
    pub access: Authority,
    pub until: Instant,
    pub stop: CancellationToken,
    pub progress: Arc<Mutex<Progress>>,
    pub commands: Receiver<Ordered>,
    pub setup: Setup,
    pub budget: ByteBudget,
    _permit: OwnedSemaphorePermit,
    _admission: ByteLease,
}

impl CommissioningService {
    /// The route is admitted and made exclusive before the native factory is entered.
    pub(super) async fn launch(
        self: Arc<Self>,
        operator: Operator,
        v: DraftVersion,
        request: Start,
    ) -> NGResult<Progress> {
        let right = if matches!(request, Start::Observe { .. }) {
            Right::Observe
        } else {
            Right::Isolated
        };
        let access = self.access(&operator, right).await?;
        let draft = self.editable(access, v).await?;
        let lease = self
            .authentication
            .session_lease(&operator.principal)
            .await?;
        let policies = self.authentication.policy_events();
        let permit = Arc::clone(&self.jobs)
            .try_acquire_owned()
            .map_err(|_| EngineeringError::Capacity("commissioning tasks"))?;
        let plan = self.plan(access, &draft, request).await?;
        let Plan {
            setup,
            issuer,
            duration,
            exclusive,
        } = plan;
        let until = operator
            .received_at
            .checked_add(duration)
            .ok_or(EngineeringError::Deadline)?;
        let remaining = until
            .checked_duration_since(Instant::now())
            .ok_or(EngineeringError::Deadline)?;
        let id = Uuid::new_v4();
        let initial = Progress {
            id,
            version: v,
            phase: Phase::Preparing,
            expires_ms: Utc::now().timestamp_millis() + i64::try_from(remaining.as_millis())?,
            generation: None,
            entries: 0,
            gaps: 0,
            source_id: None,
            detail: None,
            problem: None,
            browsed: false,
            services: false,
            directory: false,
            interrogation: false,
            mms: false,
        };
        let budget = self.budget.category(self.limits.max_task_bytes)?;
        let slot_credit = self
            .budget
            .reserve(4096)
            .ok_or(EngineeringError::Capacity("commissioning task status"))?;
        let setup_credit = budget
            .reserve(512 * 1024)
            .ok_or(EngineeringError::Capacity("commissioning task context"))?;
        let stop = CancellationToken::new();
        let progress = Arc::new(Mutex::new(initial.clone()));
        if let Exclusive::Endpoint(endpoint) = exclusive {
            self.coordinator
                .isolate(self.store.as_ref(), access, endpoint, &progress)
                .await?;
        }
        let (sender, commands) = Writers::Serialized.open(&budget, 1)?;
        let slot = Slot {
            owner: access.session,
            exclusive,
            progress: Arc::clone(&progress),
            commands: sender,
            stop: stop.clone(),
            _memory: slot_credit,
        };
        let worker = Job {
            principal: operator.principal,
            service: Arc::clone(&self),
            access,
            until,
            stop,
            progress,
            commands,
            setup,
            budget,
            _permit: permit,
            _admission: setup_credit,
        };
        let mut registry = self.registry.lock().await;
        while let Some(result) = registry.tasks.try_join_next() {
            if let Err(cause) = result {
                registry.failed = true;
                return Err(cause.into());
            }
        }
        registry.idle(v.draft_id)?;
        if registry
            .slots
            .iter()
            .any(|slot| slot.exclusive == exclusive && !slot.progress.lock().phase.released())
        {
            return Err(NGError::ConfigurationConflict(
                "another task owns this connection".into(),
            ));
        }
        if registry.slots.len() >= self.limits.max_tasks * 16 {
            let retired = registry
                .slots
                .iter()
                .position(|slot| slot.progress.lock().phase.released())
                .ok_or(EngineeringError::Capacity("commissioning task history"))?;
            registry.slots.remove(retired);
        }
        let runtime = registry.runtime.clone();
        registry.tasks.try_spawn_on(&runtime, move || async move {
            worker.run(issuer, lease, policies).await;
        })?;
        registry.slots.push_back(slot);
        Ok(initial)
    }

    pub(crate) async fn shutdown(&self) -> NGResult<()> {
        let discovery = self.registry.lock().await.shutdown().await;
        if let Some(verification) = self.coordinator.verification.get() {
            verification.shutdown().await?;
        }
        discovery
    }
}

impl Job {
    /// Recheck connected commands after login revocation or the original lease boundary.
    async fn run(
        mut self,
        issuer: Issuer,
        lease: Arc<AuthenticatedSessionLease>,
        mut policies: WatchReceiver<i64>,
    ) {
        let stop = self.stop.clone();
        let progress = Arc::clone(&self.progress);
        let live = matches!(self.setup, Setup::Live(_));
        let until = self.until;
        let mut cleanup_confirmed = true;
        let mut revoked = false;
        let attempt = {
            let run = self.run_session(issuer, &mut cleanup_confirmed);
            tokio::pin!(run);
            tokio::select! {
                biased;
                _=lease.cancellation.cancelled()=>{revoked=true;stop.cancel();run.await}
                _=policies.changed()=>{revoked=true;stop.cancel();run.await}
                result=&mut run=>result,
            }
        };
        let mut state = progress.lock();
        state.phase = if !cleanup_confirmed {
            Phase::CleanupUnconfirmed
        } else if revoked || stop.is_cancelled() && attempt.is_err() {
            Phase::Cancelled
        } else if attempt.is_err() {
            Phase::Failed
        } else if state.gaps > 0 {
            Phase::Partial
        } else if !live && Instant::now() >= until {
            Phase::Expired
        } else {
            Phase::Completed
        };
        if let Err(error) = attempt {
            if let NGError::Engineering(EngineeringError::Discovery(problem)) = &error {
                state.problem = Some(*problem);
            }
            let reason = match &error {
                NGError::Authentication(_) => "commissioning permission revoked".into(),
                NGError::ConfigurationConflict(_)
                | NGError::Engineering(_)
                | NGError::ConfigurationError(_) => error.to_string(),
                _ => "commissioning operation interrupted".to_owned(),
            };
            state.detail = Some(reason.chars().take(256).collect());
            tracing::warn!(task_id=%state.id,%error,"commissioning task did not complete");
        }
    }

    /// Every successful handle transfer has one close path, including a failed or cancelled Open.
    async fn run_session(&mut self, issuer: Issuer, confirmed: &mut bool) -> NGResult<()> {
        self.progress.lock().phase = Phase::Connecting;
        let deadline = self
            .access
            .deadline
            .ok_or(EngineeringError::Deadline)?
            .min(self.until);
        let session = issuer
            .prepare(
                &self.setup,
                self.budget.clone(),
                self.service.browse_bytes,
                deadline,
                &self.stop,
            )
            .await?;
        let session = Arc::new(session);
        let result = self.drive(&session, deadline).await;
        self.progress.lock().phase = Phase::Stopping;
        let close = session
            .execute(
                Command::Close,
                Instant::now() + self.service.timeout,
                &CancellationToken::new(),
            )
            .await;
        if let Err(error) = close {
            *confirmed = false;
            tracing::error!(%error,"engineering session retirement unconfirmed");
            return Err(error);
        }
        result
    }

    /// Idle lab connections never cause automatic browse, interrogation or reconnect.
    async fn drive(&mut self, session: &Arc<Session>, deadline: Instant) -> NGResult<()> {
        self.route()?;
        if self.stop.is_cancelled() {
            return Err(AuthError::Forbidden.into());
        }
        let first = session.execute(Command::Open, deadline, &self.stop).await?;
        let live = matches!(self.setup, Setup::Live(_));
        let features = session.features();
        {
            let mut state = self.progress.lock();
            state.phase = if live {
                Phase::Observing
            } else {
                Phase::Connected
            };
            state.generation = first.coverage.generation.clone();
            state.services = !live && features.contains(Features::SERVICES);
            state.directory = !live && features.contains(Features::DIRECTORY);
            state.interrogation = !live && features.contains(Features::INTERROGATE);
            state.mms =
                !live && features.contains(Features::MMS) && first.stage == "mms_associated";
            state.detail = Some(first.stage);
        }
        if live {
            return self.observe(session).await;
        }
        loop {
            let message = tokio::select! {
                biased;
                _=self.stop.cancelled()=>return Ok(()),
                _=time::sleep_until(self.until.into())=>return Ok(()),
                message=self.commands.channel.recv()=>message.ok_or(EngineeringError::Stopping)?,
                _=time::sleep(Duration::from_secs(1))=>{ self.route()?; session.check()?;continue; }
            };
            let deadline = self.until.min(message.deadline);
            self.route()?;
            let version = self.progress.lock().version;
            self.access.deadline = Some(deadline);
            let draft = self.service.editable(self.access, version).await?;
            match message.command {
                Work::Mms(domains) => {
                    self.mms(Arc::clone(session), draft, domains, deadline)
                        .await?
                }
                Work::Directory(command) => {
                    let page = session.execute(command, deadline, &self.stop).await?;
                    self.directory(session, page, deadline).await?;
                }
            }
        }
    }
}
