//! Fence every actual write/flush poll, through the final complete native flush.

use arc_swap::ArcSwapOption;
use ng_gateway_runtime::cancellation::Cancellation;
use std::{
    io,
    pin::Pin,
    sync::Arc,
    task::{Context, Poll},
    time::Instant,
};
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio_util::sync::CancellationToken;

/// Immutable authority for one exact current transport send.
pub(super) struct WriteBudget {
    /// Original operation deadline; subsequent polls cannot renew it.
    pub deadline: Instant,
    /// Original request cancellation, retained through the final flush.
    pub cancel: Cancellation,
}

/// Socket adapter whose reads progress independently of the current write budget.
pub(super) struct Guarded<T> {
    inner: T,
    budget: Arc<ArcSwapOption<WriteBudget>>,
    owner_cancel: CancellationToken,
}

impl<T> Guarded<T> {
    /// Share the only writer's immutable current authority with the actual socket boundary.
    pub fn new(
        inner: T,
        budget: Arc<ArcSwapOption<WriteBudget>>,
        owner_cancel: CancellationToken,
    ) -> Self {
        Self {
            inner,
            budget,
            owner_cancel,
        }
    }

    /// A timeout future alone cannot fence repeated ready writes inside one poll.
    fn admit_write(&self) -> io::Result<()> {
        let budget = self.budget.load();
        let budget = budget.as_ref().ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::PermissionDenied,
                "MC write has no current authority",
            )
        })?;
        if budget.cancel.is_cancelled() || self.owner_cancel.is_cancelled() {
            return Err(io::Error::new(
                io::ErrorKind::Interrupted,
                "MC original send cancelled",
            ));
        }
        if Instant::now() >= budget.deadline {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "MC original send deadline elapsed",
            ));
        }
        Ok(())
    }
}

impl<T: AsyncRead + Unpin> AsyncRead for Guarded<T> {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buffer: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        Pin::new(&mut self.inner).poll_read(cx, buffer)
    }
}

impl<T: AsyncWrite + Unpin> AsyncWrite for Guarded<T> {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bytes: &[u8],
    ) -> Poll<io::Result<usize>> {
        if let Err(error) = self.admit_write() {
            return Poll::Ready(Err(error));
        }
        Pin::new(&mut self.inner).poll_write(cx, bytes)
    }
    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        if let Err(error) = self.admit_write() {
            return Poll::Ready(Err(error));
        }
        Pin::new(&mut self.inner).poll_flush(cx)
    }
    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.inner).poll_shutdown(cx)
    }
}
