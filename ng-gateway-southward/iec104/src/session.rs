//! Supervised source ownership with independent, bounded read-service scheduling.

use crate::{
    connection::{
        interrogation::Completion, state::ConnectionLifecycle, Connection, ConnectionTask,
    },
    handle::{Iec104Handle, SourceActivity},
    query::Target,
    types::Iec104Channel,
};
use ng_gateway_sdk::{
    error::{DriverError, DriverResult},
    ingress::IngressGeneration,
    supervision::protocol::{RunOutcome, Session, SessionContext},
};
use ng_proto_iec104::asdu::Asdu;
use ng_proto_iec104::interrogation::{Conclusion, Kind, Target as NativeTarget};
use std::{
    collections::{HashSet, VecDeque},
    pin::Pin,
    sync::Arc,
    time::{Duration, Instant},
};
use tokio::{
    task::{JoinHandle, JoinSet},
    time::{Interval, Sleep},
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
}

impl Schedule {
    /// Conservative logical metadata allowance; this is not a resident-RSS claim.
    pub(crate) const fn retained_bytes_per_target() -> usize {
        std::mem::size_of::<Target>()
            + 2 * std::mem::size_of::<Scheduled>()
            + 4 * std::mem::size_of::<NativeTarget>()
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
        Ok(Self { pending, retained })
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
                self.pending.push_back(Scheduled { target, deadline });
            }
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
        Ok(Self(when.map(|when| {
            Box::pin(tokio::time::sleep_until(when.into()))
        })))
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
            None => std::future::pending::<()>().await,
        }
    }
}

struct OptionalInterval(Option<Interval>);

impl OptionalInterval {
    fn new(seconds: u32) -> Self {
        Self(if seconds == 0 {
            None
        } else {
            let mut timer = tokio::time::interval(Duration::from_secs(u64::from(seconds)));
            timer.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            timer.reset();
            Some(timer)
        })
    }

    async fn tick(&mut self) {
        match &mut self.0 {
            Some(timer) => {
                timer.tick().await;
            }
            None => std::future::pending::<()>().await,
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
            result = tokio::time::timeout(Duration::from_millis(timeout_ms), self.proto_session.wait_for_state(ConnectionLifecycle::Active)) => result.unwrap_or(false),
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
        let mut incoming = self
            .proto_session
            .take_asdu_receiver()
            .await
            .ok_or_else(|| {
                DriverError::InvalidStateError(
                    "IEC104 application receiver was already taken".into(),
                )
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
                    let Some(received) = message else { break; };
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
                _ = tokio::task::yield_now(), if !schedule.pending.is_empty() && jobs.len()<usize::from(config.interrogation_parallelism) => {}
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
