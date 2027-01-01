//! Supervised source ownership with independent, bounded read-service scheduling.

use crate::{
    connection::{
        interrogation::Completion, monitor::Event, state::ConnectionLifecycle, Connection,
        ConnectionTask,
    },
    handle::{Iec104Handle, SourceActivity},
    query::Target,
    types::{Iec104Channel, Iec104ChannelConfig},
};
use ng_gateway_sdk::{
    error::{DriverError, DriverResult},
    ingress::IngressGeneration,
    supervision::protocol::{RunOutcome, Session, SessionContext},
};
use ng_proto_iec104::{
    asdu::Asdu,
    interrogation::{Conclusion, Kind, Target as NativeTarget},
};
use std::{
    collections::{HashMap, HashSet, VecDeque},
    future, mem,
    pin::Pin,
    slice,
    sync::Arc,
    time::{Duration, Instant},
};
use tokio::{
    task::{self, JoinHandle, JoinSet},
    time::{self, Interval, MissedTickBehavior, Sleep},
};
use tokio_util::sync::CancellationToken;

#[derive(Clone, Copy)]
struct Scheduled {
    target: Target,
    deadline: Instant,
}

/// Each configured CA/service is either queued or active once; ticks coalesce.
pub(crate) struct Schedule {
    pending: VecDeque<Scheduled>,
    retained: HashSet<NativeTarget>,
    last_queued: HashMap<NativeTarget, Instant>,
}

impl Schedule {
    /// Conservative logical metadata allowance; this is not a resident-RSS claim.
    pub(crate) const fn retained_bytes_per_target() -> usize {
        mem::size_of::<Target>()
            + 2 * mem::size_of::<Scheduled>()
            + 4 * mem::size_of::<NativeTarget>()
            + 4 * mem::size_of::<(NativeTarget, Instant)>()
    }

    fn new(target_count: usize) -> DriverResult<Self> {
        let mut pending = VecDeque::new();
        pending.try_reserve_exact(target_count).map_err(|cause| {
            DriverError::ResourceExhausted {
                resource: cause.to_string(),
            }
        })?;
        let mut retained = HashSet::new();
        retained
            .try_reserve(target_count)
            .map_err(|cause| DriverError::ResourceExhausted {
                resource: cause.to_string(),
            })?;
        let mut last_queued = HashMap::new();
        last_queued
            .try_reserve(target_count)
            .map_err(|_| DriverError::DataAdmission)?;
        Ok(Self {
            pending,
            retained,
            last_queued,
        })
    }

    fn enqueue(&mut self, targets: &[Target], kind: Kind, timeout: Duration) -> DriverResult<()> {
        let deadline = Instant::now().checked_add(timeout).ok_or_else(|| {
            DriverError::ConfigurationError(
                "Interrogation deadline exceeds the monotonic clock range".into(),
            )
        })?;
        for &target in targets {
            let key = NativeTarget::from(target);
            if key.kind == kind && self.retained.insert(key) {
                self.last_queued.insert(key, Instant::now());
                self.pending.push_back(Scheduled { target, deadline });
            }
        }
        Ok(())
    }

    /// Only an explicitly configured production interval authorizes another active read.
    /// The startup flags alone confer no permanent interrogation permission.
    fn recover(
        &mut self,
        station: Option<u16>,
        targets: &[Target],
        config: &Iec104ChannelConfig,
        timeout: Duration,
    ) -> DriverResult<()> {
        for &target in targets {
            let native = NativeTarget::from(target);
            if station.is_some_and(|ca| ca != native.common_address) {
                continue;
            }
            let interval = match native.kind {
                Kind::General => config.periodic_gi_interval_secs,
                Kind::Counter => config.periodic_ci_interval_secs,
            };
            if interval == 0
                || self
                    .last_queued
                    .get(&native)
                    .is_some_and(|last| last.elapsed() < Duration::from_secs(u64::from(interval)))
            {
                continue;
            }
            self.enqueue(slice::from_ref(&target), native.kind, timeout)?;
        }
        Ok(())
    }
}

struct Deadline(Option<Pin<Box<Sleep>>>);

impl Deadline {
    fn new(duration: Option<Duration>) -> DriverResult<Self> {
        let when = duration
            .map(|duration| {
                Instant::now().checked_add(duration).ok_or_else(|| {
                    DriverError::ConfigurationError(
                        "Source-silence deadline exceeds the monotonic clock range".into(),
                    )
                })
            })
            .transpose()?;
        Ok(Self(
            when.map(|when| Box::pin(time::sleep_until(when.into()))),
        ))
    }

