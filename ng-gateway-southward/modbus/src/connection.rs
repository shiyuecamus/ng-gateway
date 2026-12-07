//! One bounded, attempt-scoped TCP connection or RTU bus over the external native ADU stack.

use arc_swap::ArcSwapOption;
use ng_gateway_sdk::{
    cancellation::Cancellation,
    error::{DriverError, DriverResult},
    southward::transport::stream::MeteredStream,
    supervision::protocol::ReconnectHandle,
};

use std::{
    fmt::{Debug, Formatter, Result as FmtResult},
    io::{Error as IoError, ErrorKind as StdErrorKind, Result as StdResult},
    pin::Pin,
    sync::{
        atomic::{AtomicUsize, Ordering},
        Arc,
    },
    task::{ready, Context, Poll},
    time::{Duration, Instant},
};
use tokio::{
    io::{AsyncRead, AsyncWrite, ReadBuf},
    sync::{Mutex, MutexGuard, OwnedSemaphorePermit, Semaphore},
    time::{self, interval, Interval, MissedTickBehavior},
};
use tokio_modbus::client::{rtu, tcp, Context as NativeContext};
use tokio_serial::{SerialPort, SerialStream};
use tokio_util::sync::CancellationToken;

struct Authority {
    deadline: Instant,
    cancel: Cancellation,
}
struct Fence {
    authority: ArcSwapOption<Authority>,
    owner: CancellationToken,
    written: AtomicUsize,
    received: AtomicUsize,
    maximum_response: usize,
}
impl Fence {
    fn admit(&self) -> StdResult<()> {
        if self.owner.is_cancelled() {
            return Err(IoError::new(
                StdErrorKind::Interrupted,
                "Modbus attempt ended",
            ));
        }
        let authority = self.authority.load();
        let authority = authority.as_ref().ok_or_else(|| {
            IoError::new(
                StdErrorKind::PermissionDenied,
                "Modbus I/O has no current authority",
            )
        })?;
        if authority.cancel.is_cancelled() {
            return Err(IoError::new(
                StdErrorKind::Interrupted,
                "Modbus operation cancelled",
            ));
        }
        if Instant::now() >= authority.deadline {
            return Err(IoError::new(
                StdErrorKind::TimedOut,
                "Modbus original deadline expired",
            ));
        }
        Ok(())
    }
}

struct Guarded<T> {
    inner: T,
    fence: Arc<Fence>,
}
impl<T> Debug for Guarded<T> {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> FmtResult {
        formatter
            .debug_struct("ModbusAuthorizedTransport")
            .finish_non_exhaustive()
    }
}
impl<T: AsyncRead + Unpin> AsyncRead for Guarded<T> {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buffer: &mut ReadBuf<'_>,
    ) -> Poll<StdResult<()>> {
        if let Err(error) = self.fence.admit() {
            return Poll::Ready(Err(error));
        }
        let remaining = self
            .fence
            .maximum_response
            .saturating_sub(self.fence.received.load(Ordering::Relaxed));
        if remaining == 0 {
            return Poll::Ready(Err(IoError::new(
                StdErrorKind::InvalidData,
                "Modbus response exceeds native ADU capacity",
            )));
        }
        let length = remaining.min(buffer.remaining());
        let (result, received) = {
            let mut bounded = ReadBuf::new(buffer.initialize_unfilled_to(length));
            let result = Pin::new(&mut self.inner).poll_read(cx, &mut bounded);
            (result, bounded.filled().len())
        };
        if matches!(result, Poll::Ready(Ok(()))) {
            self.fence.received.fetch_add(received, Ordering::Relaxed);
            if let Err(error) = self.fence.admit() {
                return Poll::Ready(Err(error));
            }
            buffer.advance(received);
        }
        result
    }
}
impl<T: AsyncWrite + Unpin> AsyncWrite for Guarded<T> {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bytes: &[u8],
    ) -> Poll<StdResult<usize>> {
        if let Err(error) = self.fence.admit() {
            return Poll::Ready(Err(error));
        }
        let result = Pin::new(&mut self.inner).poll_write(cx, bytes);
        if let Poll::Ready(Ok(count)) = result {
            self.fence.written.fetch_add(count, Ordering::Relaxed);
        }
        result
    }
    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<StdResult<()>> {
        if let Err(error) = self.fence.admit() {
            return Poll::Ready(Err(error));
        }
        Pin::new(&mut self.inner).poll_flush(cx)
    }
    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<StdResult<()>> {
        Pin::new(&mut self.inner).poll_shutdown(cx)
    }
}

