//! The connection owns the single uncorrelated Pulsar Ping exchange.
use super::{messages, OutboundWork};
use crate::{error::ConnectionError, executor::Delay};
use futures::{channel::oneshot, future::Shared, task::AtomicWaker, Future, FutureExt};
use parking_lot::Mutex;
use std::{
    io,
    pin::Pin,
    sync::atomic::{AtomicBool, Ordering},
    task::Context,
};

#[derive(Clone, Copy)]
pub(super) enum PingOutcome {
    Pong,
    TimedOut,
}

type Response = Shared<oneshot::Receiver<PingOutcome>>;

struct Flight {
    resolver: oneshot::Sender<PingOutcome>,
    response: Response,
    deadline: Pin<Box<Delay>>,
    started: bool,
}

enum State {
    Idle,
    Pending(Flight),
    Closed,
}

pub(super) struct PingSlot {
    state: Mutex<State>,
    // Only a polling shortcut. The locked state owns every transition.
    active: AtomicBool,
    pub(super) receiver_waker: AtomicWaker,
}

impl PingSlot {
    pub(super) fn new() -> Self {
        Self {
            state: Mutex::new(State::Idle),
            active: AtomicBool::new(false),
            receiver_waker: AtomicWaker::new(),
        }
    }

    pub(super) fn submit(
        &self,
        control: &async_channel::Sender<OutboundWork>,
        delay: impl FnOnce() -> Delay,
    ) -> Result<Response, ConnectionError> {
        let mut state = self.state.lock();
        match &*state {
            State::Pending(flight) => return Ok(flight.response.clone()),
            State::Closed => return Err(ConnectionError::Disconnected),
            State::Idle => {}
        }

        let (resolver, response) = oneshot::channel();
        let response = response.shared();
        let flight = Flight {
            resolver,
            response: response.clone(),
            deadline: Box::pin(delay()),
            started: false,
        };
        // The writer takes the same lock before sending this Ping. A rejected
        // enqueue publishes no flight and cannot consume a subsequent Pong.
        control.try_send(messages::ping().into())?;
        *state = State::Pending(flight);
        self.active.store(true, Ordering::Release);
        drop(state);
        self.receiver_waker.wake();
        Ok(response)
    }

    pub(super) fn start_write(&self) -> bool {
        let mut state = self.state.lock();
        match &mut *state {
            State::Pending(flight) if !flight.started => {
                flight.started = true;
                true
            }
            _ => false,
        }
    }

    pub(super) fn pong(&self) {
        let mut state = self.state.lock();
        if matches!(&*state, State::Pending(flight) if flight.started) {
            let retired = std::mem::replace(&mut *state, State::Idle);
            self.active.store(false, Ordering::Release);
            drop(state);
            if let State::Pending(flight) = retired {
                let _ = flight.resolver.send(PingOutcome::Pong);
            }
        }
    }

    pub(super) fn poll_expired(
        &self,
        cx: &mut Context<'_>,
    ) -> Option<oneshot::Sender<PingOutcome>> {
        if !self.active.load(Ordering::Acquire) {
            return None;
        }
        let mut state = self.state.lock();
        let expired = match &mut *state {
            State::Pending(flight) => flight.deadline.as_mut().poll(cx).is_ready(),
            _ => false,
        };
        if !expired {
            return None;
        }
        // A late Pong from this connection cannot become a later probe's reply.
        let retired = std::mem::replace(&mut *state, State::Closed);
        self.active.store(false, Ordering::Release);
        drop(state);
        match retired {
            State::Pending(flight) => Some(flight.resolver),
            _ => None,
        }
    }

    pub(super) fn close(&self) {
        let mut state = self.state.lock();
        let retired = std::mem::replace(&mut *state, State::Closed);
        self.active.store(false, Ordering::Release);
        drop(state);
        drop(retired);
        drop(self.receiver_waker.take());
    }
}

pub(super) fn timeout_error() -> ConnectionError {
    ConnectionError::Io(io::Error::new(
        io::ErrorKind::TimedOut,
        "timeout waiting for the native Pulsar Pong",
    ))
}

#[cfg(all(
    test,
    any(feature = "tokio-runtime", feature = "tokio-rustls-runtime-aws-lc-rs")
))]
mod tests {
    use super::*;
    use crate::{executor::Executor, TokioExecutor};
    use std::{error::Error, time::Duration};

    #[tokio::test]
    async fn a_full_queue_and_pong_before_writer_admission_cannot_complete_a_probe(
    ) -> Result<(), Box<dyn Error>> {
        let slot = PingSlot::new();
        let (control, receiver) = async_channel::bounded(1);
        let delay = || TokioExecutor.delay(Duration::from_secs(1));
        control.try_send(messages::pong().into())?;
        assert!(matches!(
            slot.submit(&control, delay),
            Err(ConnectionError::SlowDown)
        ));
        let occupied = receiver.try_recv()?;
        assert!(occupied.frame.command.pong.is_some());

        let response = slot.submit(&control, delay)?;
        slot.pong();
        assert!(response.clone().now_or_never().is_none());
        let queued = receiver.try_recv()?;
        assert!(queued.frame.command.ping.is_some());
        assert!(slot.start_write());
        slot.pong();
        assert!(matches!(response.await, Ok(PingOutcome::Pong)));
        Ok(())
    }
}
