//! Bounded native request futures with exact owned backing and the original parent waker.

use futures_core::{Stream, TryFuture};
use ng_gateway_runtime::admission::{ByteBudget, ByteLease};
use opcua_types::{EncodingResult, Error, StatusCode};
use std::{
    alloc::Layout,
    pin::Pin,
    task::{Context, Poll},
};

/// The concrete pinned future is destroyed before its original allocation credit.
struct Request<F> {
    future: Pin<Box<F>>,
    _lease: ByteLease,
}

/// Actual fixed slots and pinned futures retain original-domain admission until destruction.
/// The collection polls a bounded number of futures with its caller's original waker;
/// it allocates no task, queue sentinel, private waker or weak-queue reference.
pub struct AdmittedRequests<F: TryFuture<Error = Error>> {
    requests: Vec<Request<F>>,
    cursor: usize,
    slots: ByteLease,
}

impl<F: TryFuture<Error = Error>> AdmittedRequests<F> {
    /// Admit fixed slot capacity before allocation; zero is an invalid hard maximum.
    pub fn new(budget: &ByteBudget, capacity: usize) -> EncodingResult<Self> {
        if capacity == 0 {
            return Err(StatusCode::BadOutOfRange.into());
        }
        let bytes = Layout::array::<Request<F>>(capacity)
            .map_err(|_| StatusCode::BadEncodingLimitsExceeded)?
            .size();
        let slots = budget
            .reserve(bytes)
            .ok_or(StatusCode::BadEncodingLimitsExceeded)?;
        let mut requests = Vec::new();
        requests
            .try_reserve_exact(capacity)
            .map_err(|_| StatusCode::BadOutOfMemory)?;
        if requests.capacity() != capacity {
            return Err(StatusCode::BadInternalError.into());
        }
        Ok(Self {
            requests,
            cursor: 0,
            slots,
        })
    }

    /// The actual outstanding future count, independent of the negotiated soft window.
    pub fn len(&self) -> usize {
        self.requests.len()
    }

    /// Whether no request future remains owned by this collection.
    pub fn is_empty(&self) -> bool {
        self.requests.is_empty()
    }

    /// Refuse count/bytes before invoking a request factory or allocating its pinned body.
    pub fn try_enqueue(&mut self, make: impl FnOnce() -> F) -> EncodingResult<()> {
        if self.requests.len() == self.requests.capacity() {
            return Err(StatusCode::BadTooManyOperations.into());
        }
        let lease = self
            .slots
            .budget()
            .reserve(Layout::new::<F>().size())
            .ok_or(StatusCode::BadEncodingLimitsExceeded)?;
        self.requests.push(Request {
            future: Box::pin(make()),
            _lease: lease,
        });
        Ok(())
    }
}

impl<F: TryFuture<Error = Error>> Stream for AdmittedRequests<F> {
    type Item = EncodingResult<F::Ok>;
    fn poll_next(self: Pin<&mut Self>, context: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        let this = self.get_mut();
        if this.requests.is_empty() {
            return Poll::Ready(None);
        }
        let capacity = this.requests.len();
        for index in (this.cursor..capacity).chain(0..this.cursor) {
            let request = &mut this.requests[index];
            // Escaped I/O wakers refer to the independently owned parent task, not collection backing.
            if let Poll::Ready(result) = request.future.as_mut().try_poll(context) {
                drop(this.requests.swap_remove(index));
                this.cursor = if this.requests.is_empty() {
                    0
                } else {
                    (index + 1) % this.requests.len()
                };
                return Poll::Ready(Some(result));
            }
        }
        Poll::Pending
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        future::{ready, Future, Ready},
        sync::{
            atomic::{AtomicBool, AtomicUsize, Ordering},
            Arc, Mutex,
        },
        task::{Wake, Waker},
    };

