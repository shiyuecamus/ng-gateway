//! Original operation authority carried to the actual native exchange.
use super::schema::{SchemaLimits, Work};
use crate::{
    EtherNetIpStream,
    error::{EtherNetIpError, Result},
};
use futures::future::BoxFuture;
use std::{
    fmt,
    future::Future,
    io,
    pin::Pin,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    task::{Context, Poll},
    time::{Duration, Instant},
};
use tokio::io::AsyncWrite;

/// Original caller revocation, injected without a project-specific runtime dependency.
pub trait IoAuthority: Send + Sync {
    /// Refuse revoked work before another physical I/O poll.
    fn check(&self) -> io::Result<()>;
    /// Wait on the same original authority; do not create a replacement signal.
    fn cancelled(&self) -> BoxFuture<'_, ()>;
}

/// One immutable logical-operation deadline, byte limit, and original authority.
#[derive(Clone)]
pub struct Operation {
    deadline: Instant,
    response_bytes: usize,
    authority: Arc<dyn IoAuthority>,
    metadata: Arc<Mutex<Work>>,
    writer_entered: Arc<AtomicBool>,
    control_armed: bool,
}

impl fmt::Debug for Operation {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Operation")
            .field("deadline", &self.deadline)
            .field("response_bytes", &self.response_bytes)
            .finish_non_exhaustive()
    }
}

impl Operation {
    /// Validate a complete logical-operation response limit without renewing its deadline.
    pub fn new(
        deadline: Instant,
        response_bytes: usize,
        authority: Arc<dyn IoAuthority>,
    ) -> Result<Self> {
        if !(4..=usize::from(u16::MAX)).contains(&response_bytes) {
            return Err(EtherNetIpError::Protocol(
                "Invalid operation response byte capacity".into(),
            ));
        }
        Ok(Self {
            deadline,
            response_bytes,
            authority,
            metadata: Arc::new(Mutex::new(Work::default())),
            writer_entered: Arc::new(AtomicBool::new(false)),
            control_armed: false,
        })
    }

    /// Owned shared metadata-counter layout for host preadmission of one operation.
    /// The caller separately reserves its concrete injected authority and active waiter.
    pub const fn storage_bytes() -> usize {
        std::mem::size_of::<Mutex<Work>>()
            + std::mem::size_of::<AtomicBool>()
            + 4 * std::mem::size_of::<usize>()
    }

    pub(super) fn begin_control(&mut self) {
        self.control_armed = false;
        self.writer_entered = Arc::new(AtomicBool::new(false));
    }
    pub(super) fn preflight_metadata(
        &self,
        limits: SchemaLimits,
        exchanges: usize,
        bytes: usize,
    ) -> Result<()> {
        self.check()?;
        let mut future = *self
            .metadata
            .lock()
            .map_err(|_| EtherNetIpError::Protocol("Metadata operation state poisoned".into()))?;
        future.admit(limits, exchanges, bytes, 0)
    }
    pub(super) fn response_bytes(&self) -> usize {
        self.response_bytes
    }

    pub(super) fn arm_control(&mut self) {
        self.control_armed = true;
    }
    pub(super) fn disarm_control(&mut self) {
        self.control_armed = false;
    }
    pub(super) fn control_started(&self) -> bool {
        self.writer_entered.load(Ordering::Acquire)
    }

    /// Check the original authority and absolute deadline.
    pub fn check(&self) -> Result<()> {
        self.authority.check()?;
        if Instant::now() >= self.deadline {
            return Err(EtherNetIpError::Timeout(Duration::ZERO));
        }
        Ok(())
    }

    pub(super) fn admit_metadata_model(&self, limits: SchemaLimits, bytes: usize) -> Result<()> {
        self.check()?;
        self.metadata
            .lock()
            .map_err(|_| EtherNetIpError::Protocol("Metadata operation state poisoned".into()))?
            .admit_model(limits, bytes)
    }

    pub(super) fn admit_metadata(
        &self,
        limits: SchemaLimits,
        exchanges: usize,
        bytes: usize,
        entries: usize,
    ) -> Result<()> {
        self.check()?;
        self.metadata
            .lock()
            .map_err(|_| EtherNetIpError::Protocol("Metadata operation state poisoned".into()))?
            .admit(limits, exchanges, bytes, entries)
    }

    pub(super) fn admit_response(&self, bytes: usize) -> Result<()> {
        self.check()?;
        if bytes > self.response_bytes {
            return Err(EtherNetIpError::Protocol(
                "Native response exceeds original operation byte capacity".into(),
            ));
        }
        Ok(())
    }

    pub(super) async fn run<T>(&self, exchange: impl Future<Output = Result<T>>) -> Result<T> {
        self.check()?;
        let result = tokio::select! {
            biased;
            _ = self.authority.cancelled() => Err(EtherNetIpError::Io(io::ErrorKind::Interrupted.into())),
            _ = tokio::time::sleep_until(self.deadline.into()) => Err(EtherNetIpError::Timeout(Duration::ZERO)),
            result = exchange => result,
        };
        if result.is_ok() {
            self.check()?;
        }
        result
    }

