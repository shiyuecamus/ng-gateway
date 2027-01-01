//! Admission precedes queue commit. Only a native terminal result (or
//! cancellation before dispatch) releases an AMQ slot. A waiting job owns no
//! wire reference and cannot be replayed by the scheduler.

use super::{Error, NativeError, Result};
use std::{
    mem,
    sync::{Arc, Mutex, MutexGuard, PoisonError},
    time::Instant,
};
use tokio::sync::oneshot::{self, Sender};

/// Under contention one read must make progress after this many controls.
const CONTROL_BURST: usize = 4;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Class {
    Read,
    Control,
}

#[derive(Debug)]
struct Waiter {
    class: Class,
    deadline: Instant,
    ready: Sender<Slot>,
}

#[derive(Debug)]
struct Queue {
    free: usize,
    closed: bool,
    controls: usize,
    waiting: Vec<Waiter>,
}

/// One association. The request size is checked against the negotiated PDU
/// before admission, bounding queued bytes by PDU size times queue capacity.
#[derive(Debug)]
pub(super) struct Window {
    capacity: usize,
    state: Mutex<Queue>,
}

impl Window {
    pub(super) fn new(slots: usize, capacity: usize) -> Arc<Self> {
        Arc::new(Self {
            capacity,
            state: Mutex::new(Queue {
                free: slots,
                closed: false,
                controls: 0,
                waiting: Vec::new(),
            }),
        })
    }

    fn queue(&self) -> MutexGuard<'_, Queue> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub(super) async fn acquire(self: &Arc<Self>, class: Class, deadline: Instant) -> Result<Slot> {
        let ready = {
            let mut queue = self.queue();
            if queue.closed {
                return Err(Error::ErrAssociationUnavailableBeforeDispatch);
            }
            if queue.free > 0 {
                queue.free -= 1;
                return Ok(Slot(Some(Arc::clone(self))));
            }
            if queue.waiting.len() >= self.capacity {
                queue.waiting.retain(|w| !w.ready.is_closed());
                if queue.waiting.len() >= self.capacity {
                    return Err(Error::NotDispatched(NativeError::Capacity {
                        resource: "AMQ waiters",
                        limit: self.capacity,
                    }));
                }
            }
            let (tx, rx) = oneshot::channel();
            queue.waiting.push(Waiter {
                class,
                deadline,
                ready: tx,
            });
            rx
        };
        ready
            .await
            .map_err(|_| Error::ErrAssociationUnavailableBeforeDispatch)
    }

    /// Oldest read, or earliest control deadline with FIFO ties. Each caller
    /// checks its own absolute deadline and cancellation again before send.
    fn next(&self) -> Option<Sender<Slot>> {
        let mut queue = self.queue();
        if queue.waiting.is_empty() {
            queue.free += 1;
            queue.controls = 0;
            return None;
        }
        queue.waiting.retain(|w| !w.ready.is_closed());
        let read = queue.waiting.iter().position(|w| w.class == Class::Read);
        let control = queue
            .waiting
            .iter()
            .enumerate()
            .filter(|(_, w)| w.class == Class::Control)
            .min_by_key(|(_, w)| w.deadline)
            .map(|(index, _)| index);
        let index = match (control, read) {
            (Some(i), Some(_)) if queue.controls < CONTROL_BURST => {
                queue.controls += 1;
                i
            }
            (_, Some(i)) | (Some(i), None) => {
                queue.controls = 0;
                i
            }
            (None, None) => {
                queue.free += 1;
                queue.controls = 0;
                return None;
            }
        };
        Some(queue.waiting.remove(index).ready)
    }

    pub(super) fn close(&self) {
        let mut queue = self.queue();
        queue.closed = true;
        let waiting = mem::take(&mut queue.waiting);
        drop(queue);
        drop(waiting);
    }

    #[cfg(test)]
    pub(super) fn available(&self) -> usize {
        self.queue().free
    }
}

/// Transfers the same slot until a live waiter accepts or the window is idle.
#[derive(Debug)]
pub(super) struct Slot(Option<Arc<Window>>);

impl Drop for Slot {
    fn drop(&mut self) {
        let Some(owner) = self.0.take() else { return };
        while let Some(waiter) = owner.next() {
            match waiter.send(Slot(Some(Arc::clone(&owner)))) {
                Ok(()) => break,
                Err(mut orphan) => {
                    orphan.0.take();
                }
            }
        }
    }
}
