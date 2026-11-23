//! One preallocated, admitted native request queue with a single transport receiver.

use super::Lane;
use crate::transport::OutgoingMessage;
use futures::task::AtomicWaker;
use ng_gateway_runtime::admission::ByteBudget;
use opcua_types::{
    admission::{shared::SharedDecoded, DecodeScope},
    StatusCode,
};
use parking_lot::Mutex;
use std::{
    alloc::Layout,
    collections::VecDeque,
    sync::atomic::{AtomicBool, AtomicUsize, Ordering},
    task::{Context, Poll},
};

struct Queued {
    items: VecDeque<OutgoingMessage>,
}

/// Private shared owner; public handles cannot create a weak allocation observer.
pub(super) struct Queue {
    queued: Mutex<Queued>,
    capacity: usize,
    closed: AtomicBool,
    limits: [usize; 3],
    active: [AtomicUsize; 3],
    senders: AtomicUsize,
    readable: AtomicWaker,
}

impl Queue {
    /// Admit the full bounded queue backing before allocating its slots.
    pub(super) fn new(
        limits: [usize; 3],
        budget: &ByteBudget,
    ) -> Result<SharedDecoded<Self>, StatusCode> {
        let capacity = limits
            .iter()
            .try_fold(0usize, |n, next| n.checked_add(*next))
            .ok_or(StatusCode::BadOutOfRange)?;
        let scope = DecodeScope::new(budget);
        SharedDecoded::build(scope, |scope| {
            scope.reserve_layout(
                Layout::array::<OutgoingMessage>(capacity)
                    .map_err(|_| StatusCode::BadEncodingLimitsExceeded)?,
            )?;
            let mut items = VecDeque::new();
            items
                .try_reserve_exact(capacity)
                .map_err(|_| StatusCode::BadOutOfMemory)?;
            if items.capacity() != capacity {
                return Err(StatusCode::BadInternalError.into());
            }
            Ok(Self {
                queued: Mutex::new(Queued { items }),
                closed: AtomicBool::new(false),
                capacity,
                limits,
                active: std::array::from_fn(|_| AtomicUsize::new(0)),
                senders: AtomicUsize::new(1),
                readable: AtomicWaker::new(),
            })
        })
        .map_err(|error| error.status())
    }

    #[cfg(test)]
    pub(super) fn active_count(&self, lane: Lane) -> usize {
        self.active[lane as usize].load(Ordering::Acquire)
    }

    /// Retain one live sender capability without allocating another queue.
    pub(super) fn retain_sender(&self) {
        self.senders.fetch_add(1, Ordering::Relaxed);
    }

    /// Wake the sole receiver when the last sender capability retires.
    pub(super) fn retire_sender(&self) {
        if self.senders.fetch_sub(1, Ordering::AcqRel) == 1 {
            self.readable.wake();
        }
    }

    /// Acquire only the selected finite lane, rejecting closed associations.
    pub(super) fn acquire(&self, lane: Lane) -> Result<(), StatusCode> {
        if self.closed.load(Ordering::Acquire) {
            return Err(StatusCode::BadConnectionClosed);
        }
        let index = lane as usize;
        self.active[index]
            .try_update(Ordering::AcqRel, Ordering::Acquire, |value| {
                value
                    .checked_add(1)
                    .filter(|next| *next <= self.limits[index])
            })
            .map(|_| ())
            .map_err(|_| StatusCode::BadTcpNotEnoughResources)
    }

    /// Return a lane only after the final private request owner exits.
    pub(super) fn release(&self, lane: Lane) {
        self.active[lane as usize].fetch_sub(1, Ordering::AcqRel);
    }