/// RTU checks the kernel transmit queue without blocking in the serial stream's drain.
struct RtuTransport {
    stream: MeteredStream<SerialStream>,
    drain_poll: Interval,
}

impl RtuTransport {
    fn new(stream: MeteredStream<SerialStream>) -> Self {
        let mut drain_poll = interval(Duration::from_millis(1));
        drain_poll.set_missed_tick_behavior(MissedTickBehavior::Delay);
        Self { stream, drain_poll }
    }
}

impl AsyncRead for RtuTransport {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buffer: &mut ReadBuf<'_>,
    ) -> Poll<StdResult<()>> {
        Pin::new(&mut self.stream).poll_read(cx, buffer)
    }
}

impl AsyncWrite for RtuTransport {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bytes: &[u8],
    ) -> Poll<StdResult<usize>> {
        Pin::new(&mut self.stream).poll_write(cx, bytes)
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<StdResult<()>> {
        // The surrounding Guarded transport rechecks the original deadline on every poll.
        // An empty output queue is not service acceptance; the same lease still awaits the reply.
        loop {
            if self
                .stream
                .inner_mut()
                .bytes_to_write()
                .map_err(IoError::from)?
                == 0
            {
                return Poll::Ready(Ok(()));
            }
            ready!(self.drain_poll.poll_tick(cx));
        }
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<StdResult<()>> {
        self.poll_flush(cx)
    }
}

struct Slot {
    native: Option<NativeContext>,
    quiet_until: Option<Instant>,
}

/// Exactly one native ADU owner; queued work is count bounded and has its original deadline.
pub(crate) struct Connection {
    slot: Mutex<Slot>,
    pending: Arc<Semaphore>,
    pending_bytes: Arc<Semaphore>,
    fence: Arc<Fence>,
    gap: Duration,
    reconnect: Option<ReconnectHandle>,
    rtu: bool,
}
impl Connection {
    /// Transfer an actual stream into the native TCP stack, initially without send authority.
    pub fn tcp<T: AsyncRead + AsyncWrite + Send + Unpin + 'static>(
        stream: T,
        owner: CancellationToken,
        pending: usize,
        pending_bytes: usize,
        reconnect: Option<ReconnectHandle>,
    ) -> Self {
        Self::new(
            stream,
            owner,
            pending,
            pending_bytes,
            reconnect,
            Duration::ZERO,
            false,
        )
    }
    /// Transfer an actual serial stream into the native RTU stack with an explicit t3.5 gap.
    pub fn rtu(
        stream: MeteredStream<SerialStream>,
        owner: CancellationToken,
        pending: usize,
        pending_bytes: usize,
        reconnect: Option<ReconnectHandle>,
        gap: Duration,
    ) -> Self {
        Self::new(
            RtuTransport::new(stream),
            owner,
            pending,
            pending_bytes,
            reconnect,
            gap,
            true,
        )
    }
    fn new<T: AsyncRead + AsyncWrite + Send + Unpin + 'static>(
        stream: T,
        owner: CancellationToken,
        pending: usize,
        pending_bytes: usize,
        reconnect: Option<ReconnectHandle>,
        gap: Duration,
        is_rtu: bool,
    ) -> Self {
        let fence = Arc::new(Fence {
            authority: ArcSwapOption::empty(),
            owner,
            written: AtomicUsize::new(0),
            received: AtomicUsize::new(0),
            maximum_response: if is_rtu { 256 } else { 260 },
        });
        let stream = Guarded {
            inner: stream,
            fence: Arc::clone(&fence),
        };
        let native = if is_rtu {
            rtu::attach(stream)
        } else {
            tcp::attach(stream)
        };
        Self {
            slot: Mutex::new(Slot {
                native: Some(native),
                quiet_until: if is_rtu {
                    Instant::now().checked_add(gap)
                } else {
                    None
                },
            }),
            pending: Arc::new(Semaphore::new(pending)),
            pending_bytes: Arc::new(Semaphore::new(pending_bytes)),
            fence,
            gap,
            reconnect,
            rtu: is_rtu,
        }
    }
    /// Owner cancellation also wakes callers waiting for a peer response.
    pub fn cancellation(&self) -> &CancellationToken {
        &self.fence.owner
    }
    /// Exact native frame length including the transport-specific ADU envelope.
    pub fn response_length(&self, pdu: usize) -> usize {
        pdu + if self.rtu { 3 } else { 7 }
    }
    /// Reject a broadcast or reserved RTU address before any native work starts.
    pub fn validate_unit(&self, unit: u8) -> DriverResult<()> {
        if unit == 0 || (self.rtu && unit > 247) {
            Err(DriverError::ConfigurationError(
                "Modbus requires a nonbroadcast unit within its transport address space".into(),
            ))
        } else {
            Ok(())
        }
    }
    /// Bound active plus waiting callers before they allocate complete native value buffers.
    pub async fn acquire(
        &self,
        deadline: Instant,
        cancel: impl Into<Cancellation>,
        bytes: usize,
    ) -> DriverResult<Lease<'_>> {
        let cancel: Cancellation = cancel.into();
        admit(deadline, &cancel, &self.fence.owner)?;
        let permit = Arc::clone(&self.pending).try_acquire_owned().map_err(|_| {
            DriverError::ResourceExhausted {
                resource: "Modbus active and waiting operations".into(),
            }
        })?;
        let bytes = u32::try_from(bytes)
            .ok()
            .filter(|count| *count > 0)
            .ok_or_else(|| DriverError::ResourceExhausted {
                resource: "Modbus pending native bytes".into(),
            })?;
        let bytes_permit = Arc::clone(&self.pending_bytes)
            .try_acquire_many_owned(bytes)
            .map_err(|_| DriverError::ResourceExhausted {
                resource: "Modbus pending native bytes".into(),
            })?;
        let mut slot = tokio::select! {
            biased;
            _ = self.fence.owner.cancelled() => return Err(DriverError::ServiceUnavailable),
            _ = cancel.cancelled() => return Err(DriverError::ServiceUnavailable),
            _ = time::sleep_until(deadline.into()) => return Err(DriverError::Timeout(Duration::ZERO)),
            slot = self.slot.lock() => slot,
        };
        admit(deadline, &cancel, &self.fence.owner)?;
        let native = slot.native.take().ok_or(DriverError::ServiceUnavailable)?;
        Ok(Lease {
            connection: self,
            slot,
            native: Some(native),
            started: false,
            _permit: permit,
            _bytes_permit: bytes_permit,
        })
    }
    /// Cancel every caller and wait until the actual in-flight context/stream has been destroyed.
    pub async fn close(&self) {
        self.fence.owner.cancel();
        self.pending.close();
        self.pending_bytes.close();
        drop(self.slot.lock().await.native.take());
        self.fence.authority.store(None);
    }
    #[cfg(test)]
    pub async fn available(&self) -> bool {
        self.slot.lock().await.native.is_some()
    }
}

