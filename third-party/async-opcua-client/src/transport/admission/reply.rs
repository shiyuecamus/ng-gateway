//! Admitted request lifetime and an inline single-observer reply slot.

use super::{queue::Queue, Lane, ReceiveError, RequestAdmission, RequestResponse};
use futures::task::AtomicWaker;
use ng_gateway_runtime::admission::ByteBudget;
use opcua_core::ResponseMessage;
use opcua_types::{
    admission::{shared::SharedDecoded, DecodeScope, Decoded},
    Error, StatusCode,
};
use parking_lot::Mutex;
use std::{
    future::{poll_fn, Future},
    pin::Pin,
    sync::atomic::{AtomicBool, Ordering},
    task::{Context, Poll},
};

struct ReplySlot {
    created: bool,
    publisher_live: bool,
    result: Option<Result<Decoded<ResponseMessage>, Error>>,
}

/// The reply slot and its payload retire before the original lane permit.
pub(super) struct AdmissionData {
    observer_live: AtomicBool,
    enqueued: AtomicBool,
    slot: Mutex<ReplySlot>,
    ready: AtomicWaker,
    abandoned: AtomicWaker,
    // Last payload field: the actual result slot retires before a lane can be reused.
    permit: LanePermit,
}

impl AdmissionData {
    /// Bind one admitted operation to exactly one handoff in its original queue.
    pub(super) fn claim_queue(&self, queue: &Queue) -> Result<(), StatusCode> {
        if !std::ptr::eq(self.permit.queue.as_ref(), queue) {
            return Err(StatusCode::BadInvalidArgument);
        }
        self.enqueued
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .map(|_| ())
            .map_err(|_| StatusCode::BadInvalidState)
    }

    /// Bind the acquired lane permit to the shared request and reply owners.
    pub(super) fn new(
        queue: SharedDecoded<Queue>,
        lane: Lane,
        budget: &ByteBudget,
    ) -> Result<SharedDecoded<Self>, StatusCode> {
        // The caller already acquired this lane. Captured ownership also releases it on refusal.
        let permit = LanePermit { queue, lane };
        SharedDecoded::build(DecodeScope::new(budget), move |_| {
            Ok(Self {
                observer_live: AtomicBool::new(false),
                enqueued: AtomicBool::new(false),
                slot: Mutex::new(ReplySlot {
                    created: false,
                    publisher_live: false,
                    result: None,
                }),
                ready: AtomicWaker::new(),
                abandoned: AtomicWaker::new(),
                permit,
            })
        })
        .map_err(|error| error.status())
    }
}

struct LanePermit {
    queue: SharedDecoded<Queue>,
    lane: Lane,
}
impl Drop for LanePermit {
    fn drop(&mut self) {
        self.queue.release(self.lane);
    }
}

#[cfg(test)]
impl Drop for AdmissionData {
    fn drop(&mut self) {
        retirement_tests::observe(std::ptr::from_ref(self) as usize);
    }
}

/// The sole reply publisher shares the original native request admission.
#[derive(Debug)]
pub struct ReplySender {
    admission: RequestAdmission,
    finished: bool,
}

/// One observer owns native admission until it accepts the reply or abandons it.
#[derive(Debug)]
pub struct ReplyReceiver {
    admission: Option<RequestAdmission>,
}

impl ReplySender {
    /// Create exactly one observer/publisher pair inside already admitted native metadata.
    pub(crate) fn new(admission: RequestAdmission) -> Result<(Self, ReplyReceiver), StatusCode> {
        {
            let mut slot = admission.inner.slot.lock();
            if slot.created {
                return Err(StatusCode::BadInvalidState);
            }
            slot.created = true;
            admission.inner.observer_live.store(true, Ordering::Release);
            slot.publisher_live = true;
        }
        let receiver = ReplyReceiver {
            admission: Some(admission.clone()),
        };
        Ok((
            Self {
                admission,
                finished: false,
            },
            receiver,
        ))
    }

    /// Publish only for a live observer; all result destruction occurs outside the slot lock.
    pub fn complete(mut self, result: Result<Decoded<ResponseMessage>, Error>) {
        let mut pending = Some(result);
        {
            let mut slot = self.admission.inner.slot.lock();
            if slot.publisher_live {
                slot.publisher_live = false;
                if self.admission.inner.observer_live.load(Ordering::Acquire) {
                    slot.result = pending.take();
                }
            }
        }
        self.finished = true;
        drop(pending);
        self.admission.inner.ready.wake();
    }

    /// Whether the original response observer has abandoned this request.
    pub fn is_closed(&self) -> bool {
        !self.admission.inner.observer_live.load(Ordering::Acquire)
    }

    /// A blocked native writer observes cancellation without relinquishing its actual owner.
    pub async fn closed(&mut self) {
        poll_fn(|context| {
            self.admission.inner.abandoned.register(context.waker());
            if self.is_closed() {
                Poll::Ready(())
            } else {
                Poll::Pending
            }
        })
        .await
    }
}

impl Drop for ReplySender {
    fn drop(&mut self) {
        if !self.finished {
            self.admission.inner.slot.lock().publisher_live = false;
            self.admission.inner.ready.wake();
        }
    }
}