    struct Parent(AtomicUsize);
    impl Wake for Parent {
        fn wake(self: Arc<Self>) {
            self.0.fetch_add(1, Ordering::AcqRel);
        }
        fn wake_by_ref(self: &Arc<Self>) {
            self.0.fetch_add(1, Ordering::AcqRel);
        }
    }
    struct SavedWake {
        saved: Arc<Mutex<Option<Waker>>>,
        dropped: Arc<AtomicBool>,
    }
    impl Future for SavedWake {
        type Output = EncodingResult<()>;
        fn poll(self: Pin<&mut Self>, context: &mut Context<'_>) -> Poll<Self::Output> {
            *self.saved.lock().expect("fixture waker lock") = Some(context.waker().clone());
            Poll::Pending
        }
    }
    impl Drop for SavedWake {
        fn drop(&mut self) {
            self.dropped.store(true, Ordering::Release);
        }
    }

    /// Original I/O wakers outlive the collection without retaining any freed collection allocation.
    #[test]
    fn native_request_set_uses_exact_parent_waker_without_retained_scheduler_metadata(
    ) -> EncodingResult<()> {
        let budget = {
            let root = ByteBudget::control_bytes().expect("test root layout");
            ByteBudget::try_new(root.checked_add(65536).expect("test quota total"))
                .expect("test budget admission")
        };
        let saved = Arc::new(Mutex::new(None));
        let dropped = Arc::new(AtomicBool::new(false));
        let parent = Arc::new(Parent(AtomicUsize::new(0)));
        let parent_waker = Waker::from(Arc::clone(&parent));
        let mut requests = AdmittedRequests::new(&budget, 2)?;
        requests.try_enqueue(|| SavedWake {
            saved: Arc::clone(&saved),
            dropped: Arc::clone(&dropped),
        })?;
        assert!(Pin::new(&mut requests)
            .poll_next(&mut Context::from_waker(&parent_waker))
            .is_pending());
        let retained = saved
            .lock()
            .expect("fixture waker lock")
            .take()
            .expect("actual parent registration");
        assert!(retained.will_wake(&parent_waker));
        drop(requests);
        assert!(dropped.load(Ordering::Acquire));
        assert_eq!(budget.used_bytes(), ByteBudget::control_bytes().expect("root layout"), "all actual set/future allocations retired; the retained waker owns only its caller task");
        retained.wake_by_ref();
        assert_eq!(parent.0.load(Ordering::Acquire), 1);
        Ok(())
    }

    /// Full quota and a full fixed window refuse the factory before it can allocate or start work.
    #[test]
    fn native_request_set_admits_before_factory_and_never_grows_slots() -> EncodingResult<()> {
        let budget = {
            let root = ByteBudget::control_bytes().expect("test root layout");
            ByteBudget::try_new(root.checked_add(65536).expect("test quota total"))
                .expect("test budget admission")
        };
        let mut requests = AdmittedRequests::<Ready<EncodingResult<()>>>::new(&budget, 1)?;
        let initial = budget.used_bytes();
        let pressure = budget
            .reserve(budget.limit() - initial)
            .ok_or(StatusCode::BadInternalError)?;
        let calls = AtomicUsize::new(0);
        assert_eq!(
            requests
                .try_enqueue(|| {
                    calls.fetch_add(1, Ordering::AcqRel);
                    ready(Ok(()))
                })
                .expect_err("full original pool")
                .status(),
            StatusCode::BadEncodingLimitsExceeded
        );
        assert_eq!(calls.load(Ordering::Acquire), 0);
        drop(pressure);
        requests.try_enqueue(|| ready(Ok(())))?;
        assert_eq!(
            requests
                .try_enqueue(|| {
                    calls.fetch_add(1, Ordering::AcqRel);
                    ready(Ok(()))
                })
                .expect_err("full fixed window")
                .status(),
            StatusCode::BadTooManyOperations
        );
        assert_eq!(calls.load(Ordering::Acquire), 0);
        drop(requests);
        assert_eq!(
            budget.used_bytes(),
            ByteBudget::control_bytes().expect("root layout")
        );
        Ok(())
    }
}