/// A logical operation owns the native context until complete validation or synchronous retirement.
pub(crate) struct Lease<'a> {
    connection: &'a Connection,
    slot: MutexGuard<'a, Slot>,
    native: Option<NativeContext>,
    started: bool,
    _permit: OwnedSemaphorePermit,
    _bytes_permit: OwnedSemaphorePermit,
}
impl Lease<'_> {
    /// The entire quiet wait and actual write/flush/read use one original capability.
    pub async fn authorize(
        &mut self,
        deadline: Instant,
        cancel: impl Into<Cancellation>,
    ) -> DriverResult<()> {
        let cancel: Cancellation = cancel.into();
        admit(deadline, &cancel, &self.connection.fence.owner)?;
        if let Some(quiet) = self.slot.quiet_until {
            tokio::select! {
                biased;
                _ = self.connection.fence.owner.cancelled() => return Err(DriverError::ServiceUnavailable),
                _ = cancel.cancelled() => return Err(DriverError::ServiceUnavailable),
                _ = time::sleep_until(deadline.into()) => return Err(DriverError::Timeout(Duration::ZERO)),
                _ = time::sleep_until(quiet.into()) => {},
            }
        }
        admit(deadline, &cancel, &self.connection.fence.owner)?;
        self.started = true;
        self.connection.fence.written.store(0, Ordering::Relaxed);
        self.connection.fence.received.store(0, Ordering::Relaxed);
        self.connection
            .fence
            .authority
            .store(Some(Arc::new(Authority {
                deadline,
                cancel: cancel.clone(),
            })));
        Ok(())
    }
    /// Borrow the external native stack only while this exclusive logical lease exists.
    pub fn native(&mut self) -> DriverResult<&mut NativeContext> {
        self.native.as_mut().ok_or(DriverError::ServiceUnavailable)
    }
    /// Actual accepted transport bytes, independent of buffering or durable dispatch admission.
    pub fn written(&self) -> usize {
        self.connection.fence.written.load(Ordering::Relaxed)
    }
    /// Qualify the complete native response length; upstream typed helpers only debug-assert echoes.
    pub fn response_completed(&mut self, pdu_bytes: usize) -> DriverResult<()> {
        let expected = self.connection.response_length(pdu_bytes);
        if self.connection.fence.received.load(Ordering::Relaxed) != expected {
            return Err(DriverError::CodecError(
                "Modbus original response has trailing or missing ADU bytes".into(),
            ));
        }
        self.connection.fence.authority.store(None);
        self.started = false;
        // Only serial RTU needs a silent interval. A ready/expired Tokio timer
        // can still suspend until the next tick, so TCP must not arm one.
        self.slot.quiet_until = if self.connection.rtu {
            Instant::now().checked_add(self.connection.gap)
        } else {
            None
        };
        Ok(())
    }
    /// Return the fully qualified context to the same attempt; owner cancellation never renews it.
    pub fn complete(mut self) {
        self.connection.fence.authority.store(None);
        if !self.connection.fence.owner.is_cancelled() {
            self.slot.native = self.native.take();
        }
    }
}
impl Drop for Lease<'_> {
    fn drop(&mut self) {
        self.connection.fence.authority.store(None);
        if self.native.is_some() && !self.started && !self.connection.fence.owner.is_cancelled() {
            self.slot.native = self.native.take();
        } else if self.native.is_some() {
            // Destroy native buffered requests before releasing the mutex or waking queued work.
            drop(self.native.take());
            self.connection.fence.owner.cancel();
            if let Some(reconnect) = &self.connection.reconnect {
                let _ = reconnect.try_request_reconnect("Modbus native transaction retired");
            }
        }
    }
}

