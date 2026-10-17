//! Immutable original request authority retained through native queues and actual I/O polls.

use std::{
    io,
    sync::{
        atomic::{AtomicUsize, Ordering},
        Arc,
    },
    time::Instant,
};
use tokio_util::sync::CancellationToken;

#[derive(Clone)]
pub(crate) struct RequestLifetime {
    deadline: tokio::time::Instant,
    cancellation: CancellationToken,
    written: Arc<AtomicUsize>,
}
impl RequestLifetime {
    pub(crate) fn new(deadline: Instant, parent: CancellationToken) -> Self {
        Self {
            deadline: deadline.into(),
            cancellation: parent.child_token(),
            written: Arc::new(AtomicUsize::new(0)),
        }
    }
    pub(crate) fn deadline(&self) -> tokio::time::Instant {
        self.deadline
    }
    pub(crate) fn cancellation(&self) -> &CancellationToken {
        &self.cancellation
    }
    pub(crate) fn admit(&self) -> io::Result<()> {
        if self.cancellation.is_cancelled() {
            return Err(io::Error::new(
                io::ErrorKind::Interrupted,
                "original native request cancelled",
            ));
        }
        if tokio::time::Instant::now() >= self.deadline {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "original native request expired",
            ));
        }
        Ok(())
    }
    pub(crate) fn record_write(&self, count: usize) {
        self.written.fetch_add(count, Ordering::Relaxed);
    }
    pub(crate) fn was_written(&self) -> bool {
        self.written.load(Ordering::Relaxed) != 0
    }
    pub(crate) fn waiter(&self) -> RequestWaiter {
        RequestWaiter {
            cancellation: self.cancellation.clone(),
            completed: false,
        }
    }
}

pub(crate) struct RequestWaiter {
    cancellation: CancellationToken,
    completed: bool,
}
impl RequestWaiter {
    pub(crate) fn complete(&mut self) {
        self.completed = true;
    }
}
impl Drop for RequestWaiter {
    fn drop(&mut self) {
        if !self.completed {
            self.cancellation.cancel();
        }
    }
}
