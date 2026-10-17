//! Original request authority at every physical write and flush poll.
use crate::request::RequestOptions;
use std::{
    io,
    pin::Pin,
    task::{Context, Poll},
};
use tokio::io::AsyncWrite;

pub(crate) struct GuardedWrite<'a, T: ?Sized> {
    pub(crate) stream: &'a mut T,
    pub(crate) options: &'a RequestOptions,
}
impl<T: AsyncWrite + Unpin + ?Sized> AsyncWrite for GuardedWrite<'_, T> {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bytes: &[u8],
    ) -> Poll<io::Result<usize>> {
        self.options.check_io()?;
        self.options.mark_write_poll();
        Pin::new(&mut *self.stream).poll_write(cx, bytes)
    }
    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        self.options.check_io()?;
        Pin::new(&mut *self.stream).poll_flush(cx)
    }
    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut *self.stream).poll_shutdown(cx)
    }
}
