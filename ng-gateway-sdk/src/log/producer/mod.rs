//! Image-owned log admission and terminal evidence for its actual flush task.

use crate::ffi::abi::{NG_STATUS_OK, NG_STATUS_PLUGIN_FAILURE, NG_STATUS_SHUTDOWN_INCOMPLETE};
use std::{
    future::Future,
    io::{Error as IoError, Result as StdResult},
    pin::Pin,
    sync::{
        atomic::{AtomicBool, Ordering},
        Mutex, TryLockError,
    },
    task::{Context, Poll, Waker},
};
use tokio::{runtime::Handle, sync::Notify, task::JoinHandle};

enum Worker {
    Idle,
    Running(JoinHandle<StdResult<()>>),
    Retired(u32),
}

pub(crate) struct Producer {
    closing: AtomicBool,
    worker: Mutex<Worker>,
}

impl Producer {
    pub(crate) const fn new() -> Self {
        Self {
            closing: AtomicBool::new(false),
            worker: Mutex::new(Worker::Idle),
        }
    }

    pub(crate) fn accepting(&self) -> bool {
        !self.closing.load(Ordering::Acquire)
    }

    pub(crate) fn start(
        &self,
        runtime: &Handle,
        flush: impl Future<Output = StdResult<()>> + Send + 'static,
    ) -> StdResult<()> {
        let mut state = self
            .worker
            .lock()
            .map_err(|_| IoError::other("native log producer lock poisoned"))?;
        if !self.accepting() {
            return Err(IoError::other("native log producer is retiring"));
        }
        if matches!(*state, Worker::Idle) {
            *state = Worker::Running(runtime.spawn(flush));
        }
        Ok(())
    }

    /// No wait on an executor thread and no second deadline; only a completed join can confirm retirement.
    pub(crate) fn poll(&self, wake: &Notify, queue_empty: impl FnOnce() -> Option<bool>) -> u32 {
        self.closing.store(true, Ordering::Release);
        wake.notify_one();
        let mut worker = match self.worker.try_lock() {
            Ok(worker) => worker,
            Err(TryLockError::WouldBlock) => return NG_STATUS_SHUTDOWN_INCOMPLETE,
            Err(TryLockError::Poisoned(_)) => return NG_STATUS_PLUGIN_FAILURE,
        };
        let status = match &mut *worker {
            Worker::Idle => match queue_empty() {
                Some(true) => NG_STATUS_OK,
                Some(false) => NG_STATUS_PLUGIN_FAILURE,
                None => return NG_STATUS_SHUTDOWN_INCOMPLETE,
            },
            Worker::Running(join) => {
                match Pin::new(join).poll(&mut Context::from_waker(Waker::noop())) {
                    Poll::Pending => return NG_STATUS_SHUTDOWN_INCOMPLETE,
                    Poll::Ready(Ok(Ok(()))) => NG_STATUS_OK,
                    Poll::Ready(_) => NG_STATUS_PLUGIN_FAILURE,
                }
            }
            Worker::Retired(result) => return *result,
        };
        *worker = Worker::Retired(status);
        status
    }
}

#[cfg(test)]
#[path = "../../../tests/unit/log_producer.rs"]
mod tests;
