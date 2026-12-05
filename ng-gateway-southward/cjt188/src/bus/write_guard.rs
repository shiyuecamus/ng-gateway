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
                "original CJ/T188 send cancelled",
            ));
        }
        match self.deadline {
            Some(deadline) if Instant::now() < deadline => Ok(()),
            Some(_) => Err(IoError::new(
                StdErrorKind::TimedOut,
                "original CJ/T188 send expired",
            )),
            None => Err(IoError::new(
                StdErrorKind::PermissionDenied,
                "CJ/T188 write has no current authority",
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        error::Error as StdError,
        io::{Error as IoError, ErrorKind as StdErrorKind, Result as StdResult},
        sync::{Arc, Mutex},
        thread,
        time::Duration,
    };
    use tokio::io::AsyncWriteExt;

    struct ReadyPartial {
        accepted: Arc<Mutex<Vec<u8>>>,
        delay: bool,
        revoke: Option<CancellationToken>,
    }
    impl AsyncWrite for ReadyPartial {
        fn poll_write(
            self: Pin<&mut Self>,
            _: &mut Context<'_>,
            input: &[u8],
        ) -> Poll<StdResult<usize>> {
            let mut accepted = match self.accepted.lock() {
                Ok(accepted) => accepted,
                Err(error) => return Poll::Ready(Err(IoError::other(error.to_string()))),
            };
            if input.is_empty() {
                return Poll::Ready(Ok(0));
            }
            accepted.push(input[0]);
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
    async fn ready_partial_writes_cannot_bypass_original_deadline_or_caller_owner_cancellation(
    ) -> Result<(), Box<dyn StdError>> {
        for mode in 0..3 {
            let accepted = Arc::new(Mutex::new(Vec::new()));
            let cancel = CancellationToken::new();
            let owner = CancellationToken::new();
            let revoke = match mode {
                1 => Some(cancel.clone()),
                2 => Some(owner.clone()),
                _ => None,
            };
            let mut stream = Guarded::new(
                ReadyPartial {
                    accepted: Arc::clone(&accepted),
                    delay: mode == 0,
                    revoke,
                },
                owner,
            );
            // The adversarial transport completes Ready(1) in one poll after expiry or revocation.
            // A cooperative outer timer cannot preempt this poll; the next actual write must be fenced.
            stream.begin(Instant::now() + Duration::from_millis(20), cancel);
            let error = stream
                .write_all(&[1, 2, 3])
                .await
                .err()
                .ok_or("unfenced original write")?;
            assert_eq!(
                error.kind(),
                if mode == 0 {
                    StdErrorKind::TimedOut
                } else {
                    StdErrorKind::Interrupted
                }
            );
            assert_eq!(
                accepted
                    .lock()
                    .map_err(|error| IoError::other(error.to_string()))?
                    .as_slice(),
                &[1]
            );
            assert_eq!(stream.written, 1);
        }
        Ok(())
    }
}
