//! One host log receiver owns synchronous admission, its FIFO and its actual worker.

use super::queue::Queue;
use ng_gateway_runtime::admission::ByteBudget;
use std::{
    io::Result as StdResult,
    iter, mem,
    num::NonZeroUsize,
    sync::{
        atomic::{AtomicU64, AtomicUsize, Ordering},
        Arc, Mutex, MutexGuard, OnceLock,
    },
};
use tokio::{
    runtime::Handle,
    sync::{Mutex as AsyncMutex, Notify},
    task::{self as tokio_task, JoinError, JoinHandle},
};
use tracing::Instrument;

const INGEST_BATCH_SIZE: usize = 1024;

struct State<T> {
    queue: Queue<T>,
    closed: bool,
    in_flight: usize,
}

pub(super) struct Ingress<T> {
    capacity: AtomicUsize,
    state: Mutex<State<T>>,
    available: Notify,
    worker: OnceLock<AsyncMutex<Option<JoinHandle<()>>>>,
    payload_refusals: AtomicU64,
    queue_refusals: AtomicU64,
}

/// Owns one synchronous call from admission through its final copy or refusal.
pub(super) struct Admission<'a, T> {
    ingress: &'a Ingress<T>,
}

impl<T> Default for Ingress<T> {
    fn default() -> Self {
        Self {
            state: Mutex::new(State {
                queue: Queue::default(),
                closed: false,
                in_flight: 0,
            }),
            available: Notify::new(),
            worker: OnceLock::new(),
            capacity: AtomicUsize::new(1),
            payload_refusals: AtomicU64::new(0),
            queue_refusals: AtomicU64::new(0),
        }
    }
}

impl<T> Ingress<T> {
    pub(super) fn set_capacity(&self, size: usize) {
        self.capacity.store(size.max(1), Ordering::Release);
    }
    pub(super) fn capacity(&self) -> NonZeroUsize {
        NonZeroUsize::new(self.capacity.load(Ordering::Acquire)).unwrap_or(NonZeroUsize::MIN)
    }

    fn state(&self) -> MutexGuard<'_, State<T>> {
        self.state.lock().unwrap_or_else(|error| error.into_inner())
    }

    /// Linearize callback admission before any payload read, allocation or enqueue.
    pub(super) fn try_enter(&self) -> Option<Admission<'_, T>> {
        let mut state = self.state();
        if state.closed {
            return None;
        }
        state.in_flight = state.in_flight.checked_add(1)?;
        Some(Admission { ingress: self })
    }

    /// Close both native callback and worker admission without waiting for either.
    pub(super) fn close(&self) {
        self.state().closed = true;
        self.available.notify_one();
    }

    /// Called by the shutdown owner after close. Dropping this waiter retains the real handle.
    ///
    /// True means this call observed a successful worker exit. An unstarted or already
    /// observed worker returns false. The shutdown owner records the first join outcome.
    pub(super) async fn join(&self) -> Result<bool, JoinError> {
        let Some(worker) = self.worker.get() else {
            return Ok(false);
        };
        let mut task = worker.lock().await;
        let Some(join) = task.as_mut() else {
            return Ok(false);
        };
        let result = join.await;
        *task = None;
        result.map(|()| true)
    }

    pub(super) fn payload_refused_total(&self) -> u64 {
        self.payload_refusals.load(Ordering::Relaxed)
    }

    pub(super) fn queue_refused_total(&self) -> u64 {
        self.queue_refusals.load(Ordering::Relaxed)
    }

    #[cfg(test)]
    pub(super) fn with_test_queue<R>(&self, inspect: impl FnOnce(&mut Queue<T>) -> R) -> R {
        inspect(&mut self.state().queue)
    }

    #[cfg(test)]
    pub(super) fn set_test_payload_refusals(&self, total: u64) {
        self.payload_refusals.store(total, Ordering::Relaxed);
    }
}