    fn received(&mut self, at: Instant, duration: Duration) -> DriverResult<()> {
        if let Some(timer) = &mut self.0 {
            let when = at.checked_add(duration).ok_or_else(|| {
                DriverError::ConfigurationError(
                    "Source reception deadline exceeds the monotonic clock range".into(),
                )
            })?;
            timer.as_mut().reset(when.into());
        }
        Ok(())
    }

    async fn wait(&mut self) {
        match &mut self.0 {
            Some(timer) => timer.as_mut().await,
            None => future::pending::<()>().await,
        }
    }
}

struct OptionalInterval(Option<Interval>);

impl OptionalInterval {
    fn new(seconds: u32) -> Self {
        Self(if seconds == 0 {
            None
        } else {
            let mut timer = time::interval(Duration::from_secs(u64::from(seconds)));
            timer.set_missed_tick_behavior(MissedTickBehavior::Skip);
            timer.reset();
            Some(timer)
        })
    }

    async fn tick(&mut self) {
        match &mut self.0 {
            Some(timer) => {
                timer.tick().await;
            }
            None => future::pending::<()>().await,
        }
    }
}

/// One SDK attempt owns the native actor, scheduled jobs and captured source fence.
pub struct Iec104Session {
    pub(crate) handle: Arc<Iec104Handle>,
    pub(crate) channel: Arc<Iec104Channel>,
    pub(crate) proto_session: Arc<Connection>,
    pub(crate) event_loop: Option<ConnectionTask>,
    pub(crate) event_loop_cancel: Option<CancellationToken>,
    pub(crate) event_loop_join: Option<JoinHandle<()>>,
    pub(crate) targets: Arc<[Target]>,
    pub(crate) shutdown_failure: Option<String>,
    pub(crate) generation: Option<IngressGeneration>,
}

#[async_trait::async_trait]
impl Session for Iec104Session {
    type Handle = Iec104Handle;
    type Error = DriverError;

    fn handle(&self) -> &Arc<Self::Handle> {
        &self.handle
    }

    async fn init(&mut self, ctx: &SessionContext) -> DriverResult<()> {
        self.handle
            .set_reconnect_handle(Some(ctx.reconnect.clone()));
        let event_loop = self.event_loop.take().ok_or_else(|| {
            DriverError::InvalidStateError("IEC104 attempt was already initialized".into())
        })?;
        let cancel = event_loop.cancel_token();
        self.event_loop_join = Some(event_loop.spawn());
        self.event_loop_cancel = Some(cancel.clone());
        let timeout_ms = u64::from(self.channel.config.t1_ms)
            .min(self.channel.connection_policy.connect_timeout_ms)
            .max(1);
        let ready = tokio::select! {
            biased;
            _ = ctx.cancel.cancelled() => false,
            result = time::timeout(Duration::from_millis(timeout_ms), self.proto_session.wait_for_state(ConnectionLifecycle::Active)) => result.unwrap_or(false),
        };
        if !ready {
            cancel.cancel();
            return Err(DriverError::Timeout(Duration::from_millis(timeout_ms)));
        }
        let generation = self
            .handle
            .ingress
            .generation()
            .map_err(|error| DriverError::ExecutionError(error.to_string()))?;
        self.generation = Some(generation);
        self.handle
            .bind_session(Arc::clone(&self.proto_session), generation)?;
        // Link readiness is independent from source baseline and application-service completion.
        Ok(())
    }

