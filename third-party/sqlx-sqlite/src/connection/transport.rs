//! Private worker transport with allocation policy bound to the connection owner.

use futures_core::Stream;
use futures_intrusive::{
    buffer::FixedHeapBuf,
    channel::{GenericChannel, TryReceiveError, TrySendError},
};
use ng_gateway_runtime::{
    admission::{ByteBudget, ByteLease},
    allocation::Shared,
};
use std::{
    alloc::Layout,
    future::{poll_fn, Future},
    io,
    pin::pin,
    sync::atomic::{AtomicBool, AtomicU32, Ordering},
    task::{Context, Waker},
};

/// One native waiter uses this direction at a time. Async waiters use the upstream wakers.
/// A binary notification avoids sequence-counter wrap and is retained in the admitted control.
pub(crate) struct Signal {
    /// One real worker waits on this exact notification address.
    notification: AtomicU32,
    /// Host abandonment revokes work before its final synchronous native join.
    cancelled: AtomicBool,
}

impl Signal {
    fn new() -> Self {
        Self {
            notification: AtomicU32::new(1),
            cancelled: AtomicBool::new(false),
        }
    }

    /// Revoke the actual worker and wake whichever native wait currently owns this signal.
    fn cancel(&self) {
        self.cancelled.store(true, Ordering::Release);
        self.notify();
    }

    /// Read original worker revocation without inventing a separate cancellation owner.
    pub(crate) fn is_cancelled(&self) -> bool {
        self.cancelled.load(Ordering::Acquire)
    }

    pub(crate) fn notify(&self) {
        if self.notification.swap(1, Ordering::Release) == 0 {
            atomic_wait::wake_one(&self.notification);
        }
    }

    /// Cancel a native borrow or acknowledgement wait without dropping its host first.
    pub(crate) fn wait_cancellable<F: Future>(&self, future: F) -> Option<F::Output> {
        let mut future = pin!(future);
        self.wait(
            poll_fn(|context| {
                if self.is_cancelled() {
                    std::task::Poll::Ready(None)
                } else {
                    future.as_mut().poll(context).map(Some)
                }
            }),
            || {},
        )
    }

    pub(crate) fn wait<F: Future>(&self, future: F, mut after_poll: impl FnMut()) -> F::Output {
        let mut future = pin!(future);
        let mut context = Context::from_waker(Waker::noop());
        loop {
            self.notification.store(0, Ordering::Release);
            let result = future.as_mut().poll(&mut context);
            after_poll();
            if let std::task::Poll::Ready(value) = result {
                return value;
            }
            // Registration precedes waiting. A racing notification sets the bit first,
            // so wait returns immediately rather than losing the wakeup.
            atomic_wait::wait(&self.notification, 0);
        }
    }
}

pub(crate) struct AdmittedChannel<T> {
    queue: GenericChannel<spin::Mutex<()>, T, FixedHeapBuf<T>>,
    /// Original data-slot reservation remains live through queue destruction.
    /// Allocation rounding and private metadata are outside this capacity charge.
    _queue_credit: ByteLease,
    send_signal: Signal,
    receive_signal: Signal,
    /// Row senders reuse their worker's actual wait/cancellation signal.
    native_signal: Option<Shared<Signal>>,
}

impl<T> AdmittedChannel<T> {
    /// Use one original native wait address across command, row and ACK waits.
    fn send_signal(&self) -> &Signal {
        self.native_signal.as_deref().unwrap_or(&self.send_signal)
    }

    fn close(&self) {
        self.queue.close();
        self.send_signal().notify();
        self.receive_signal.notify();
    }

    async fn send_async(&self, value: T) -> Result<(), T> {
        let mut future = pin!(self.queue.send(value));
        poll_fn(|context| {
            let result = future.as_mut().poll(context);
            self.receive_signal.notify();
            result
        })
        .await
        .map_err(|error| error.0)
    }

    async fn receive(&self) -> Option<T> {
        let mut future = pin!(self.queue.receive());
        poll_fn(|context| {
            let result = future.as_mut().poll(context);
            self.send_signal().notify();
            result
        })
        .await
    }
}

type Channel<T> = Shared<AdmittedChannel<T>>;

pub(crate) enum Sender<T: Send + 'static> {
    Admitted {
        channel: Channel<T>,
        capacity: usize,
    },
    Unmanaged(flume::Sender<T>),
}

pub(crate) enum Receiver<T: Send + 'static> {
    Admitted(Channel<T>),
    Unmanaged(flume::Receiver<T>),
}