fn admit(deadline: Instant, cancel: &Cancellation, owner: &CancellationToken) -> DriverResult<()> {
    if cancel.is_cancelled() || owner.is_cancelled() {
        return Err(DriverError::ServiceUnavailable);
    }
    if Instant::now() >= deadline {
        return Err(DriverError::Timeout(Duration::ZERO));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        error::Error as StdError,
        io::{Error as IoError, Result as StdResult},
        sync::Mutex as SyncMutex,
        thread,
    };
    use tokio::io as tokio_io;
    use tokio_modbus::{client::Client, Request};

    struct ReadyPartial {
        bytes: Arc<SyncMutex<Vec<u8>>>,
        revoke: Option<CancellationToken>,
        delay: bool,
    }
    impl AsyncRead for ReadyPartial {
        fn poll_read(
            self: Pin<&mut Self>,
            _: &mut Context<'_>,
            _: &mut ReadBuf<'_>,
        ) -> Poll<StdResult<()>> {
            Poll::Pending
        }
    }
    impl AsyncWrite for ReadyPartial {
        fn poll_write(
            self: Pin<&mut Self>,
            _: &mut Context<'_>,
            bytes: &[u8],
        ) -> Poll<StdResult<usize>> {
            if bytes.is_empty() {
                return Poll::Ready(Ok(0));
            }
            match self.bytes.lock() {
                Ok(mut sent) => sent.push(bytes[0]),
                Err(error) => return Poll::Ready(Err(IoError::other(error.to_string()))),
            }
            if self.delay {
                thread::sleep(Duration::from_millis(40));
            }
            if let Some(revoke) = &self.revoke {
                revoke.cancel();
            }
            Poll::Ready(Ok(1))
        }
        fn poll_flush(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<StdResult<()>> {
            Poll::Ready(Ok(()))
        }
        fn poll_shutdown(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<StdResult<()>> {
            Poll::Ready(Ok(()))
        }
    }

    #[tokio::test]
    async fn actual_native_ready_partial_send_cannot_renew_deadline_or_caller_owner_authority(
    ) -> Result<(), Box<dyn StdError>> {
        for mode in 0..3 {
            let bytes = Arc::new(SyncMutex::new(Vec::new()));
            let owner = CancellationToken::new();
            let cancel = CancellationToken::new();
            let revoke = match mode {
                1 => Some(cancel.clone()),
                2 => Some(owner.clone()),
                _ => None,
            };
            let connection = Connection::tcp(
                ReadyPartial {
                    bytes: Arc::clone(&bytes),
                    revoke,
                    delay: mode == 0,
                },
                owner,
                2,
                4096,
                None,
            );
            let deadline = Instant::now() + Duration::from_millis(if mode == 0 { 20 } else { 500 });
            let mut lease = connection.acquire(deadline, &cancel, 260).await?;
            lease.authorize(deadline, &cancel).await?;
            // Framed::send performs several Ready writes in one poll. An outer timer
            // cannot preempt them; the actual next transport poll must reject authority.
            assert!(lease
                .native()?
                .call(Request::WriteSingleRegister(0, 123))
                .await
                .is_err());
            assert_eq!(lease.written(), 1);
            drop(lease);
            assert_eq!(
                bytes
                    .lock()
                    .map_err(|error| IoError::other(error.to_string()))?
                    .len(),
                1
            );
            assert!(!connection.available().await);
        }
        Ok(())
    }

    #[tokio::test]
    async fn completed_tcp_adu_does_not_arm_serial_quiet_time() -> Result<(), Box<dyn StdError>> {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio_modbus::Response;

        let (stream, mut peer) = tokio_io::duplex(64);
        let connection = Connection::tcp(stream, CancellationToken::new(), 2, 4096, None);
        let peer_task = tokio::spawn(async move {
            for address in [0u16, 1] {
                let mut request = [0u8; 12];
                peer.read_exact(&mut request).await?;
                assert_eq!(&request[7..], &[3, 0, address as u8, 0, 1]);
                let reply = [request[0], request[1], 0, 0, 0, 5, request[6], 3, 2, 0, 42];
                peer.write_all(&reply).await?;
            }
            StdResult::Ok(())
        });

        let cancel = CancellationToken::new();
        let deadline = Instant::now() + Duration::from_secs(2);
        for address in [0u16, 1] {
            let mut lease = connection.acquire(deadline, &cancel, 260).await?;
            lease.authorize(deadline, &cancel).await?;
            let reply = lease
                .native()?
                .call(Request::ReadHoldingRegisters(address, 1))
                .await??;
            assert_eq!(reply, Response::ReadHoldingRegisters(vec![42]));
            lease.response_completed(4)?;
            assert!(
                lease.slot.quiet_until.is_none(),
                "TCP has no RTU inter-frame quiet time"
            );
            lease.complete();
        }
        peer_task.await??;
        Ok(())
    }

    #[tokio::test]
    async fn completed_rtu_adu_preserves_a_full_serial_quiet_time() -> DriverResult<()> {
        let (stream, _peer) = tokio_io::duplex(32);
        let gap = Duration::from_millis(15);
        let conn = Connection::new(stream, CancellationToken::new(), 2, 4096, None, gap, true);
        let cancel = CancellationToken::new();
        let deadline = Instant::now() + Duration::from_secs(1);
        let mut lease = conn.acquire(deadline, &cancel, 260).await?;
        lease.authorize(deadline, &cancel).await?;
        conn.fence
            .received
            .store(conn.response_length(4), Ordering::Relaxed);
        let before = Instant::now();
        lease.response_completed(4)?;
        assert!(lease
            .slot
            .quiet_until
            .is_some_and(|until| until >= before + gap));
        lease.complete();
        Ok(())
    }

    #[tokio::test]
    async fn bounded_queue_expiry_preserves_an_untouched_native_connection() -> DriverResult<()> {
        let (stream, _peer) = tokio_io::duplex(32);
        let connection = Connection::tcp(stream, CancellationToken::new(), 2, 4096, None);
        let cancel = CancellationToken::new();
        let first = connection
            .acquire(Instant::now() + Duration::from_secs(1), &cancel, 260)
            .await?;
        let second = connection
            .acquire(Instant::now() + Duration::from_millis(10), &cancel, 260)
            .await;
        assert!(matches!(second, Err(DriverError::Timeout(_))));
        assert!(!connection.cancellation().is_cancelled());
        drop(first);
        assert!(connection.available().await);
        let first = connection
            .acquire(Instant::now() + Duration::from_secs(1), &cancel, 260)
            .await?;
        {
            let second = connection.acquire(Instant::now() + Duration::from_secs(1), &cancel, 260);
            tokio::pin!(second);
            assert!(futures::poll!(&mut second).is_pending());
            assert!(matches!(
                connection
                    .acquire(Instant::now() + Duration::from_secs(1), &cancel, 260)
                    .await,
                Err(DriverError::ResourceExhausted { .. })
            ));
        }
        drop(first);
        connection.close().await;
        assert!(!connection.available().await);
        Ok(())
    }

    #[tokio::test]
    async fn pending_byte_capacity_rejects_before_native_ownership_and_releases_on_drop(
    ) -> DriverResult<()> {
        let (stream, _peer) = tokio_io::duplex(32);
        let connection = Connection::tcp(stream, CancellationToken::new(), 4, 512, None);
        let cancel = CancellationToken::new();
        let first = connection
            .acquire(Instant::now() + Duration::from_secs(1), &cancel, 260)
            .await?;
        assert!(
            matches!(connection.acquire(Instant::now() + Duration::from_secs(1), &cancel, 260).await,
            Err(DriverError::ResourceExhausted { resource }) if resource == "Modbus pending native bytes")
        );
        assert!(!connection.cancellation().is_cancelled());
        drop(first);
        assert!(connection.available().await);
        drop(
            connection
                .acquire(Instant::now() + Duration::from_secs(1), &cancel, 260)
                .await?,
        );
        assert!(connection.available().await);
        Ok(())
    }
}