    async fn run(&mut self, ctx: SessionContext) -> DriverResult<RunOutcome> {
        let generation = self.generation.ok_or(DriverError::ServiceUnavailable)?;
        let mut incoming = self.proto_session.take_monitoring().await.ok_or_else(|| {
            DriverError::InvalidStateError("IEC104 application receiver was already taken".into())
        })?;
        let config = &self.channel.config;
        let timeout = Duration::from_millis(self.channel.connection_policy.read_timeout_ms);
        if timeout.is_zero() {
            return Err(DriverError::ConfigurationError(
                "Interrogation read timeout must be positive".into(),
            ));
        }
        let mut schedule = Schedule::new(self.targets.len())?;
        if config.auto_startup_counter_interrogation {
            schedule.enqueue(&self.targets, Kind::Counter, timeout)?;
        }
        if config.auto_startup_general_interrogation {
            schedule.enqueue(&self.targets, Kind::General, timeout)?;
        }
        let mut general = OptionalInterval::new(config.periodic_gi_interval_secs);
        let mut counter = OptionalInterval::new(config.periodic_ci_interval_secs);
        let silence_duration = (config.data_silence_timeout_secs > 0)
            .then(|| Duration::from_secs(u64::from(config.data_silence_timeout_secs)));
        let mut silence = Deadline::new(silence_duration)?;
        let mut lifecycle = self.proto_session.lifecycle();
        let stop = ctx.cancel.child_token();
        let _stop_guard = stop.clone().drop_guard();
        let mut jobs: JoinSet<(Target, DriverResult<Completion>)> = JoinSet::new();
        let mut failure = None;
        loop {
            // Bound both spawned fixed-size futures and expired-queue work per iteration.
            for _ in 0..config.interrogation_parallelism {
                if jobs.len() >= usize::from(config.interrogation_parallelism) {
                    break;
                }
                let Some(scheduled) = schedule.pending.pop_front() else {
                    break;
                };
                if Instant::now() >= scheduled.deadline {
                    schedule
                        .retained
                        .remove(&NativeTarget::from(scheduled.target));
                    tracing::warn!(channel_id=self.channel.id,target=?scheduled.target,"interrogation expired before native admission; no request sent");
                    continue;
                }
                let session = Arc::clone(&self.proto_session);
                let cancel = stop.child_token();
                jobs.spawn(async move {
                    let result = match Asdu::try_from(scheduled.target) {
                        Ok(asdu) => session
                            .interrogate(asdu, scheduled.deadline, cancel.into())
                            .await
                            .map_err(DriverError::from),
                        Err(error) => Err(error),
                    };
                    (scheduled.target, result)
                });
            }
            tokio::select! {
                _ = ctx.cancel.cancelled() => break,
                changed = lifecycle.changed() => {
                    if changed.is_err() || matches!(*lifecycle.borrow(),ConnectionLifecycle::Closed|ConnectionLifecycle::Failed(_)) { break; }
                }
                message = incoming.recv() => {
                    let received = match message {
                        None=>break,
                        Some(Event::Frame(record))=>record,
                        Some(Event::Gap(gap))=>{
                            if let Err(error)=self.handle.invalidate_gap(generation,gap) {
                                failure=Some(error);
                                break;
                            }
                            if let Err(error)=schedule.recover(gap.scope.station(),&self.targets,config,timeout) {
                                failure=Some(error);
                                break;
                            }
                            continue;
                        }
                    };
                    match self.handle.process_asdu(&received,generation,silence_duration) {
                        SourceActivity::Ignored => {},
                        SourceActivity::Expired => {
                            self.handle.request_reconnect("queued process information exceeded source-silence age");
                            break;
                        },
                        SourceActivity::Observed => {
                            if let Some(duration) = silence_duration {
                                if let Err(error) = silence.received(received.received_at,duration) { failure=Some(error);break; }
                            }
                        }
                    }
                }
                completed = jobs.join_next(), if !jobs.is_empty() => {
                    match completed {
                        Some(Ok((target,result))) => {
                            schedule.retained.remove(&NativeTarget::from(target));
                            match result {
                                Ok(completion) if completion.result==Conclusion::Completed => tracing::debug!(channel_id=self.channel.id,?target,?completion,"remote interrogation terminated; point coverage remains independent"),
                                Ok(completion) => tracing::warn!(channel_id=self.channel.id,?target,?completion,"remote interrogation rejected"),
                                Err(error) => tracing::warn!(channel_id=self.channel.id,?target,%error,"interrogation did not obtain application completion"),
                            }
                        }
                        Some(Err(error)) => { failure=Some(DriverError::ExecutionError(error.to_string()));break; }
                        None => {}
                    }
                }
                _ = general.tick() => {
                    if let Err(error)=schedule.enqueue(&self.targets,Kind::General,timeout) { failure=Some(error);break; }
                }
                _ = counter.tick() => {
                    if let Err(error)=schedule.enqueue(&self.targets,Kind::Counter,timeout) { failure=Some(error);break; }
                }
                _ = task::yield_now(), if !schedule.pending.is_empty() && jobs.len()<usize::from(config.interrogation_parallelism) => {}
                _ = silence.wait() => {
                    tracing::warn!(channel_id=self.channel.id,timeout_secs=config.data_silence_timeout_secs,"qualified process-data silence; requesting reconnect");
                    self.handle.request_reconnect("qualified process-data silence");
                    break;
                }
            }
        }
        stop.cancel();
        while let Some(completed) = jobs.join_next().await {
            if let Err(error) = completed {
                failure = Some(DriverError::ExecutionError(error.to_string()));
            }
        }
        if let Some(error) = failure {
            Err(error)
        } else {
            Ok(RunOutcome::Disconnected)
        }
    }

