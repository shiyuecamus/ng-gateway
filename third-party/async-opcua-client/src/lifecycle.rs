//! Original-domain session shutdown authority and retained completion errors.

use ng_gateway_runtime::{admission::ByteBudget, cancellation::Cancellation};
use opcua_core::sync::Mutex;
use opcua_types::{
    admission::{shared::SharedDecoded, DecodeScope},
    EncodingResult, Error, StatusCode,
};
use std::{
    error::Error as StdError,
    fmt,
    sync::OnceLock,
    time::{Duration, Instant},
};
use tokio::sync::Notify;

/// Local managed-session phase; a terminal close cannot publish Connected again.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SessionPhase {
    Dormant,
    Connecting,
    Connected,
    Closing,
    Closed,
}

/// The first accepted shutdown owns its original finite deadline and deletion policy.
#[derive(Clone, Copy, Debug)]
pub(crate) struct CloseRequest {
    pub(crate) deadline: Instant,
    pub(crate) delete_subscriptions: bool,
}

struct LifecycleState {
    phase: SessionPhase,
    loop_running: bool,
    /// Real socket progress is distinct from full state/future retirement.
    transport_stopped: bool,
    requested: Option<CloseRequest>,
}

/// A separately admitted lifecycle can outlive Session through waiters and completion errors.
pub(crate) struct SessionLifecycle {
    state: Mutex<LifecycleState>,
    changed: Notify,
    stop: Cancellation,
    outcome: OnceLock<EncodingResult<()>>,
}

impl SessionLifecycle {
    /// Reserve the actual shared object and canonical runtime cancellation before publication.
    pub(crate) fn new(budget: &ByteBudget) -> EncodingResult<SharedDecoded<Self>> {
        SharedDecoded::build(DecodeScope::new(budget), |_| {
            let stop = Cancellation::scope(None, budget.clone())
                .map_err(|_| Error::from(StatusCode::BadEncodingLimitsExceeded))?;
            Ok(Self {
                state: Mutex::new(LifecycleState {
                    phase: SessionPhase::Dormant,
                    loop_running: false,
                    transport_stopped: true,
                    requested: None,
                }),
                changed: Notify::new(),
                stop,
                outcome: OnceLock::new(),
            })
        })
    }

    /// Observe local state without cloning a channel or allocating a waiter node.
    pub(crate) fn phase(&self) -> SessionPhase {
        self.state.lock().phase
    }

    /// Claim one actual event-loop owner before transport I/O; closure is irreversible.
    pub(crate) fn start_loop(&self) -> EncodingResult<bool> {
        let mut state = self.state.lock();
        if state.requested.is_some() || state.phase == SessionPhase::Closed {
            return Ok(false);
        }
        if state.loop_running {
            return Err(StatusCode::BadInvalidState.into());
        }
        state.loop_running = true;
        Ok(true)
    }

    /// Publish only a nonterminal phase; never resurrect a session after terminal close.
    pub(crate) fn transition(&self, phase: SessionPhase) -> EncodingResult<()> {
        {
            let mut state = self.state.lock();
            if state.requested.is_some() || state.phase == SessionPhase::Closed {
                return Err(StatusCode::BadInvalidState.into());
            }
            if !matches!(
                phase,
                SessionPhase::Dormant | SessionPhase::Connecting | SessionPhase::Connected
            ) {
                return Err(StatusCode::BadInvalidArgument.into());
            }
            state.phase = phase;
            state.transport_stopped = phase == SessionPhase::Dormant;
        }
        self.changed.notify_waiters();
        Ok(())
    }

    /// Capture one original close deadline and wake connecting/backoff/active owners without spawning.
    pub(crate) fn request_close(
        &self,
        timeout: Duration,
        delete_subscriptions: bool,
    ) -> EncodingResult<CloseRequest> {
        if timeout.is_zero() {
            return Err(StatusCode::BadInvalidArgument.into());
        }
        let deadline = Instant::now()
            .checked_add(timeout)
            .ok_or(StatusCode::BadOutOfRange)?;
        let request = {
            let mut state = self.state.lock();
            if let Some(request) = state.requested {
                return Ok(request);
            }
            let request = CloseRequest {
                deadline,
                delete_subscriptions,
            };
            state.requested = Some(request);
            if state.phase != SessionPhase::Closed {
                state.phase = SessionPhase::Closing;
            }
            request
        };
        self.stop.cancel();
        self.changed.notify_waiters();
        Ok(request)
    }

    /// Whether a real managed loop currently owns transport progress.
    pub(crate) fn loop_running(&self) -> bool {
        self.state.lock().loop_running
    }

    /// Observe whether the immutable completed outcome retains an actual failure.
    pub(crate) fn failed(&self) -> bool {
        self.failure().is_some()
    }

    /// Borrow the original request; a later waiter never extends or replaces it.
    pub(crate) fn close_request(&self) -> Option<CloseRequest> {
        self.state.lock().requested
    }

    /// A parked connector or writer observes the same original terminal authority.
    pub(crate) async fn close_requested(&self) {
        self.stop.cancelled().await;
    }

    /// Complete only after actual transport/future owners have retired; preserve the original Error.
    pub(crate) fn finish(&self, result: EncodingResult<()>) {
        let _ = self.outcome.set(result);
        {
            let mut state = self.state.lock();
            state.phase = SessionPhase::Closed;
            state.loop_running = false;
            state.transport_stopped = true;
        }
        self.changed.notify_waiters();
    }

    /// The native transport has stopped its real I/O, but outer state may still retain payloads.
    /// Only the managed loop calls this after TransportPollResult::Closed; it does not complete shutdown.
    pub(crate) fn mark_transport_stopped(&self) {
        self.state.lock().transport_stopped = true;
        self.changed.notify_waiters();
    }

