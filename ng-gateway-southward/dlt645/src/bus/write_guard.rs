//! Original deadlines fence each actual write/flush poll, including ready partial writes.

use ng_gateway_sdk::cancellation::Cancellation;
use std::{
    io::{Error as IoError, ErrorKind as StdErrorKind, Result as StdResult},
    pin::Pin,
    task::{Context, Poll},
    time::Instant,
};
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio_util::sync::CancellationToken;

/// Exact current authority and transport progress belong to the exclusive bus lease.
pub(super) struct Guarded<T> {
    inner: T,
    deadline: Option<Instant>,
    cancel: Option<Cancellation>,
    owner: CancellationToken,
    pub written: usize,
}
impl<T> Guarded<T> {
    /// Install an initially unauthorized socket or serial stream handed off by the connector.
    pub fn new(inner: T, owner: CancellationToken) -> Self {
        Self {
            inner,
            deadline: None,
            cancel: None,
            owner,
            written: 0,
        }
    }
    /// A complete logical operation uses one immutable original budget through every continuation.
    pub fn begin(&mut self, deadline: Instant, cancel: impl Into<Cancellation>) {
        self.deadline = Some(deadline);
        self.cancel = Some(cancel.into());
        self.written = 0;
    }
    /// Remove send authority when the stream returns to the idle lease.
    pub fn clear(&mut self) {
        self.deadline = None;
        self.cancel = None;
    }
    fn admit(&self) -> StdResult<()> {
        if self.cancel.as_ref().is_some_and(Cancellation::is_cancelled) || self.owner.is_cancelled()
        {
            return Err(IoError::new(
                StdErrorKind::Interrupted,
                "original DL/T645 send cancelled",
            ));
        }
        match self.deadline {
            Some(deadline) if Instant::now() < deadline => Ok(()),
            Some(_) => Err(IoError::new(
                StdErrorKind::TimedOut,
                "original DL/T645 send expired",
            )),
            None => Err(IoError::new(
                StdErrorKind::PermissionDenied,
                "DL/T645 write has no current authority",
            )),
        }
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
        if let Err(error) = self.admit() {
            return Poll::Ready(Err(error));
        }
        let result = Pin::new(&mut self.inner).poll_write(cx, bytes);
        if let Poll::Ready(Ok(bytes)) = result {
            self.written = self.written.saturating_add(bytes);
        }
        result
    }
    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<StdResult<()>> {
        if let Err(error) = self.admit() {
            return Poll::Ready(Err(error));
        }
        Pin::new(&mut self.inner).poll_flush(cx)
    }
    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<StdResult<()>> {
        Pin::new(&mut self.inner).poll_shutdown(cx)
    }
}
