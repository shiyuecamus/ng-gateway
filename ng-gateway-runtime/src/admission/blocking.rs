//! Admitted native callback storage and two-phase result delivery.
//!
//! Actual typed data may stage before the host observes its native join. The
//! receiver waits on the host completion channel first, so neither data staging
//! nor a rejected callback drop can publish before original execution retirement.

use super::{ByteBudget, ByteLease};
use crate::allocation::Buffer;
use oneshot::{Receiver, Sender};
use std::{
    alloc::Layout,
    future::Future,
    io::{Error as IoError, ErrorKind as StdErrorKind, Result as StdResult},
    mem,
    pin::Pin,
    task::{ready, Context, Poll},
};
use tokio::sync::oneshot;

/// Callback and host completion have distinct actual owners and drop in that order.
pub struct BlockingWork {
    job: BlockingJob,
    completion: BlockingCompletion,
}

/// Concrete callback storage retires before its original physical allocation credit.
pub struct BlockingJob {
    job: Box<dyn Job>,
    _credit: ByteLease,
}

/// Actual callback storage and its execution authority have one native owner.
///
/// Declaration order retires callback captures before the retained stage on
/// submission refusal. Running work returns that stage only after the callback
/// and its storage have been destroyed, including during unwinding.
pub struct WorkOwner<R> {
    job: BlockingJob,
    retained: R,
}

impl<R> WorkOwner<R> {
    /// Move the already admitted callback and original execution guard together.
    pub fn new(job: BlockingJob, retained: R) -> Self {
        Self { job, retained }
    }

    /// Borrow the original authority for pre-submission checks without releasing its stage.
    pub fn retained(&self) -> &R {
        &self.retained
    }

    /// Execute once and transfer the retained guard to the actual native result.
    pub fn run(self) -> R {
        let Self { job, retained } = self;
        job.run();
        retained
    }
}

/// Only the real host join/refusal owner publishes this channel.
#[must_use = "finish the host execution stage before publishing the native result"]
pub struct BlockingCompletion {
    sender: Sender<StdResult<()>>,
}

/// The sole receiver preserves the host publication barrier before reading data.
pub struct BlockingResult<T> {
    data: Option<Receiver<Buffer<Option<StdResult<T>>>>>,
    completion: Receiver<StdResult<()>>,
    host_completed: bool,
    finished: bool,
}

/// Erasure preserves the actual concrete callback allocation and its destructor.
trait Job: Send {
    /// Execute at most once while the real host owns its native task.
    fn run(&mut self, cancel_if_unobserved: bool);
}

/// The concrete callback and its preallocated result slot retain their own original storage.
struct ConcreteJob<F, T> {
    work: Option<F>,
    data: Buffer<Option<StdResult<T>>>,
    sender: Option<Sender<Buffer<Option<StdResult<T>>>>>,
}

impl BlockingWork {
    /// Admit and fallibly allocate callback/data/publication storage before `make`.
    pub fn new<F, T>(
        budget: &ByteBudget,
        make: impl FnOnce() -> F,
    ) -> StdResult<(Self, BlockingResult<T>)>
    where
        F: FnOnce() -> StdResult<T> + Send + 'static,
        T: Send + 'static,
    {
        let bytes = Layout::new::<[ConcreteJob<F, T>; 1]>().size();
        let credit = budget.reserve(bytes).ok_or(StdErrorKind::OutOfMemory)?;
        // A one-element boxed array allows safe fallible concrete allocation
        // and trait erasure without unsafe code or an infallible Box::new.
        let mut storage = Vec::new();
        storage
            .try_reserve_exact(1)
            .map_err(|_| StdErrorKind::OutOfMemory)?;
        if storage.capacity() != 1 {
            return Err(StdErrorKind::OutOfMemory.into());
        }
        let result_slot = Buffer::try_new(budget, 1, |_| None)?;
        let (sender, data) = oneshot::channel();
        let (publication, completion) = oneshot::channel();
        storage.push(ConcreteJob {
            work: Some(make()),
            data: result_slot,
            sender: Some(sender),
        });
        let job: Box<[ConcreteJob<F, T>; 1]> = storage
            .into_boxed_slice()
            .try_into()
            .map_err(|_| StdErrorKind::InvalidData)?;
        Ok((
            Self {
                job: BlockingJob {
                    job,
                    _credit: credit,
                },
                completion: BlockingCompletion {
                    sender: publication,
                },
            },
            BlockingResult {
                data: Some(data),
                completion,
                host_completed: false,
                finished: false,
            },
        ))
    }

