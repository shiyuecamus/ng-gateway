//! Fence every actual write/flush poll, including already buffered Framed bytes.

use arc_swap::ArcSwapOption;
use ng_gateway_sdk::cancellation::Cancellation;
use std::{
    io::{Error as IoError, ErrorKind as StdErrorKind, Result as StdResult},
    pin::Pin,
    sync::Arc,
    task::{Context, Poll},
    time::Instant,
};
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};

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
}

impl<T> Guarded<T> {
    /// Share the only writer's immutable current authority with the actual socket boundary.
    pub fn new(inner: T, budget: Arc<ArcSwapOption<WriteBudget>>) -> Self {
        Self { inner, budget }
    }

    /// A timeout future alone cannot fence repeated ready writes inside one poll.
    fn admit_write(&self) -> StdResult<()> {
        let budget = self.budget.load();
        let budget = budget.as_ref().ok_or_else(|| {
            IoError::new(
                StdErrorKind::PermissionDenied,
                "S7 write has no current authority",
            )
        })?;
        if budget.cancel.is_cancelled() {
            return Err(IoError::new(
                StdErrorKind::Interrupted,
                "S7 original send cancelled",
            ));
        }
        if Instant::now() >= budget.deadline {
            return Err(IoError::new(
                StdErrorKind::TimedOut,
                "S7 original send deadline elapsed",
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
    ) -> Poll<StdResult<()>> {
        Pin::new(&mut self.inner).poll_read(cx, buffer)
    }
}

impl<T: AsyncWrite + Unpin> AsyncWrite for Guarded<T> {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bytes: &[u8],
    ) -> Poll<StdResult<usize>> {
        if let Err(error) = self.admit_write() {
            return Poll::Ready(Err(error));
        }
        Pin::new(&mut self.inner).poll_write(cx, bytes)
    }
    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<StdResult<()>> {
        if let Err(error) = self.admit_write() {
            return Poll::Ready(Err(error));
        }
        Pin::new(&mut self.inner).poll_flush(cx)
    }
    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<StdResult<()>> {
        Pin::new(&mut self.inner).poll_shutdown(cx)
    }
}
