//! The process-wide clock observed by the supervisor and the binary's independent exit thread.

use crate::run::{InstalledRun, ProcessExit};
use ng_gateway_domain::{
    error::{lifecycle::ProcessStateError, NGError, NGResult},
    settings::General,
};
use std::{
    io::Result as StdResult,
    sync::{Arc, Condvar, Mutex, MutexGuard, OnceLock},
    time::{Duration, Instant},
};
use uuid::Uuid;

/// The last active process boundary at which retirement could not be confirmed.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Expired {
    /// Startup and any rollback still in progress crossed the original startup limit.
    Startup,
    /// Work or runtime destruction continued past the original stop limit.
    Shutdown,
}

impl Expired {
    /// Exit status usable even when logging and persistence cannot make progress.
    pub fn exit_code(self) -> i32 {
        match self {
            Self::Startup => 70,
            Self::Shutdown => 71,
        }
    }
}

#[derive(Clone, Copy)]
enum Phase {
    Starting,
    Stopping { at: Instant, reason: Expired },
    Running,
    Retired,
    Expired(Expired),
}

impl Phase {
    fn active(self, startup: Instant) -> Option<(Instant, Expired)> {
        match self {
            Self::Starting => Some((startup, Expired::Startup)),
            Self::Stopping { at, reason } => Some((at, reason)),
            _ => None,
        }
    }
}

/// One monotonic startup origin and one non-renewable stop boundary for the process.
pub struct ProcessDeadline {
    /// Process identity used by both task admission and the durable run record.
    pub(crate) id: Uuid,
    startup: Instant,
    phase: Mutex<Phase>,
    changed: Condvar,
    run: OnceLock<Arc<InstalledRun>>,
}

impl ProcessDeadline {
    /// Start timing before creating the host executor or acquiring installation resources.
    pub fn new(settings: &General) -> NGResult<Self> {
        let startup = Instant::now()
            .checked_add(Duration::from_millis(settings.startup_timeout_ms))
            .ok_or(ProcessStateError::StartupDeadlineRange)?;
        Ok(Self {
            id: Uuid::new_v4(),
            startup,
            phase: Mutex::new(Phase::Starting),
            changed: Condvar::new(),
            run: OnceLock::new(),
        })
    }

    pub(crate) fn installed_run(&self) -> Option<&InstalledRun> {
        self.run.get().map(Arc::as_ref)
    }

    pub(crate) fn install_run(&self, run: Arc<InstalledRun>) -> NGResult<()> {
        self.run
            .set(run)
            .map_err(|_| NGError::InvalidStateError("process run already installed".into()))
    }

    /// Called by the binary after all runtime destructors return, while the installation
    /// lease still excludes another run. A missing receipt is recovered as unconfirmed.
    pub fn publish_exit(&self, succeeded: bool) -> StdResult<()> {
        if let Some(run) = self.run.get() {
            run.publish_exit(if succeeded {
                ProcessExit::Clean
            } else {
                ProcessExit::Failed
            })?;
        }
        Ok(())
    }

    fn phase(&self) -> MutexGuard<'_, Phase> {
        self.phase
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
    }

    pub(super) fn startup(&self) -> Instant {
        self.startup
    }

    pub(super) fn ready(&self) -> bool {
        let mut phase = self.phase();
        if matches!(*phase, Phase::Starting) && Instant::now() < self.startup {
            *phase = Phase::Running;
            self.changed.notify_all();
            return true;
        }
        false
    }

    /// The supervisor calls this only for the first stop request. An interrupted startup
    /// retains the earlier of its own deadline and the requested shutdown deadline.
    pub(super) fn stopping(&self, requested: Instant) -> Instant {
        let mut phase = self.phase();
        let (at, reason) = match *phase {
            Phase::Starting if self.startup <= requested => (self.startup, Expired::Startup),
            Phase::Stopping { at, .. } => return at,
            Phase::Expired(Expired::Startup) => return self.startup,
            Phase::Expired(_) | Phase::Retired => return requested,
            _ => (requested, Expired::Shutdown),
        };
        *phase = Phase::Stopping { at, reason };
        self.changed.notify_all();
        at
    }

    /// Disarm only after the service owners and the host runtime have actually retired.
    pub fn retired(&self) -> Option<Instant> {
        let mut phase = self.phase();
        let active = phase.active(self.startup);
        if let Some((at, reason)) = active.filter(|(at, _)| Instant::now() >= *at) {
            *phase = Phase::Expired(reason);
            self.changed.notify_all();
            return Some(at);
        }
        if !matches!(*phase, Phase::Expired(_)) {
            *phase = Phase::Retired;
        }
        self.changed.notify_all();
        active.map(|(at, _)| at)
    }

    /// Wait from a dedicated OS thread; this continues to run if all async workers stall.
    pub fn wait(&self) -> Option<Expired> {
        let mut phase = self.phase();
        loop {
            match *phase {
                Phase::Running => {
                    phase = self
                        .changed
                        .wait(phase)
                        .unwrap_or_else(|poison| poison.into_inner());
                }
                Phase::Starting | Phase::Stopping { .. } => {
                    let (at, reason) = match *phase {
                        Phase::Stopping { at, reason } => (at, reason),
                        _ => (self.startup, Expired::Startup),
                    };
                    let remaining = at.saturating_duration_since(Instant::now());
                    if remaining.is_zero() {
                        *phase = Phase::Expired(reason);
                        return Some(reason);
                    }
                    (phase, _) = self
                        .changed
                        .wait_timeout(phase, remaining)
                        .unwrap_or_else(|poison| poison.into_inner());
                }
                Phase::Retired => return None,
                Phase::Expired(reason) => return Some(reason),
            }
        }
    }
}

#[cfg(test)]
#[path = "../../../tests/unit/process_deadline.rs"]
mod tests;