impl<T: Send + 'static> Ingress<T> {
    /// Start one entered-runtime worker and publish its handle under the same close fence.
    pub(super) fn ensure_started(
        self: &Arc<Self>,
        executor: &Handle,
        ingest: impl FnMut(T) + Send + 'static,
        startup: &'static str,
    ) -> bool {
        let state = self.state();
        if state.closed {
            return false;
        }
        // Tokio spawn does not synchronously poll the new worker under this lock.
        self.worker.get_or_init(|| {
            let owner = Arc::clone(self);
            let worker = async move {
                tracing::info!("{startup}");
                owner.run(ingest).await;
            };
            let task = executor.spawn(worker.in_current_span());
            AsyncMutex::new(Some(task))
        });
        true
    }

    async fn run(&self, mut ingest: impl FnMut(T)) {
        loop {
            let (batch, remaining) = {
                let mut state = self.state();
                if state.closed && state.in_flight == 0 && state.queue.is_empty() {
                    let retired = mem::take(&mut state.queue);
                    drop(state);
                    drop(retired);
                    return;
                }
                let batch = iter::from_fn(|| state.queue.pop_front())
                    .take(INGEST_BATCH_SIZE)
                    .collect::<Vec<_>>();
                (batch, !state.queue.is_empty())
            };
            if batch.is_empty() {
                // This single consumer can use the permit saved by a racing notify_one.
                self.available.notified().await;
                continue;
            }
            for item in batch {
                ingest(item);
            }
            if remaining {
                tokio_task::yield_now().await;
            }
        }
    }
}

impl<T> Admission<'_, T> {
    /// Count original payload preparation failures, independently of queue admission.
    pub(super) fn refuse_payload(self) {
        count_refusal(&self.ingress.payload_refusals);
    }

    /// Publish the already admitted call, even if close ran during payload preparation.
    pub(super) fn enqueue(
        self,
        original: &ByteBudget,
        limit: NonZeroUsize,
        item: T,
    ) -> StdResult<()> {
        let result = self.ingress.state().queue.enqueue(original, limit, item);
        if result.is_ok() {
            self.ingress.available.notify_one();
        } else {
            count_refusal(&self.ingress.queue_refusals);
        }
        result
    }
}

impl<T> Drop for Admission<'_, T> {
    fn drop(&mut self) {
        let mut state = self.ingress.state();
        state.in_flight -= 1;
        let closed_and_drained = state.closed && state.in_flight == 0;
        drop(state);
        if closed_and_drained {
            self.ingress.available.notify_one();
        }
    }
}

fn count_refusal(total: &AtomicU64) {
    let _ = total.try_update(Ordering::Relaxed, Ordering::Relaxed, |value| {
        value.checked_add(1)
    });
}

#[cfg(test)]
mod tests {
    use super::Ingress;
    use ng_gateway_runtime::admission::ByteBudget;
    use std::{
        future::{poll_fn, Future},
        io::{Error as IoError, ErrorKind as StdErrorKind, Result as StdResult},
        num::NonZeroUsize,
        pin::pin,
        sync::{Arc, Mutex},
        task::Poll,
        time::Duration,
    };
    use tokio::{
        runtime::{Builder, Handle, Id},
        sync::oneshot::{self, Sender},
        time,
    };

    struct Recorded {
        value: u32,
        seen: Arc<Mutex<Vec<u32>>>,
    }

    impl Recorded {
        fn ingest(self) {
            self.seen
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .push(self.value);
        }
    }