pub(crate) fn try_channel<T: Send + 'static>(
    original: Option<&ByteBudget>,
    capacity: usize,
    native_signal: Option<Shared<Signal>>,
) -> io::Result<(Sender<T>, Receiver<T>)> {
    match original {
        Some(original) => {
            let bytes = Layout::array::<T>(capacity)
                .map_err(|_| io::ErrorKind::OutOfMemory)?
                .size();
            let credit = original.reserve(bytes).ok_or(io::ErrorKind::OutOfMemory)?;
            let channel = Shared::try_new(original, move || AdmittedChannel {
                queue: GenericChannel::with_capacity(capacity),
                _queue_credit: credit,
                send_signal: Signal::new(),
                receive_signal: Signal::new(),
                native_signal,
            })?;
            let receiver = Receiver::Admitted(Shared::clone(&channel));
            Ok((Sender::Admitted { channel, capacity }, receiver))
        }
        None => {
            let (sender, receiver) = flume::bounded(capacity);
            Ok((Sender::Unmanaged(sender), Receiver::Unmanaged(receiver)))
        }
    }
}

impl<T: Send + 'static> Sender<T> {
    /// Retain the actual command control and revoke it before runtime-abandonment join.
    pub(crate) fn native_cancellation(&self) -> Option<impl Fn() + Send + 'static> {
        let channel = match self {
            Self::Admitted { channel, .. } => Shared::clone(channel),
            Self::Unmanaged(_) => return None,
        };
        Some(move || {
            channel.receive_signal.cancel();
            channel.close();
            // No new command can enter a closed queue. Discard queued controls
            // before a revoked worker returns while a native borrow is held.
            while let Ok(value) = channel.queue.try_receive() {
                drop(value);
            }
        })
    }

    pub(crate) fn receiver_signal(&self) -> Option<Shared<Signal>> {
        match self {
            Self::Admitted { channel, .. } => {
                Some(Shared::clone(channel).map(|state| &state.receive_signal))
            }
            Self::Unmanaged(_) => None,
        }
    }

    pub(crate) async fn send_async(&self, value: T) -> Result<(), T> {
        match self {
            Self::Admitted { channel, .. } => channel.send_async(value).await,
            Self::Unmanaged(sender) => sender.send_async(value).await.map_err(|error| error.0),
        }
    }

    pub(crate) fn send(&self, value: T) -> Result<(), T> {
        match self {
            Self::Admitted { channel, capacity } => {
                if channel.send_signal().is_cancelled() {
                    channel.close();
                }
                let value = if *capacity == 0 {
                    value
                } else {
                    match channel.queue.try_send(value) {
                        Ok(()) => {
                            channel.receive_signal.notify();
                            return Ok(());
                        }
                        Err(TrySendError::Closed(value)) => return Err(value),
                        Err(TrySendError::Full(value)) => value,
                    }
                };
                channel
                    .send_signal()
                    .wait(channel.queue.send(value), || {
                        if channel.send_signal().is_cancelled() {
                            channel.close();
                        }
                        channel.receive_signal.notify();
                    })
                    .map_err(|error| error.0)
            }
            Self::Unmanaged(sender) => sender.send(value).map_err(|error| error.0),
        }
    }
}

impl<T: Send + 'static> Drop for Sender<T> {
    fn drop(&mut self) {
        if let Self::Admitted { channel, .. } = self {
            channel.close();
        }
    }
}

impl<T: Send + 'static> Receiver<T> {
    pub(crate) async fn recv(&self) -> Option<T> {
        match self {
            Self::Admitted(channel) => channel.receive().await,
            Self::Unmanaged(receiver) => receiver.recv_async().await.ok(),
        }
    }

    pub(crate) fn into_stream(self) -> impl Stream<Item = T> + Send {
        futures_util::stream::unfold(self, |receiver| async move {
            receiver.recv().await.map(|value| (value, receiver))
        })
    }
}

impl<T: Send + 'static> Iterator for Receiver<T> {
    type Item = T;

    fn next(&mut self) -> Option<T> {
        match self {
            Self::Admitted(channel) => match channel.queue.try_receive() {
                Ok(value) => {
                    channel.send_signal().notify();
                    Some(value)
                }
                Err(TryReceiveError::Closed) => None,
                Err(TryReceiveError::Empty) => channel
                    .receive_signal
                    .wait(channel.queue.receive(), || channel.send_signal().notify()),
            },
            Self::Unmanaged(receiver) => receiver.recv().ok(),
        }
    }
}