    async fn shutdown(&mut self) -> DriverResult<()> {
        if let Some(generation) = self.generation {
            self.handle.unbind_session(generation);
        }
        self.handle.set_reconnect_handle(None);
        if let Some(cancel) = &self.event_loop_cancel {
            cancel.cancel();
        }
        self.event_loop = None;
        if let Some(reason) = &self.shutdown_failure {
            return Err(DriverError::ShutdownIncomplete {
                reason: reason.clone(),
            });
        }
        if let Some(owner) = self.event_loop_join.as_mut() {
            let result = owner.await;
            self.event_loop_join = None;
            if let Err(error) = result {
                let reason = format!("IEC104 native event loop did not finish cleanly: {error}");
                self.shutdown_failure = Some(reason.clone());
                return Err(DriverError::ShutdownIncomplete { reason });
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ng_proto_iec104::command::{CounterQualifier, InterrogationQualifier};
    use std::error::Error as StdError;

    #[test]
    fn loss_recovery_never_invents_an_active_scan_permission() -> Result<(), Box<dyn StdError>> {
        let mut config: Iec104ChannelConfig =
            serde_json::from_value(serde_json::json!({"host":"127.0.0.1"}))?;
        config.periodic_gi_interval_secs = 0;
        config.periodic_ci_interval_secs = 0;
        let targets = [
            Target::General {
                ca: 1,
                qoi: InterrogationQualifier::try_from(20)?,
            },
            Target::General {
                ca: 2,
                qoi: InterrogationQualifier::try_from(20)?,
            },
            Target::Counter {
                ca: 1,
                qcc: CounterQualifier::try_from(5)?,
            },
        ];
        let mut schedule = Schedule::new(targets.len())?;
        let deadline = Duration::from_secs(1);
        schedule.recover(None, &targets, &config, deadline)?;
        assert!(schedule.pending.is_empty());
        config.periodic_gi_interval_secs = 60;
        for _ in 0..10 {
            schedule.recover(Some(1), &targets, &config, deadline)?;
        }
        assert_eq!(schedule.pending.len(), 1);
        let first = schedule.pending.pop_front().ok_or("missing recovery")?;
        let target = NativeTarget::from(first.target);
        assert_eq!(target.common_address, 1);
        assert_eq!(target.kind, Kind::General);
        schedule.retained.remove(&target);
        schedule.recover(Some(1), &targets, &config, deadline)?;
        assert!(schedule.pending.is_empty());
        schedule.recover(None, &targets, &config, deadline)?;
        assert_eq!(schedule.pending.len(), 1);
        Ok(())
    }

    /// Repeated timer ticks cannot renew queued deadlines or grow duplicate work.
    #[test]
    fn scheduled_reads_coalesce_without_renewing_the_original_deadline() -> DriverResult<()> {
        let targets = [
            Target::General {
                ca: 1,
                qoi: InterrogationQualifier::try_from(20)
                    .map_err(|cause| DriverError::ConfigurationError(cause.to_string()))?,
            },
            Target::Counter {
                ca: 1,
                qcc: CounterQualifier::try_from(5)
                    .map_err(|cause| DriverError::ConfigurationError(cause.to_string()))?,
            },
        ];
        let mut schedule = Schedule::new(targets.len())?;
        schedule.enqueue(&targets, Kind::General, Duration::from_secs(1))?;
        let original = schedule
            .pending
            .front()
            .ok_or_else(|| DriverError::ExecutionError("scheduled read absent".into()))?
            .deadline;
        schedule.enqueue(&targets, Kind::General, Duration::from_secs(100))?;
        assert_eq!(schedule.pending.len(), 1);
        assert_eq!(
            schedule.pending.front().map(|entry| entry.deadline),
            Some(original)
        );
        schedule.enqueue(&targets, Kind::Counter, Duration::from_secs(1))?;
        assert_eq!(schedule.pending.len(), 2);
        assert_eq!(schedule.retained.len(), 2);
        Ok(())
    }

    /// An admission failure is atomic rather than creating already expired work.
    #[test]
    fn unrepresentable_deadlines_cannot_leave_an_owned_queue_entry() -> DriverResult<()> {
        let targets = [Target::General {
            ca: 1,
            qoi: InterrogationQualifier::try_from(20)
                .map_err(|cause| DriverError::ConfigurationError(cause.to_string()))?,
        }];
        let mut schedule = Schedule::new(1)?;
        assert!(schedule
            .enqueue(&targets, Kind::General, Duration::MAX)
            .is_err());
        assert!(schedule.pending.is_empty());
        assert!(schedule.retained.is_empty());
        Ok(())
    }
}
