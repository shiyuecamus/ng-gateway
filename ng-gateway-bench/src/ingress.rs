//! Read-mode benchmarks track real session epochs while rejecting unsolicited push writes.

use ng_gateway_models::generation::{ConfigEpoch, SessionEpoch};
use ng_gateway_sdk::{
    ingress::{
        IngressError, IngressGeneration, IngressReceipt, IngressWork, PointPatch, SampleIngress,
        TimedIngressReceipt,
    },
    northward::NorthwardData,
    supervision::{
        observer::Observer,
        state::{ConnectionState, FailureReport, Phase, RetryBudgetSnapshot},
    },
};
use std::{
    sync::{
        atomic::{AtomicBool, AtomicU64, Ordering},
        Arc,
    },
    time::{Duration, Instant},
};

/// Read-only benchmark ingress tracking live supervision session epochs without host storage.
///
/// Mirrors production `ChannelSampleIngress` session fencing: each `Phase::Connecting`
/// transition mints a strictly monotonic `session_epoch`, while disconnect/reconnect/failure
/// transitions mark the generation inactive until the next session connects.
#[derive(Debug)]
pub struct ReadBenchmarkIngress {
    config_epoch: ConfigEpoch,
    session_epoch: AtomicU64,
    active: AtomicBool,
}

impl Default for ReadBenchmarkIngress {
    fn default() -> Self {
        Self::new()
    }
}

impl ReadBenchmarkIngress {
    /// Construct an inactive benchmark ingress starting at `config_epoch = 1`.
    pub fn new() -> Self {
        Self {
            config_epoch: ConfigEpoch::initial(),
            session_epoch: AtomicU64::new(0),
            active: AtomicBool::new(false),
        }
    }

    /// Build a supervision observer that advances this ingress's live `session_epoch`.
    pub fn observer(self: &Arc<Self>) -> Arc<dyn Observer> {
        Arc::new(BenchmarkSessionObserver {
            ingress: Arc::clone(self),
        })
    }

    /// Record a supervision connection phase transition matching production ingress semantics.
    pub fn on_connection_phase(&self, phase: Phase) {
        match phase {
            Phase::Connecting => {
                let next = self
                    .session_epoch
                    .fetch_add(1, Ordering::AcqRel)
                    .saturating_add(1);
                self.active.store(next != 0, Ordering::Release);
            }
            Phase::Initializing | Phase::Connected => {}
            Phase::Disconnected | Phase::Reconnecting | Phase::Failed => {
                self.active.store(false, Ordering::Release);
            }
        }
    }
}

/// Supervision observer wiring live session lifecycle transitions into [`ReadBenchmarkIngress`].
#[derive(Debug)]
struct BenchmarkSessionObserver {
    ingress: Arc<ReadBenchmarkIngress>,
}

impl Observer for BenchmarkSessionObserver {
    fn on_state(&self, state: &ConnectionState) {
        self.ingress.on_connection_phase(state.phase);
    }

    fn on_failure(&self, _: &FailureReport) {}

    fn on_backoff(&self, _: Duration, _: &RetryBudgetSnapshot) {}
}

impl SampleIngress for ReadBenchmarkIngress {
    fn retire_generation(&self, generation: IngressGeneration) -> Result<(), IngressError> {
        if generation.config_epoch != self.config_epoch {
            return Err(IngressError::ObsoleteGeneration);
        }
        let current = self.session_epoch.load(Ordering::Acquire);
        if generation.session_epoch.get() > current {
            return Err(IngressError::ObsoleteGeneration);
        }
        if generation.session_epoch.get() == current {
            self.active.store(false, Ordering::Release);
        }
        Ok(())
    }

    fn generation(&self) -> Result<IngressGeneration, IngressError> {
        if !self.active.load(Ordering::Acquire) {
            return Err(IngressError::Inactive);
        }
        let session_epoch = self.session_epoch.load(Ordering::Acquire);
        if session_epoch == 0 {
            return Err(IngressError::Inactive);
        }
        Ok(IngressGeneration {
            config_epoch: self.config_epoch,
            session_epoch: SessionEpoch::from_raw(session_epoch).ok_or(IngressError::Inactive)?,
        })
    }

    fn accept(
        &self,
        _: IngressGeneration,
        _: &[NorthwardData],
    ) -> Result<IngressReceipt, IngressError> {
        Err(IngressError::Unavailable)
    }

    fn accept_before(
        &self,
        _: IngressGeneration,
        _: &[NorthwardData],
        _: Instant,
    ) -> Result<TimedIngressReceipt, IngressError> {
        Err(IngressError::Unavailable)
    }

    fn accept_with_work(
        &self,
        _: IngressGeneration,
        _: &[NorthwardData],
        _: Option<Instant>,
        _: &mut IngressWork,
    ) -> Result<TimedIngressReceipt, IngressError> {
        Err(IngressError::Unavailable)
    }

    fn accept_patches(
        &self,
        _: IngressGeneration,
        _: &[PointPatch],
    ) -> Result<IngressReceipt, IngressError> {
        Err(IngressError::Unavailable)
    }
}