    /// Equal numeric limits never grant transfer into a foreign admission domain.
    pub fn is_admitted_by(&self, budget: &ByteBudget) -> bool {
        self.job._credit.is_admitted_by(budget)
    }
}

impl From<BlockingWork> for (BlockingJob, BlockingCompletion) {
    /// The host keeps publication while the actual callback moves to its task.
    fn from(work: BlockingWork) -> Self {
        (work.job, work.completion)
    }
}

impl BlockingJob {
    /// Retire captures, typed sender and callback allocation before returning,
    /// including unwinding; result backing owns its separate actual receipt.
    pub fn run(mut self) {
        self.job.run(true);
    }

    /// Execute accepted work even when its result observer has left.
    /// The caller must retain and await the actual native join before publishing completion.
    /// Panics propagate to that native join without changing their error category.
    pub fn run_to_completion(mut self) {
        self.job.run(false);
    }
}

impl<F, T> Job for [ConcreteJob<F, T>; 1]
where
    F: FnOnce() -> StdResult<T> + Send + 'static,
    T: Send + 'static,
{
    fn run(&mut self, cancel_if_unobserved: bool) {
        let job = &mut self[0];
        let Some(sender) = job.sender.take() else {
            return;
        };
        if cancel_if_unobserved && sender.is_closed() {
            return;
        }
        let Some(slot) = job.data.first_mut() else {
            return;
        };
        let Some(work) = job.work.take() else {
            return;
        };
        *slot = Some(work());
        // Failed delivery destroys actual data before Buffer returns its original credit.
        drop(sender.send(mem::take(&mut job.data)));
    }
}

impl BlockingCompletion {
    /// Publish only after the real host releases native execution eligibility.
    pub fn finish(self) {
        drop(self.sender.send(Ok(())));
    }

    /// Return exact backend refusal after callback retirement and stage release.
    pub fn reject(self, error: IoError) {
        drop(self.sender.send(Err(error)));
    }
}

impl<T> Future for BlockingResult<T> {
    type Output = StdResult<T>;