    /// This path never waits or grows the queue; payload destruction occurs after unlocking.
    pub(super) fn enqueue(&self, message: OutgoingMessage) -> Result<(), StatusCode> {
        let mut queued = self.queued.lock();
        if self.closed.load(Ordering::Acquire) {
            drop(queued);
            return Err(StatusCode::BadConnectionClosed);
        }
        if queued.items.len() == self.capacity {
            drop(queued);
            return Err(StatusCode::BadTcpNotEnoughResources);
        }
        if let Err(status) = message.admission.inner.claim_queue(self) {
            drop(queued);
            return Err(status);
        }
        queued.items.push_back(message);
        drop(queued);
        self.readable.wake();
        Ok(())
    }

    /// Register before inspecting state so publication/last-sender retirement cannot be lost.
    pub(super) fn poll_recv(&self, context: &mut Context<'_>) -> Poll<Option<OutgoingMessage>> {
        match self.try_recv() {
            Ok(message) => return Poll::Ready(Some(message)),
            Err(super::ReceiveError::Closed) => return Poll::Ready(None),
            Err(super::ReceiveError::Empty) => {}
        }
        self.readable.register(context.waker());
        match self.try_recv() {
            Ok(message) => Poll::Ready(Some(message)),
            Err(super::ReceiveError::Closed) => Poll::Ready(None),
            Err(super::ReceiveError::Empty) => Poll::Pending,
        }
    }

    /// Remove one handoff without waiting or growing storage.
    pub(super) fn try_recv(&self) -> Result<OutgoingMessage, super::ReceiveError> {
        let mut queued = self.queued.lock();
        if let Some(message) = queued.items.pop_front() {
            return Ok(message);
        }
        if self.closed.load(Ordering::Acquire) || self.senders.load(Ordering::Acquire) == 0 {
            Err(super::ReceiveError::Closed)
        } else {
            Err(super::ReceiveError::Empty)
        }
    }

    /// Serialize the close fence with publication and wake the receiver.
    pub(super) fn close(&self) {
        // Serialize close with publication so a dropped receiver cannot miss a late insertion.
        let queued = self.queued.lock();
        self.closed.store(true, Ordering::Release);
        drop(queued);
        self.readable.wake();
    }

    /// Break queued request backreferences without dropping payloads under the queue lock.
    pub(super) fn discard(&self) {
        self.close();
        let remaining = self.queued.lock().items.len();
        for _ in 0..remaining {
            // Keep the backing allocation reserved, but destroy each handoff after unlocking.
            let message = self.queued.lock().items.pop_front();
            drop(message);
        }
    }

    #[cfg(test)]
    /// Observe actual buffered handoffs for the lifecycle regression harness.
    pub(super) fn len(&self) -> usize {
        self.queued.lock().items.len()
    }
}

#[cfg(test)]
impl Drop for Queue {
    fn drop(&mut self) {
        retirement_tests::observe(std::ptr::from_ref(self) as usize);
    }
}

#[cfg(test)]
mod retirement_tests {
    use super::*;
    use std::cell::Cell;

    thread_local! {
        static RETIRED: Cell<usize> = const { Cell::new(0) };
    }
    pub(super) fn observe(address: usize) {
        let _ = RETIRED.try_with(|value| value.set(address));
    }
    #[test]
    fn native_queue_retires_actual_shared_block_before_payload_and_credit() -> Result<(), StatusCode>
    {
        let budget = {
            let root = ByteBudget::control_bytes().expect("test root layout");
            ByteBudget::try_new(root.checked_add(65536).expect("test quota total"))
                .expect("test budget admission")
        };
        let queue = Queue::new([1, 1, 2], &budget)?;
        let published = std::ptr::from_ref::<Queue>(&queue) as usize;
        let bytes = budget.used_bytes();
        RETIRED.with(|value| value.set(0));
        assert!(bytes > ByteBudget::control_bytes().expect("root layout"));
        drop(queue);
        let retired = RETIRED.with(Cell::get);
        assert_ne!(retired, 0);
        assert_ne!(
            published, retired,
            "Queue layout credit returned before its actual shared block retired"
        );
        assert_eq!(
            budget.used_bytes(),
            ByteBudget::control_bytes().expect("root layout")
        );
        Ok(())
    }
}