impl<T: Send + 'static> Drop for Receiver<T> {
    fn drop(&mut self) {
        if let Self::Admitted(channel) = self {
            channel.close();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{try_channel, Sender, TrySendError};
    use ng_gateway_runtime::admission::ByteBudget;
    use std::{
        error::Error,
        io,
        mem::size_of,
        sync::{
            atomic::{AtomicUsize, Ordering},
            mpsc, Arc,
        },
        thread,
        time::Duration,
    };

    #[test]
    fn official_fixed_buffer_preserves_original_capacities_fifo_and_recovery(
    ) -> Result<(), Box<dyn Error>> {
        let original = ByteBudget::try_new(16 * 1024 * 1024)?;
        let baseline = original.used_bytes();
        for capacity in [1, 17, 51, 4097, 65536] {
            let (sender, mut receiver) = try_channel::<usize>(Some(&original), capacity, None)?;
            assert!(original.used_bytes() >= baseline + capacity * size_of::<usize>());
            for value in 0..capacity {
                sender.send(value).map_err(|_| "fixed queue send failed")?;
            }
            let Sender::Admitted { channel, .. } = &sender else {
                return Err("original queue owner was not retained".into());
            };
            assert!(matches!(
                channel.queue.try_send(capacity),
                Err(TrySendError::Full(value)) if value == capacity
            ));
            drop(sender);
            for expected in 0..capacity {
                assert_eq!(receiver.next(), Some(expected));
            }
            assert_eq!(receiver.next(), None);
            drop(receiver);
            assert_eq!(original.used_bytes(), baseline);
        }
        Ok(())
    }

    #[test]
    fn original_queue_quota_and_capacity_overflow_fail_without_leaking_credit(
    ) -> Result<(), Box<dyn Error>> {
        let original = ByteBudget::try_new(1024 * 1024)?;
        let baseline = original.used_bytes();
        let filled = original
            .reserve(original.limit() - baseline)
            .ok_or("quota fill failed")?;
        let full = original.used_bytes();
        for capacity in [1, usize::MAX] {
            match try_channel::<usize>(Some(&original), capacity, None) {
                Err(error) => assert_eq!(error.kind(), io::ErrorKind::OutOfMemory),
                Ok(_) => return Err("queue exceeded original capacity admission".into()),
            }
            assert_eq!(original.used_bytes(), full);
        }
        drop(filled);
        assert_eq!(original.used_bytes(), baseline);
        Ok(())
    }

    /// A queued value records its actual destruction without a second data owner.
    struct TrackedSlot(Arc<AtomicUsize>);

    impl Drop for TrackedSlot {
        fn drop(&mut self) {
            self.0.fetch_add(1, Ordering::AcqRel);
        }
    }

    #[test]
    fn native_cancellation_retains_queue_data_and_capacity_until_last_owner(
    ) -> Result<(), Box<dyn Error>> {
        let original = ByteBudget::try_new(1024 * 1024)?;
        let baseline = original.used_bytes();
        let dropped = Arc::new(AtomicUsize::new(0));
        let (sender, receiver) = try_channel(Some(&original), 2, None)?;
        for _ in 0..2 {
            sender
                .send(TrackedSlot(Arc::clone(&dropped)))
                .map_err(|_| "tracked queue send failed")?;
        }
        let cancel = sender
            .native_cancellation()
            .ok_or("native cancellation owner missing")?;
        drop(sender);
        drop(receiver);
        assert_eq!(dropped.load(Ordering::Acquire), 0);
        assert!(original.used_bytes() > baseline);
        cancel();
        assert_eq!(dropped.load(Ordering::Acquire), 2);
        assert!(original.used_bytes() > baseline);
        drop(cancel);
        assert_eq!(original.used_bytes(), baseline);
        Ok(())
    }

    #[test]
    fn receiver_departure_wakes_full_native_sender_and_preserves_rejected_value(
    ) -> Result<(), Box<dyn Error>> {
        let original = ByteBudget::try_new(1024 * 1024)?;
        let baseline = original.used_bytes();
        let (sender, receiver) = try_channel(Some(&original), 1, None)?;
        sender
            .send(1usize)
            .map_err(|_| "initial queue send failed")?;
        let (entered, entering) = mpsc::channel();
        let (completed, completing) = mpsc::channel();
        let worker = thread::spawn(move || {
            entered.send(()).map_err(io::Error::other)?;
            let result = sender.send(2);
            completed.send(()).map_err(io::Error::other)?;
            Ok::<_, io::Error>(result)
        });
        entering.recv_timeout(Duration::from_secs(1))?;
        assert!(completing.recv_timeout(Duration::from_millis(20)).is_err());
        drop(receiver);
        completing.recv_timeout(Duration::from_secs(1))?;
        let result = worker
            .join()
            .map_err(|_| "native queue sender panicked")??;
        assert_eq!(result, Err(2));
        assert_eq!(original.used_bytes(), baseline);
        Ok(())
    }

    #[test]
    fn zero_capacity_uses_original_rendezvous_and_real_native_join() -> Result<(), Box<dyn Error>> {
        let original = ByteBudget::try_new(1024 * 1024)?;
        let baseline = original.used_bytes();
        let (sender, mut receiver) = try_channel(Some(&original), 0, None)?;
        let (entered, entering) = mpsc::channel();
        let worker = thread::spawn(move || {
            entered.send(()).map_err(io::Error::other)?;
            sender
                .send(73usize)
                .map_err(|_| io::Error::from(io::ErrorKind::BrokenPipe))
        });
        entering.recv_timeout(Duration::from_secs(1))?;
        assert_eq!(receiver.next(), Some(73));
        worker
            .join()
            .map_err(|_| "native rendezvous sender panicked")??;
        assert_eq!(receiver.next(), None);
        drop(receiver);
        assert_eq!(original.used_bytes(), baseline);
        Ok(())
    }
}