impl ReplyReceiver {
    /// Take a published reply without allocating or detaching its native lifetime.
    pub fn try_recv(&mut self) -> Result<RequestResponse, ReceiveError> {
        let admission = self.admission.as_ref().ok_or(ReceiveError::Closed)?;
        let result = {
            let mut slot = admission.inner.slot.lock();
            if let Some(result) = slot.result.take() {
                admission
                    .inner
                    .observer_live
                    .store(false, Ordering::Release);
                Ok(result)
            } else if slot.publisher_live {
                Err(ReceiveError::Empty)
            } else {
                Err(ReceiveError::Closed)
            }
        }?;
        let admission = self.admission.take().ok_or(ReceiveError::Closed)?;
        Ok(RequestResponse { result, admission })
    }
}

impl Future for ReplyReceiver {
    type Output = Result<RequestResponse, StatusCode>;
    fn poll(self: Pin<&mut Self>, context: &mut Context<'_>) -> Poll<Self::Output> {
        let this = self.get_mut();
        let Some(admission) = this.admission.as_ref() else {
            return Poll::Ready(Err(StatusCode::BadInvalidState));
        };
        admission.inner.ready.register(context.waker());
        match this.try_recv() {
            Ok(reply) => Poll::Ready(Ok(reply)),
            Err(ReceiveError::Empty) => Poll::Pending,
            Err(ReceiveError::Closed) => Poll::Ready(Err(StatusCode::BadConnectionClosed)),
        }
    }
}

impl Drop for ReplyReceiver {
    fn drop(&mut self) {
        if let Some(admission) = self.admission.take() {
            let result = {
                let mut slot = admission.inner.slot.lock();
                admission
                    .inner
                    .observer_live
                    .store(false, Ordering::Release);
                slot.result.take()
            };
            drop(result);
            admission.inner.abandoned.wake();
        }
    }
}

#[cfg(test)]
impl Drop for ReplySlot {
    fn drop(&mut self) {
        retirement_tests::observe_slot();
    }
}

#[cfg(test)]
mod retirement_tests {
    use super::*;
    use std::cell::{Cell, RefCell};

    thread_local! {
        static RETIRED: Cell<usize> = const { Cell::new(0) };
        static ACTIVE: Cell<usize> = const { Cell::new(usize::MAX) };
        static QUEUE: RefCell<Option<SharedDecoded<Queue>>> = const { RefCell::new(None) };
    }
    pub(super) fn observe(address: usize) {
        let _ = RETIRED.try_with(|value| value.set(address));
    }
    pub(super) fn observe_slot() {
        let _ = QUEUE.try_with(|queue| {
            if let Some(queue) = queue.borrow().as_ref() {
                ACTIVE.with(|value| value.set(queue.active_count(Lane::Service)));
            }
        });
    }

    #[test]
    fn native_admission_retires_actual_shared_block_before_reply_payload_and_credit(
    ) -> Result<(), StatusCode> {
        let budget = {
            let root = ByteBudget::control_bytes().expect("test root layout");
            ByteBudget::try_new(root.checked_add(65536).expect("test quota total"))
                .expect("test budget admission")
        };
        let queue = Queue::new([1, 1, 2], &budget)?;
        queue.acquire(Lane::Service)?;
        let admission = AdmissionData::new(queue.clone(), Lane::Service, &budget)?;
        let published = std::ptr::from_ref::<AdmissionData>(&admission) as usize;
        RETIRED.with(|value| value.set(0));
        drop(admission);
        let retired = RETIRED.with(Cell::get);
        assert_ne!(retired, 0);
        assert_ne!(
            published, retired,
            "Request/reply credit returned inside its original shared block"
        );
        assert_eq!(queue.active_count(Lane::Service), 0);
        drop(queue);
        assert_eq!(
            budget.used_bytes(),
            ByteBudget::control_bytes().expect("root layout")
        );
        Ok(())
    }

    #[test]
    fn native_lane_remains_active_through_actual_reply_slot_destruction() -> Result<(), StatusCode>
    {
        let budget = {
            let root = ByteBudget::control_bytes().expect("test root layout");
            ByteBudget::try_new(root.checked_add(65536).expect("test quota total"))
                .expect("test budget admission")
        };
        let queue = Queue::new([1, 1, 2], &budget)?;
        queue.acquire(Lane::Service)?;
        let admission = AdmissionData::new(queue.clone(), Lane::Service, &budget)?;
        QUEUE.with(|value| *value.borrow_mut() = Some(queue.clone()));
        ACTIVE.with(|value| value.set(usize::MAX));
        drop(admission);
        QUEUE.with(|value| *value.borrow_mut() = None);
        assert_eq!(
            ACTIVE.with(Cell::get),
            1,
            "Count permit returned before actual reply storage was destroyed"
        );
        assert_eq!(queue.active_count(Lane::Service), 0);
        drop(queue);
        assert_eq!(
            budget.used_bytes(),
            ByteBudget::control_bytes().expect("root layout")
        );
        Ok(())
    }
}