    fn poll(self: Pin<&mut Self>, context: &mut Context<'_>) -> Poll<Self::Output> {
        let this = self.get_mut();
        if this.finished {
            return Poll::Ready(Err(StdErrorKind::ConnectionAborted.into()));
        }
        if !this.host_completed {
            let failure = match ready!(Pin::new(&mut this.completion).poll(context)) {
                Ok(Ok(())) => None,
                Ok(Err(error)) => Some(error),
                Err(_) => Some(StdErrorKind::ConnectionAborted.into()),
            };
            if let Some(error) = failure {
                this.finished = true;
                // Retire any staged value before delivering host failure.
                drop(this.data.take());
                return Poll::Ready(Err(error));
            }
            this.host_completed = true;
        }
        let Some(data) = this.data.as_mut() else {
            this.finished = true;
            return Poll::Ready(Err(StdErrorKind::ConnectionAborted.into()));
        };
        let result = ready!(Pin::new(data).poll(context));
        this.finished = true;
        drop(this.data.take());
        Poll::Ready(match result {
            Ok(mut slot) => slot
                .first_mut()
                .and_then(Option::take)
                .unwrap_or_else(|| Err(StdErrorKind::ConnectionAborted.into())),
            Err(_) => Err(StdErrorKind::ConnectionAborted.into()),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        cell::Cell,
        io::{ErrorKind as StdErrorKind, Result as StdResult},
        mem, panic as std_panic,
        sync::{
            atomic::{AtomicBool, AtomicUsize, Ordering},
            Arc,
        },
        task::Waker,
        thread,
    };

    /// Cancellation policy must not turn accepted initialization into skipped work.
    #[test]
    fn accepted_work_runs_after_observer_departure_and_retires_original_result() -> StdResult<()> {
        struct ResultData {
            payload: [u8; 2048],
            original: ByteBudget,
            dropped: Arc<AtomicBool>,
        }
        impl Drop for ResultData {
            fn drop(&mut self) {
                assert_eq!(self.payload[0], 19);
                assert!(self.original.used_bytes() >= mem::size_of::<Self>());
                self.dropped.store(true, Ordering::Release);
            }
        }
        for run_after_departure in [false, true] {
            let original = ByteBudget::try_new(ByteBudget::control_bytes()? + 16384)?;
            let baseline = original.used_bytes();
            let called = Arc::new(AtomicBool::new(false));
            let dropped = Arc::new(AtomicBool::new(false));
            let callback_called = Arc::clone(&called);
            let result_dropped = Arc::clone(&dropped);
            let result_original = original.clone();
            let (work, result) = BlockingWork::new(&original, move || {
                move || {
                    callback_called.store(true, Ordering::Release);
                    Ok(ResultData {
                        payload: [19; 2048],
                        original: result_original,
                        dropped: result_dropped,
                    })
                }
            })?;
            let (job, completed): (BlockingJob, BlockingCompletion) = work.into();
            drop(result);
            if run_after_departure {
                job.run_to_completion();
            } else {
                job.run();
            }
            completed.finish();
            assert_eq!(called.load(Ordering::Acquire), run_after_departure);
            assert_eq!(dropped.load(Ordering::Acquire), run_after_departure);
            assert_eq!(original.used_bytes(), baseline);
        }
        Ok(())
    }

    /// Input destruction must precede execution eligibility release on every exit path.
    struct OrderedInput(Arc<AtomicUsize>);
    impl Drop for OrderedInput {
        fn drop(&mut self) {
            assert_eq!(self.0.swap(1, Ordering::AcqRel), 0);
        }
    }

    /// The same stage remains held through callback capture retirement and native result transfer.
    struct OrderedStage(Arc<AtomicUsize>);
    impl Drop for OrderedStage {
        fn drop(&mut self) {
            assert_eq!(self.0.swap(2, Ordering::AcqRel), 1);
        }
    }

    #[test]
    fn actual_work_owner_retires_callback_before_stage_on_refusal_completion_and_panic(
    ) -> StdResult<()> {
        for mode in 0..3 {
            let root = ByteBudget::control_bytes()?;
            let budget = ByteBudget::try_new(root + 65536)?;
            let order = Arc::new(AtomicUsize::new(0));
            let input = OrderedInput(Arc::clone(&order));
            let (work, mut result) = BlockingWork::new(&budget, move || {
                move || {
                    let _input = input;
                    assert_ne!(mode, 2, "controlled callback panic");
                    Ok(31_u64)
                }
            })?;
            let (job, completed): (BlockingJob, BlockingCompletion) = work.into();
            let owner = WorkOwner::new(job, OrderedStage(Arc::clone(&order)));
            let mut context = Context::from_waker(Waker::noop());
            if mode == 0 {
                drop(owner);
                assert_eq!(order.load(Ordering::Acquire), 2);
                completed.reject(StdErrorKind::WouldBlock.into());
                assert!(
                    matches!(Pin::new(&mut result).poll(&mut context), Poll::Ready(Err(error)) if error.kind() == StdErrorKind::WouldBlock)
                );
            } else if mode == 1 {
                let stage = owner.run();
                assert_eq!(order.load(Ordering::Acquire), 1);
                assert!(Pin::new(&mut result).poll(&mut context).is_pending());
                drop(stage);
                completed.finish();
                assert!(matches!(
                    Pin::new(&mut result).poll(&mut context),
                    Poll::Ready(Ok(31))
                ));
            } else {
                assert!(
                    std_panic::catch_unwind(std_panic::AssertUnwindSafe(|| owner.run())).is_err()
                );
                assert_eq!(order.load(Ordering::Acquire), 2);
                completed.reject(StdErrorKind::Other.into());
                assert!(
                    matches!(Pin::new(&mut result).poll(&mut context), Poll::Ready(Err(error)) if error.kind() == StdErrorKind::Other)
                );
            }
            drop(result);
            assert_eq!(order.load(Ordering::Acquire), 2);
            assert_eq!(budget.used_bytes(), root);
        }
        Ok(())
    }

    /// Refusal precedes factory invocation and the same byte domain admits the healthy retry.
    #[test]
    fn work_refusal_precedes_factory_and_original_domain_recovers() -> StdResult<()> {
        let budget = {
            let root = ByteBudget::control_bytes().expect("test root layout");
            ByteBudget::try_new(root.checked_add(4096).expect("test quota total"))
                .expect("test budget admission")
        };
        let full = budget
            .reserve(budget.limit() - budget.used_bytes())
            .ok_or(StdErrorKind::OutOfMemory)?;
        let called = Cell::new(false);
        let rejected = BlockingWork::new(&budget, || {
            called.set(true);
            || Ok(17_u64)
        });
        assert!(matches!(rejected, Err(error) if error.kind() == StdErrorKind::OutOfMemory));
        assert!(!called.get());
        drop(full);
        let (work, mut result) = BlockingWork::new(&budget, || || Ok(17_u64))?;
        assert!(work.is_admitted_by(&budget));
        assert!(!work
            .is_admitted_by(&ByteBudget::try_new(budget.limit()).expect("test budget admission")));
        let (job, completed): (BlockingJob, BlockingCompletion) = work.into();
        job.run();
        completed.finish();
        let mut context = Context::from_waker(Waker::noop());
        assert!(matches!(
            Pin::new(&mut result).poll(&mut context),
            Poll::Ready(Ok(17))
        ));
        assert_eq!(
            budget.used_bytes(),
            ByteBudget::control_bytes().expect("root layout")
        );
        drop(result);
        assert_eq!(
            budget.used_bytes(),
            ByteBudget::control_bytes().expect("root layout")
        );
        Ok(())
    }

    /// A large inline result must be admitted even when callback backing alone fits.
    #[test]
    fn inline_result_slot_refuses_before_factory_and_recovers_in_original_domain() -> StdResult<()>
    {
        let root = ByteBudget::control_bytes()?;
        let budget = ByteBudget::try_new(root + 4096)?;
        let called = Cell::new(false);
        let rejected = BlockingWork::new(&budget, || {
            called.set(true);
            || Ok([7_u8; 8192])
        });
        assert!(matches!(rejected, Err(error) if error.kind()==StdErrorKind::OutOfMemory));
        assert!(!called.get());
        assert_eq!(budget.used_bytes(), root);
        let (work, mut result) = BlockingWork::new(&budget, || || Ok([3_u8; 256]))?;
        let (job, completion): (BlockingJob, BlockingCompletion) = work.into();
        job.run();
        let mut context = Context::from_waker(Waker::noop());
        assert!(Pin::new(&mut result).poll(&mut context).is_pending());
        assert!(budget.used_bytes() >= root + mem::size_of::<Option<StdResult<[u8; 256]>>>());
        completion.finish();
        assert!(
            matches!(Pin::new(&mut result).poll(&mut context), Poll::Ready(Ok(value)) if value==[3;256])
        );
        assert_eq!(budget.used_bytes(), root);
        Ok(())
    }

    /// A receiver leaving a queued task does not release its callback storage or execute it.
    #[test]
    fn abandoned_queued_callback_keeps_credit_until_actual_retirement() -> StdResult<()> {
        let budget = {
            let root = ByteBudget::control_bytes().expect("test root layout");
            ByteBudget::try_new(root.checked_add(4096).expect("test quota total"))
                .expect("test budget admission")
        };
        let ran = Arc::new(AtomicBool::new(false));
        let observed = Arc::clone(&ran);
        let (work, result) = BlockingWork::new(&budget, move || {
            move || {
                observed.store(true, Ordering::Release);
                Ok(())
            }
        })?;
        drop(result);
        assert!(budget.used_bytes() > ByteBudget::control_bytes().expect("root layout"));
        let (job, completed): (BlockingJob, BlockingCompletion) = work.into();
        job.run();
        completed.finish();
        assert!(!ran.load(Ordering::Acquire));
        assert_eq!(
            budget.used_bytes(),
            ByteBudget::control_bytes().expect("root layout")
        );
        Ok(())
    }

    /// A result cannot escape before the original host publishes its retired execution stage.
    #[test]
    fn retired_callback_waits_for_host_stage_publication_and_dropped_completion_fails_closed(
    ) -> StdResult<()> {
        let budget = {
            let root = ByteBudget::control_bytes().expect("test root layout");
            ByteBudget::try_new(root.checked_add(4096).expect("test quota total"))
                .expect("test budget admission")
        };
        let (work, mut result) = BlockingWork::new(&budget, || || Ok(29_u64))?;
        let (job, completed): (BlockingJob, BlockingCompletion) = work.into();
        job.run();
        let mut context = Context::from_waker(Waker::noop());
        assert!(Pin::new(&mut result).poll(&mut context).is_pending());
        completed.finish();
        assert!(matches!(
            Pin::new(&mut result).poll(&mut context),
            Poll::Ready(Ok(29))
        ));
        drop(result);
        assert_eq!(
            budget.used_bytes(),
            ByteBudget::control_bytes().expect("root layout")
        );
        let (work, mut result) = BlockingWork::new(&budget, || || Ok(31_u64))?;
        let (job, completed): (BlockingJob, BlockingCompletion) = work.into();
        job.run();
        drop(completed);
        assert!(
            matches!(Pin::new(&mut result).poll(&mut context), Poll::Ready(Err(error)) if error.kind() == StdErrorKind::ConnectionAborted)
        );
        drop(result);
        assert_eq!(
            budget.used_bytes(),
            ByteBudget::control_bytes().expect("root layout")
        );
        Ok(())
    }

    /// An actual inline result records original credit while its real storage is destroyed.
    struct ResultOwner {
        bytes: [u8; 128],
        budget: ByteBudget,
        dropped: Arc<AtomicUsize>,
        live: Arc<AtomicUsize>,
    }
    impl Drop for ResultOwner {
        fn drop(&mut self) {
            assert_eq!(self.bytes[0], 7);
            self.live.store(self.budget.used_bytes(), Ordering::Release);
            self.dropped.fetch_add(1, Ordering::AcqRel);
        }
    }

    /// Uncollected results retain actual result/control storage through their last owner.
    #[test]
    fn uncollected_native_result_drops_before_its_original_layout_credit() -> StdResult<()> {
        let budget = {
            let root = ByteBudget::control_bytes().expect("test root layout");
            ByteBudget::try_new(root.checked_add(4096).expect("test quota total"))
                .expect("test budget admission")
        };
        let dropped = Arc::new(AtomicUsize::new(0));
        let live = Arc::new(AtomicUsize::new(0));
        let result_budget = budget.clone();
        let result_dropped = Arc::clone(&dropped);
        let result_live = Arc::clone(&live);
        let (work, result) = BlockingWork::new(&budget, move || {
            move || {
                Ok(ResultOwner {
                    bytes: [7; 128],
                    budget: result_budget,
                    dropped: result_dropped,
                    live: result_live,
                })
            }
        })?;
        let (job, completed): (BlockingJob, BlockingCompletion) = work.into();
        job.run();
        completed.finish();
        assert!(budget.used_bytes() >= 128 + ByteBudget::control_bytes().expect("root layout"));
        assert_eq!(dropped.load(Ordering::Acquire), 0);
        drop(result);
        assert_eq!(dropped.load(Ordering::Acquire), 1);
        assert!(live.load(Ordering::Acquire) >= 128);
        assert_eq!(
            budget.used_bytes(),
            ByteBudget::control_bytes().expect("root layout")
        );
        Ok(())
    }

    /// A real worker panic closes its receiver and does not strand original storage credit.
    #[test]
    fn worker_panic_closes_the_result_and_retires_actual_callback_storage() -> StdResult<()> {
        let budget = {
            let root = ByteBudget::control_bytes().expect("test root layout");
            ByteBudget::try_new(root.checked_add(4096).expect("test quota total"))
                .expect("test budget admission")
        };
        let (work, mut result) = BlockingWork::new(&budget, || {
            || -> StdResult<()> { panic!("native work fixture panic") }
        })?;
        let mut context = Context::from_waker(Waker::noop());
        assert!(Pin::new(&mut result).poll(&mut context).is_pending());
        assert!(thread::spawn(move || {
            let (job, completed): (BlockingJob, BlockingCompletion) = work.into();
            job.run();
            completed.finish();
        })
        .join()
        .is_err());
        assert!(
            matches!(Pin::new(&mut result).poll(&mut context), Poll::Ready(Err(error)) if error.kind() == StdErrorKind::ConnectionAborted)
        );
        drop(result);
        assert_eq!(
            budget.used_bytes(),
            ByteBudget::control_bytes().expect("root layout")
        );
        Ok(())
    }

    #[test]
    fn refused_backend_retires_callback_before_exact_error_publication() -> StdResult<()> {
        let original = {
            let root = ByteBudget::control_bytes().expect("test root layout");
            ByteBudget::try_new(root.checked_add(4096).expect("test quota total"))
                .expect("test budget admission")
        };
        let called = Arc::new(AtomicBool::new(false));
        let call = Arc::clone(&called);
        let (work, mut result) = BlockingWork::new(&original, move || {
            move || {
                call.store(true, Ordering::Release);
                Ok(7usize)
            }
        })?;
        let (job, completed): (BlockingJob, BlockingCompletion) = work.into();
        drop(job);
        let mut context = Context::from_waker(Waker::noop());
        assert!(Pin::new(&mut result).poll(&mut context).is_pending());
        completed.reject(StdErrorKind::OutOfMemory.into());
        assert!(matches!(Pin::new(&mut result).poll(&mut context),
            Poll::Ready(Err(error)) if error.kind() == StdErrorKind::OutOfMemory));
        assert!(!called.load(Ordering::Acquire));
        drop(result);
        assert_eq!(
            original.used_bytes(),
            ByteBudget::control_bytes().expect("root layout")
        );
        Ok(())
    }
}
