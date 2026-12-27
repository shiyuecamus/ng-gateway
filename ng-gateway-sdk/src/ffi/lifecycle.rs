//! Serialize the actual native component's start and joined retirement.

use super::abi::{NG_STATUS_BUSY, NG_STATUS_RESOURCE_RETIRED};
use std::{
    future::Future,
    sync::atomic::{AtomicU8, Ordering},
};
use tokio::sync::{RwLock, RwLockReadGuard};

const NEW: u8 = 0;
const STARTING: u8 = 1;
const ACTIVE: u8 = 2;
const STOPPING: u8 = 3;
const STOPPED: u8 = 4;
const NEEDS_STOP: u8 = 5;

pub(super) enum TransitionError<Error> {
    Refused(u32),
    Original(Error),
}

pub(super) struct NativeLifecycle {
    phase: AtomicU8,
    gate: RwLock<()>,
}

impl Default for NativeLifecycle {
    fn default() -> Self {
        Self {
            phase: AtomicU8::new(NEW),
            gate: RwLock::new(()),
        }
    }
}

impl NativeLifecycle {
    pub(super) fn active(&self) -> bool {
        self.phase.load(Ordering::Acquire) == ACTIVE
    }

    pub(super) fn releasable(&self) -> bool {
        matches!(self.phase.load(Ordering::Acquire), NEW | STOPPED)
    }

    /// Keep the active instance running until the admitted call has left the driver.
    pub(super) async fn running(&self) -> Option<RwLockReadGuard<'_, ()>> {
        let gate = self.gate.read().await;
        self.active().then_some(gate)
    }

    /// Synchronous projection never waits for a starting or stopping component.
    pub(super) fn try_running(&self) -> Option<RwLockReadGuard<'_, ()>> {
        let guard = self.gate.try_read().ok()?;
        self.active().then_some(guard)
    }

    /// Boot observations may borrow an unstarted component when their manifest allows it.
    pub(super) async fn observation(
        &self,
        requires_start: bool,
    ) -> Option<RwLockReadGuard<'_, ()>> {
        let gate = self.gate.read().await;
        let phase = self.phase.load(Ordering::Acquire);
        (phase == ACTIVE || (!requires_start && phase == NEW)).then_some(gate)
    }

    pub(super) async fn start<Error, Start>(
        &self,
        start: impl FnOnce() -> Start,
    ) -> Result<(), TransitionError<Error>>
    where
        Start: Future<Output = Result<(), Error>>,
    {
        let _gate = self.gate.write().await;
        if self.phase.load(Ordering::Acquire) != NEW {
            return Err(TransitionError::Refused(NG_STATUS_RESOURCE_RETIRED));
        }
        self.phase.store(STARTING, Ordering::Release);
        let transition = Transition {
            phase: &self.phase,
            finished: false,
        };
        let result = start().await.map_err(TransitionError::Original);
        transition.complete(if result.is_ok() { ACTIVE } else { NEEDS_STOP });
        result
    }

    pub(super) async fn stop<Error, Stop>(
        &self,
        stop: impl FnOnce() -> Stop,
    ) -> Result<(), TransitionError<Error>>
    where
        Stop: Future<Output = Result<(), Error>>,
    {
        let _gate = self.gate.write().await;
        match self.phase.load(Ordering::Acquire) {
            STOPPED => return Ok(()),
            NEW | ACTIVE | NEEDS_STOP => {}
            _ => return Err(TransitionError::Refused(NG_STATUS_BUSY)),
        }
        self.phase.store(STOPPING, Ordering::Release);
        let transition = Transition {
            phase: &self.phase,
            finished: false,
        };
        let result = stop().await.map_err(TransitionError::Original);
        transition.complete(if result.is_ok() { STOPPED } else { NEEDS_STOP });
        result
    }
}

struct Transition<'a> {
    phase: &'a AtomicU8,
    finished: bool,
}

impl Transition<'_> {
    fn complete(mut self, value: u8) {
        self.phase.store(value, Ordering::Release);
        self.finished = true;
    }
}

impl Drop for Transition<'_> {
    fn drop(&mut self) {
        if !self.finished {
            self.phase.store(NEEDS_STOP, Ordering::Release);
        }
    }
}
