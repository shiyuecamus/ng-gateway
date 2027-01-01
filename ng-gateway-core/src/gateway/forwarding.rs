//! The single telemetry forwarder retains its final pass until the application observes it.

use crate::{
    northward::manager::NGNorthwardManager,
    southward::{bus::SouthwardDataBus, NGSouthwardManager},
};
use ng_gateway_domain::{
    error::{NGError, NGResult},
    lifecycle::tasks::ProcessTasks,
};
use ng_gateway_models::lifecycle::{ForwardingWatermark, StartupStage, TaskRole};
use ng_gateway_runtime::{pulse::OwnerPulse, supervision::TaskTicket};
use std::{
    io::Result as StdResult,
    sync::{Arc, OnceLock},
    time::Duration,
};
use tokio::{
    sync::Mutex,
    task as tokio_task,
    time::{self, Instant},
};
use tokio_util::sync::CancellationToken;
use tracing::Instrument;

enum State {
    Prepared,
    Running(TaskTicket<NGError>),
    Sealed(ForwardingWatermark),
    Failed(Arc<NGError>),
}

/// Own the sole dirty-state pump and its supervised, acknowledged final pass.
pub(crate) struct Forwarder {
    stop: CancellationToken,
    pulse: Arc<OwnerPulse>,
    end: Arc<OnceLock<ForwardingWatermark>>,
    state: Mutex<State>,
}

impl Forwarder {
    /// Prepare a stopped, single-start owner.
    pub(crate) fn new() -> Self {
        Self {
            stop: CancellationToken::new(),
            pulse: Arc::new(OwnerPulse::default()),
            end: Arc::new(OnceLock::new()),
            state: Mutex::new(State::Prepared),
        }
    }

    /// Register the resident task before accepting its final-pass obligation.
    pub(crate) async fn start(
        &self,
        tasks: &ProcessTasks,
        north: Arc<NGNorthwardManager>,
        south: Arc<NGSouthwardManager>,
        bus: Arc<SouthwardDataBus>,
    ) -> NGResult<()> {
        let mut state = self.state.lock().await;
        if !matches!(*state, State::Prepared) || self.stop.is_cancelled() {
            return Err(NGError::InvalidStateError(
                "the telemetry forwarder has already started or stopped".into(),
            ));
        }
        let stop = self.stop.clone();
        let pulse = Arc::clone(&self.pulse);
        let end = Arc::clone(&self.end);
        let task = tasks.resident(
            TaskRole::TelemetryForwarder,
            StartupStage::GatewayStart,
            move || {
                async move {
                let mut retry = None;
                let mut delay = Duration::from_millis(50);
                loop {
                    let final_pass = tokio::select! {
                        biased;
                        _ = stop.cancelled() => true,
                        requested = pulse.requested() => { pulse.confirm(requested); continue; },
                        _ = time::sleep_until(retry.unwrap_or_else(Instant::now)), if retry.is_some() => false,
                        _ = bus.notified() => false,
                    };
                    let requested = bus.take_repair();
                    if final_pass || retry.map_or(requested, |at| Instant::now() >= at) {
                        let pending = south.runtime.slot_directory.load().repair_losses();
                        if final_pass && pending {
                            return Err(NGError::ShutdownError("unresolved southward freshness gaps".into()));
                        }
                        retry = pending.then(|| Instant::now() + delay);
                        delay = if pending { (delay * 2).min(Duration::from_secs(1)) } else { Duration::from_millis(50) };
                    }
                    let before = bus.publication_wakes();
                    if bus.take_lifecycle_dirty() || final_pass {
                        north.request_device_sync();
                    }
                    let mut offered = 0u64;
                    let mut deferred = 0u64;
                    if final_pass {
                        // On final shutdown pass, drain all pending bounded batches cleanly
                        // without re-dirtying southward state across healthy sinks.
                        loop {
                            let pending = south.take_pending_canonical_batches();
                            if pending.is_empty() {
                                break;
                            }
                            offered += pending.len() as u64;
                            for batch in pending {
                                if !north.route_canonical_batch(&batch) {
                                    deferred += 1;
                                }
                                tokio_task::consume_budget().await;
                            }
                        }
                        if before == i64::MAX as u64 || before != bus.publication_wakes() {
                            return Err(NGError::ShutdownError(
                                "source publication crossed the final forwarding fence".into(),
                            ));
                        }
                        end.set(ForwardingWatermark {
                            publication_wakes: before,
                            final_dispatches: offered,
                            fully_admitted_dispatches: offered.saturating_sub(deferred),
                        })
                        .map_err(|_| {
                            NGError::InvalidStateError("telemetry watermark already sealed".into())
                        })?;
                        return Ok(());
                    }
                    let pending = south.take_pending_canonical_batches();
                    for batch in pending {
                        let _ = north.route_canonical_batch(&batch);
                        tokio_task::consume_budget().await;
                    }
                    if south.has_pending_canonical_batches() {
                        bus.notify();
                    }
                }
            }
            .in_current_span()
            },
        )?;
        *state = State::Running(task);
        Ok(())
    }

    pub(super) async fn check_responsive(&self, until: Instant) -> StdResult<()> {
        self.pulse.check(until).await
    }

    /// Called after field producers have been stopped. Cancellation of the waiter preserves
    /// both the real JoinHandle and the original stop signal.
    pub(crate) async fn finish(&self) -> NGResult<()> {
        let mut state = self.state.lock().await;
        if let State::Running(task) = &*state {
            task.expect_stop();
            self.stop.cancel();
            *state = match task.wait().await {
                Ok(_) => match self.end.get().copied() {
                    Some(end) => State::Sealed(end),
                    None => State::Failed(Arc::new(NGError::ShutdownError(
                        "forwarder exited without a watermark".into(),
                    ))),
                },
                Err(error) => State::Failed(Arc::new(NGError::StdError(Box::new(error)))),
            };
        } else {
            self.stop.cancel();
        }
        match &*state {
            State::Failed(error) => Err(NGError::StdError(Box::new(Arc::clone(error)))),
            _ => Ok(()),
        }
    }

    /// Return only the sealed final publication cut.
    pub(crate) async fn watermark(&self) -> Option<ForwardingWatermark> {
        match &*self.state.lock().await {
            State::Sealed(end) => Some(*end),
            _ => None,
        }
    }
}