    #[tokio::test]
    async fn retires_after_admitted_copy() -> StdResult<()> {
        let original = ByteBudget::try_new(4096)?;
        let baseline = original.used_bytes();
        let owner = Arc::new(Ingress::<Recorded>::default());
        let seen = Arc::new(Mutex::new(Vec::new()));
        let limit = NonZeroUsize::new(2).ok_or(StdErrorKind::InvalidInput)?;
        let item = |value| Recorded {
            value,
            seen: Arc::clone(&seen),
        };

        assert!(owner.ensure_started(
            &Handle::current(),
            Recorded::ingest,
            "Fixture log ingress worker started"
        ));
        owner
            .try_enter()
            .ok_or(StdErrorKind::BrokenPipe)?
            .enqueue(&original, limit, item(1))?;
        let still_preparing = owner.try_enter().ok_or(StdErrorKind::BrokenPipe)?;
        owner.close();
        assert!(owner.try_enter().is_none());
        assert!(!owner.ensure_started(
            &Handle::current(),
            Recorded::ingest,
            "Fixture log ingress worker started"
        ));
        assert!(original.used_bytes() > baseline);

        // Poll and discard a real join waiter without driving the blocked operation.
        {
            let mut waiting = pin!(owner.join());
            poll_fn(|cx| {
                assert!(waiting.as_mut().poll(cx).is_pending());
                Poll::Ready(())
            })
            .await;
        }
        still_preparing.enqueue(&original, limit, item(2))?;

        let joined = time::timeout(Duration::from_secs(2), owner.join())
            .await
            .map_err(IoError::other)?
            .map_err(IoError::other)?;
        assert!(joined);
        assert!(!owner.join().await.map_err(IoError::other)?);
        assert_eq!(
            *seen
                .lock()
                .map_err(|_| IoError::other("records poisoned"))?,
            [1, 2]
        );
        assert_eq!(original.used_bytes(), baseline);
        assert_eq!(owner.payload_refused_total(), 0);
        assert_eq!(owner.queue_refused_total(), 0);
        Ok(())
    }

    #[tokio::test]
    async fn idle_waits_for_refusal() -> StdResult<()> {
        let owner = Arc::new(Ingress::<u32>::default());
        assert!(owner.ensure_started(
            &Handle::current(),
            drop,
            "Fixture log ingress worker started"
        ));
        let still_preparing = owner.try_enter().ok_or(StdErrorKind::BrokenPipe)?;
        owner.close();
        let mut waiting = pin!(owner.join());
        poll_fn(|cx| {
            assert!(waiting.as_mut().poll(cx).is_pending());
            Poll::Ready(())
        })
        .await;
        still_preparing.refuse_payload();
        assert!(time::timeout(Duration::from_secs(2), waiting)
            .await
            .map_err(IoError::other)?
            .map_err(IoError::other)?);
        assert_eq!(owner.payload_refused_total(), 1);
        assert_eq!(owner.queue_refused_total(), 0);
        Ok(())
    }

    #[tokio::test]
    async fn close_prevents_worker_start() -> StdResult<()> {
        let owner = Arc::new(Ingress::<u32>::default());
        owner.close();
        owner.close();
        assert!(owner.try_enter().is_none());
        assert!(!owner.ensure_started(
            &Handle::current(),
            drop,
            "Fixture log ingress worker started"
        ));
        assert!(!owner.join().await.map_err(IoError::other)?);
        assert!(owner.worker.get().is_none());
        Ok(())
    }

    #[test]
    fn worker_uses_original_executor() -> StdResult<()> {
        let host = Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()?;
        let request = Builder::new_current_thread().enable_all().build()?;
        let original = ByteBudget::try_new(4096)?;
        let baseline = original.used_bytes();
        let ingress = Arc::new(Ingress::<Sender<Id>>::default());
        let (send, got) = oneshot::channel();
        let receive = |send: Sender<Id>| {
            let _ = send.send(Handle::current().id());
        };
        request.block_on(async {
            assert_ne!(Handle::current().id(), host.handle().id());
            assert!(ingress.ensure_started(
                host.handle(),
                receive,
                "Fixture log ingress worker started"
            ));
        });
        drop(request);
        let limit = NonZeroUsize::new(1).ok_or(StdErrorKind::InvalidInput)?;
        ingress
            .try_enter()
            .ok_or(StdErrorKind::BrokenPipe)?
            .enqueue(&original, limit, send)?;
        ingress.close();
        host.block_on(async {
            assert!(time::timeout(Duration::from_secs(2), ingress.join())
                .await
                .map_err(IoError::other)?
                .map_err(IoError::other)?);
            assert_eq!(got.await.map_err(IoError::other)?, host.handle().id());
            Ok::<(), IoError>(())
        })?;
        assert_eq!(original.used_bytes(), baseline);
        Ok(())
    }
}
