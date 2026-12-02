//! Concrete future storage admitted before its factory and retired before its credit.

use super::{ByteBudget, ByteLease};
use fallible_collections::FallibleBox;
use std::{
    alloc::Layout,
    future::Future,
    mem::MaybeUninit,
    pin::Pin,
    task::{Context, Poll},
};

/// One actual pinned future allocation in its caller's original byte domain.
/// Scheduler task headers and retained task handles belong to their infrastructure owner.
pub struct AdmittedFuture<'a, O> {
    future: Pin<Box<dyn Future<Output = O> + Send + 'a>>,
    // Declaration order keeps the full allocation charged through Box destruction.
    _lease: ByteLease,
}

impl<'a, O: 'a> AdmittedFuture<'a, O> {
    /// Borrow the original domain which retains this actual pinned future allocation.
    pub fn allocation_budget(&self) -> &ByteBudget {
        self._lease.budget()
    }

    /// Admit and allocate the exact concrete frame before invoking its factory.
    pub fn new<F>(budget: &ByteBudget, make: impl FnOnce() -> F) -> Option<Self>
    where
        F: Future<Output = O> + Send + 'a,
    {
        let lease = budget.reserve(Layout::new::<F>().size())?;
        let storage =
            <Box<MaybeUninit<F>> as FallibleBox<_>>::try_new(MaybeUninit::uninit()).ok()?;
        let future = Box::into_pin(Box::write(storage, make()));
        Some(Self {
            future,
            _lease: lease,
        })
    }
}