    /// Cleanup RPC orchestration waits for actual socket retirement without a detached watch allocation.
    pub(crate) async fn wait_transport_stopped(&self) {
        loop {
            let changed = self.changed.notified();
            if self.state.lock().transport_stopped {
                return;
            }
            changed.await;
        }
    }

    /// Observe Connected only while the original transport is live and no terminal close is accepted.
    pub(crate) async fn wait_connected(&self) -> bool {
        loop {
            let changed = self.changed.notified();
            {
                let state = self.state.lock();
                if state.requested.is_some() || state.phase == SessionPhase::Closed {
                    return false;
                }
                if state.phase == SessionPhase::Connected && !state.transport_stopped {
                    return true;
                }
            }
            changed.await;
        }
    }

    /// Register before observing the terminal phase, avoiding lost completion wakeups.
    pub(crate) async fn wait_closed(&self) {
        loop {
            let changed = self.changed.notified();
            if self.phase() == SessionPhase::Closed {
                return;
            }
            changed.await;
        }
    }

    /// Observe the once-published original outcome without cloning or flattening rich causes.
    fn failure(&self) -> Option<&Error> {
        self.outcome.get().and_then(|result| result.as_ref().err())
    }
}

enum CloseFailure {
    Rejected(Error),
    Completed(SharedDecoded<SessionLifecycle>),
}

/// A shutdown failure retains its actual original cause and admission through the final observer.
pub struct SessionCloseError {
    failure: CloseFailure,
}

impl SessionCloseError {
    pub(crate) fn rejected(error: Error) -> Self {
        Self {
            failure: CloseFailure::Rejected(error),
        }
    }
    pub(crate) fn completed(lifecycle: SharedDecoded<SessionLifecycle>) -> Self {
        Self {
            failure: CloseFailure::Completed(lifecycle),
        }
    }
    fn cause(&self) -> Option<&Error> {
        match &self.failure {
            CloseFailure::Rejected(error) => Some(error),
            CloseFailure::Completed(lifecycle) => lifecycle.failure(),
        }
    }
    /// Preserve the actual OPC UA status while the original rich context remains owned.
    pub fn status(&self) -> StatusCode {
        self.cause()
            .map_or(StatusCode::BadInternalError, Error::status)
    }
}
impl fmt::Debug for SessionCloseError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SessionCloseError")
            .field("cause", &self.cause())
            .finish()
    }
}
impl fmt::Display for SessionCloseError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.cause() {
            Some(cause) => fmt::Display::fmt(cause, f),
            None => f.write_str("Session shutdown completed without a retained failure"),
        }
    }
}
impl StdError for SessionCloseError {
    fn source(&self) -> Option<&(dyn StdError + 'static)> {
        self.cause().map(|cause| cause as &(dyn StdError + 'static))
    }
}

/// Dropping the guard requests the same bounded terminal shutdown without a detached async task.
#[must_use = "Keep this guard alive until the managed session should close"]
pub struct SessionDropGuard {
    pub(crate) lifecycle: SharedDecoded<SessionLifecycle>,
    pub(crate) timeout: Duration,
}
impl Drop for SessionDropGuard {
    fn drop(&mut self) {
        if let Err(error) = self.lifecycle.request_close(self.timeout, true) {
            // Invalid shutdown timing must fail closed; the loop must retire transport before finish.
            let mut state = self.lifecycle.state.lock();
            state.requested.get_or_insert(CloseRequest {
                deadline: Instant::now(),
                delete_subscriptions: true,
            });
            if state.phase != SessionPhase::Closed {
                state.phase = SessionPhase::Closing;
            }
            drop(state);
            // Publish complete intent before waking the original loop.
            self.lifecycle.stop.cancel();
            self.lifecycle.changed.notify_waiters();
            tracing::error!(status = %error.status(), "Invalid original session shutdown timing");
        }
    }
}

#[cfg(test)]
mod transport_progress_tests {
    use super::*;
    use futures::FutureExt;

    /// Terminal intent, stopped socket and final owner retirement are three distinct real observations.
    #[tokio::test]
    async fn close_intent_does_not_publish_io_or_final_owner_completion() -> EncodingResult<()> {
        let budget = {
            let root = ByteBudget::control_bytes().expect("test root layout");
            ByteBudget::try_new(root.checked_add(65536).expect("test quota total"))
                .expect("test budget admission")
        };
        let lifecycle = SessionLifecycle::new(&budget)?;
        assert!(lifecycle.start_loop()?);
        lifecycle.transition(SessionPhase::Connecting)?;
        lifecycle.transition(SessionPhase::Connected)?;
        assert!(lifecycle.wait_connected().await);
        lifecycle.request_close(Duration::from_secs(1), true)?;
        assert!(!lifecycle.wait_connected().await);
        assert!(lifecycle.wait_transport_stopped().now_or_never().is_none());
        assert!(lifecycle.wait_closed().now_or_never().is_none());
        lifecycle.mark_transport_stopped();
        lifecycle.wait_transport_stopped().await;
        assert_eq!(lifecycle.phase(), SessionPhase::Closing);
        assert!(
            lifecycle.wait_closed().now_or_never().is_none(),
            "I/O stop must not prematurely refund/complete still-owned state"
        );
        lifecycle.finish(Ok(()));
        lifecycle.wait_closed().await;
        assert_eq!(lifecycle.phase(), SessionPhase::Closed);
        drop(lifecycle);
        assert_eq!(
            budget.used_bytes(),
            ByteBudget::control_bytes().expect("root layout")
        );
        Ok(())
    }
}