    fn check_io(&self) -> io::Result<()> {
        self.authority.check()?;
        if Instant::now() >= self.deadline {
            return Err(io::ErrorKind::TimedOut.into());
        }
        Ok(())
    }
}

pub(super) struct GuardedWrite<'a> {
    pub(super) stream: &'a mut dyn EtherNetIpStream,
    pub(super) operation: Option<&'a Operation>,
}

impl AsyncWrite for GuardedWrite<'_> {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bytes: &[u8],
    ) -> Poll<io::Result<usize>> {
        if let Some(operation) = self.operation {
            operation.check_io()?;
            if operation.control_armed {
                operation.writer_entered.store(true, Ordering::Release);
            }
        }
        Pin::new(&mut *self.stream).poll_write(cx, bytes)
    }
    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        if let Some(operation) = self.operation {
            operation.check_io()?;
        }
        Pin::new(&mut *self.stream).poll_flush(cx)
    }
    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut *self.stream).poll_shutdown(cx)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use tokio::io::{AsyncRead, ReadBuf};

    struct Authority(Arc<AtomicBool>);
    impl IoAuthority for Authority {
        fn check(&self) -> io::Result<()> {
            if self.0.load(Ordering::Acquire) {
                Err(io::ErrorKind::Interrupted.into())
            } else {
                Ok(())
            }
        }
        fn cancelled(&self) -> BoxFuture<'_, ()> {
            Box::pin(std::future::pending())
        }
    }
    #[test]
    fn cloned_operations_share_metadata_work_and_refusal_does_not_consume() -> Result<()> {
        let operation = Operation::new(
            Instant::now() + Duration::from_secs(3),
            1024,
            Arc::new(Authority(Arc::new(AtomicBool::new(false)))),
        )?;
        let limits = SchemaLimits {
            max_bytes: 8,
            max_entries: 2,
            max_exchanges: 1,
        };
        operation.admit_metadata(limits, 1, 4, 1)?;
        let clone = operation.clone();
        assert!(matches!(
            clone.admit_metadata(limits, 1, 0, 0),
            Err(EtherNetIpError::MetadataCapacity {
                resource: "exchanges",
                ..
            })
        ));
        clone.admit_metadata(limits, 0, 4, 1)?;
        assert!(operation.admit_metadata(limits, 0, 1, 0).is_err());
        Ok(())
    }

    struct Stream {
        writes: Arc<AtomicUsize>,
        flushes: Arc<AtomicUsize>,
    }
    impl AsyncRead for Stream {
        fn poll_read(
            self: Pin<&mut Self>,
            _: &mut Context<'_>,
            _: &mut ReadBuf<'_>,
        ) -> Poll<io::Result<()>> {
            Poll::Pending
        }
    }
    impl AsyncWrite for Stream {
        fn poll_write(
            self: Pin<&mut Self>,
            _: &mut Context<'_>,
            bytes: &[u8],
        ) -> Poll<io::Result<usize>> {
            self.writes.fetch_add(1, Ordering::AcqRel);
            Poll::Ready(Ok(bytes.len()))
        }
        fn poll_flush(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<io::Result<()>> {
            self.flushes.fetch_add(1, Ordering::AcqRel);
            Poll::Ready(Ok(()))
        }
        fn poll_shutdown(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<io::Result<()>> {
            Poll::Ready(Ok(()))
        }
    }

    #[test]
    fn physical_write_and_flush_poll_refuse_original_revocation_before_inner_io() -> Result<()> {
        let revoked = Arc::new(AtomicBool::new(false));
        let writes = Arc::new(AtomicUsize::new(0));
        let flushes = Arc::new(AtomicUsize::new(0));
        let operation = Operation::new(
            Instant::now() + Duration::from_secs(1),
            64,
            Arc::new(Authority(Arc::clone(&revoked))),
        )?;
        let mut stream = Stream {
            writes: Arc::clone(&writes),
            flushes: Arc::clone(&flushes),
        };
        let mut guarded = GuardedWrite {
            stream: &mut stream,
            operation: Some(&operation),
        };
        let waker = futures::task::noop_waker();
        let mut cx = Context::from_waker(&waker);
        assert!(matches!(
            Pin::new(&mut guarded).poll_write(&mut cx, b"data"),
            Poll::Ready(Ok(4))
        ));
        revoked.store(true, Ordering::Release);
        assert!(
            matches!(Pin::new(&mut guarded).poll_write(&mut cx,b"more"),Poll::Ready(Err(error)) if error.kind()==io::ErrorKind::Interrupted)
        );
        assert!(
            matches!(Pin::new(&mut guarded).poll_flush(&mut cx),Poll::Ready(Err(error)) if error.kind()==io::ErrorKind::Interrupted)
        );
        assert_eq!(writes.load(Ordering::Acquire), 1);
        assert_eq!(flushes.load(Ordering::Acquire), 0);
        Ok(())
    }
}