impl<O> Future for AdmittedFuture<'_, O> {
    type Output = O;
    fn poll(self: Pin<&mut Self>, context: &mut Context<'_>) -> Poll<O> {
        self.get_mut().future.as_mut().poll(context)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        cell::Cell,
        future::ready,
        sync::{
            atomic::{AtomicUsize, Ordering},
            Arc,
        },
        task::Waker,
    };

    #[test]
    fn future_storage_refuses_before_factory_and_recovers_exact_original_quota() {
        let bytes = Layout::new::<std::future::Ready<[u8; 64]>>().size();
        let root = ByteBudget::control_bytes().expect("root layout");
        let budget = ByteBudget::try_new(root.checked_add(bytes).expect("test quota total"))
            .expect("test budget admission");
        let full = budget.reserve(bytes).expect("fixture quota must be exact");
        let called = Cell::new(false);
        let rejected = AdmittedFuture::new(&budget, || {
            called.set(true);
            ready([3u8; 64])
        });
        assert!(rejected.is_none());
        assert!(!called.get());
        assert_eq!(budget.used_bytes(), root + bytes);
        drop(full);
        let mut future = AdmittedFuture::new(&budget, || ready([3u8; 64]))
            .expect("released original quota must recover");
        assert_eq!(budget.used_bytes(), root + bytes);
        let mut context = Context::from_waker(Waker::noop());
        assert_eq!(
            Pin::new(&mut future).poll(&mut context),
            Poll::Ready([3u8; 64])
        );
        assert_eq!(budget.used_bytes(), root + bytes);
        drop(future);
        assert_eq!(
            budget.used_bytes(),
            ByteBudget::control_bytes().expect("root layout")
        );
    }

    struct PendingBody {
        budget: ByteBudget,
        polled_at: Arc<AtomicUsize>,
        dropped_at: Arc<AtomicUsize>,
        live_credit: Arc<AtomicUsize>,
    }
    impl Future for PendingBody {
        type Output = ();
        fn poll(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<()> {
            self.polled_at.store(
                std::ptr::from_ref(self.as_ref().get_ref()) as usize,
                Ordering::Release,
            );
            Poll::Pending
        }
    }
    impl Drop for PendingBody {
        fn drop(&mut self) {
            self.dropped_at
                .store(std::ptr::from_ref(self) as usize, Ordering::Release);
            self.live_credit
                .store(self.budget.used_bytes(), Ordering::Release);
        }
    }

    #[test]
    fn pending_future_cancellation_destroys_actual_pinned_body_before_credit() {
        let budget = {
            let root = ByteBudget::control_bytes().expect("test root layout");
            ByteBudget::try_new(root.checked_add(65536).expect("test quota total"))
                .expect("test budget admission")
        };
        let polled = Arc::new(AtomicUsize::new(0));
        let dropped = Arc::new(AtomicUsize::new(0));
        let credit = Arc::new(AtomicUsize::new(0));
        let mut future = AdmittedFuture::new(&budget, || PendingBody {
            budget: budget.clone(),
            polled_at: Arc::clone(&polled),
            dropped_at: Arc::clone(&dropped),
            live_credit: Arc::clone(&credit),
        })
        .expect("fixture budget must admit its actual future");
        let bytes = budget.used_bytes();
        let mut context = Context::from_waker(Waker::noop());
        assert!(Pin::new(&mut future).poll(&mut context).is_pending());
        assert_ne!(polled.load(Ordering::Acquire), 0);
        drop(future);
        assert_eq!(
            dropped.load(Ordering::Acquire),
            polled.load(Ordering::Acquire)
        );
        assert_eq!(credit.load(Ordering::Acquire), bytes);
        assert_eq!(
            budget.used_bytes(),
            ByteBudget::control_bytes().expect("root layout")
        );
    }
    /// A borrowed provider frame records its actual pinned address and credit at cancellation.
    struct BorrowedMetadataBody<'a> {
        /// Original byte domain without a replacement pool.
        budget: &'a ByteBudget,
        /// Real borrowed request storage retained by this frame.
        bytes: &'a mut [u8; 128],
        /// Address observed by the actual poll.
        polled_at: &'a AtomicUsize,
        /// Address observed by the actual body destructor.
        retired_at: &'a AtomicUsize,
        /// Original credit still live during physical body retirement.
        live_credit: &'a AtomicUsize,
    }

    impl Future for BorrowedMetadataBody<'_> {
        type Output = ();

        /// Poll the actual concrete body without an auxiliary task or replacement allocation.
        fn poll(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<()> {
            let this = self.get_mut();
            this.polled_at
                .store(std::ptr::from_ref(this) as usize, Ordering::Release);
            this.bytes[0] = 0xa5;
            Poll::Pending
        }
    }

    impl Drop for BorrowedMetadataBody<'_> {
        /// Record the real body retirement while its physical Box remains charged.
        fn drop(&mut self) {
            self.retired_at
                .store(std::ptr::from_ref(self) as usize, Ordering::Release);
            self.live_credit
                .store(self.budget.used_bytes(), Ordering::Release);
            self.bytes[1] = 0x5a;
        }
    }

    /// Borrowed native work refuses before its factory and keeps its actual pinned body until Drop.
    #[test]
    fn borrowed_future_factory_refusal_and_pinned_body_retirement_keep_original_credit() {
        let size = Layout::new::<BorrowedMetadataBody<'_>>().size();
        let root = ByteBudget::control_bytes().expect("root layout");
        let budget = ByteBudget::try_new(root.checked_add(size).expect("test quota total"))
            .expect("test budget admission");
        let mut bytes = [0_u8; 128];
        let polled_at = AtomicUsize::new(0);
        let retired_at = AtomicUsize::new(0);
        let live_credit = AtomicUsize::new(0);
        let called = Cell::new(false);
        let full = budget
            .reserve(size)
            .expect("fixture fills the exact original body layout");
        let original_budget = &budget;
        let original_bytes = &mut bytes;
        let polled_observer = &polled_at;
        let retired_observer = &retired_at;
        let credit_observer = &live_credit;
        let factory_observer = &called;
        let refused = AdmittedFuture::new(&budget, move || {
            factory_observer.set(true);
            BorrowedMetadataBody {
                budget: original_budget,
                bytes: original_bytes,
                polled_at: polled_observer,
                retired_at: retired_observer,
                live_credit: credit_observer,
            }
        });
        assert!(refused.is_none());
        assert!(!called.get());
        drop(refused);
        assert_eq!(retired_at.load(Ordering::Acquire), 0);
        drop(full);
        let original_bytes = &mut bytes;
        let mut future = AdmittedFuture::new(&budget, move || BorrowedMetadataBody {
            budget: original_budget,
            bytes: original_bytes,
            polled_at: polled_observer,
            retired_at: retired_observer,
            live_credit: credit_observer,
        })
        .expect("the released original domain admits a borrowed native frame");
        let mut context = Context::from_waker(Waker::noop());
        assert!(Pin::new(&mut future).poll(&mut context).is_pending());
        assert_ne!(polled_at.load(Ordering::Acquire), 0);
        assert_eq!(budget.used_bytes(), root + size);
        drop(future);
        assert_eq!(
            retired_at.load(Ordering::Acquire),
            polled_at.load(Ordering::Acquire)
        );
        assert_eq!(live_credit.load(Ordering::Acquire), root + size);
        assert_eq!(bytes[0], 0xa5);
        assert_eq!(bytes[1], 0x5a);
        assert_eq!(
            budget.used_bytes(),
            ByteBudget::control_bytes().expect("root layout")
        );
    }
}
