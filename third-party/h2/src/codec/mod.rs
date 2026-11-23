mod error;
mod framed_read;
mod framed_write;
pub(crate) mod receive;

pub use self::error::{SendError, UserError};

use self::framed_read::FramedRead;
use self::framed_write::FramedWrite;

use crate::frame::{self, Data, Frame};
use crate::proto::Error;

use bytes::Buf;
use futures_core::Stream;
use futures_sink::Sink;
use ng_gateway_runtime::admission::ByteBudget;
use std::pin::Pin;
use std::task::{Context, Poll};
use tokio::io::{AsyncRead, AsyncWrite};

use std::io;

#[derive(Debug)]
pub struct Codec<T, B> {
    inner: FramedRead<FramedWrite<T, B>>,
    /// Retain the connection source independently of output publications.
    original: Option<ByteBudget>,
}

impl<T, B> Codec<T, B>
where
    T: AsyncRead + AsyncWrite + Unpin,
    B: Buf,
{
    /// Returns a new `Codec` with the default max frame size
    #[inline]
    pub fn new(io: T) -> io::Result<Self> {
        Self::with_max_recv_frame_size(io, frame::DEFAULT_MAX_FRAME_SIZE as usize)
    }

    /// Returns a new `Codec` with the given maximum frame size
    pub fn with_max_recv_frame_size(io: T, max_frame_size: usize) -> io::Result<Self> {
        let mut codec = Self::with_allocation_budget(io, None)?;
        codec.inner.set_max_frame_size(max_frame_size);
        Ok(codec)
    }

    /// Construct all native backing with the connection owner's explicit source.
    pub(crate) fn with_allocation_budget(io: T, original: Option<ByteBudget>) -> io::Result<Self> {
        let framed_write = FramedWrite::new(io, original.as_ref())?;
        let inner = FramedRead::new(framed_write, original.as_ref())?;

        Ok(Codec { inner, original })
    }
}

impl<T, B> Codec<T, B> {
    /// Borrow the exact source already selected for this connection's codec.
    pub(crate) fn allocation_budget(&self) -> Option<&ByteBudget> {
        self.original.as_ref()
    }

    /// Updates the max received frame size.
    ///
    /// The change takes effect the next time a frame is decoded. In other
    /// words, if a frame is currently in process of being decoded with a frame
    /// size greater than `val` but less than the max frame size in effect
    /// before calling this function, then the frame will be allowed.
    #[inline]
    pub fn set_max_recv_frame_size(&mut self, val: usize) {
        self.inner.set_max_frame_size(val)
    }

    /// Returns the current max received frame size setting.
    ///
    /// This is the largest size this codec will accept from the wire. Larger
    /// frames will be rejected.
    #[cfg(feature = "unstable")]
    #[inline]
    pub fn max_recv_frame_size(&self) -> usize {
        self.inner.max_frame_size()
    }

    /// Returns the max frame size that can be sent to the peer.
    pub fn max_send_frame_size(&self) -> usize {
        self.inner.get_ref().max_frame_size()
    }

    /// Set the peer's max frame size.
    pub fn set_max_send_frame_size(&mut self, val: usize) {
        self.framed_write().set_max_frame_size(val)
    }

    /// Set the peer's header table size size.
    pub fn set_send_header_table_size(&mut self, val: usize) {
        self.framed_write().set_header_table_size(val)
    }

    /// Set the decoder header table size size.
    pub fn set_recv_header_table_size(&mut self, val: usize) {
        self.inner.set_header_table_size(val)
    }

    /// Set the max header list size that can be received.
    pub fn set_max_recv_header_list_size(&mut self, val: usize) {
        self.inner.set_max_header_list_size(val);
    }

    /// Get a reference to the inner stream.
    #[cfg(feature = "unstable")]
    pub fn get_ref(&self) -> &T {
        self.inner.get_ref().get_ref()
    }

    /// Get a mutable reference to the inner stream.
    pub fn get_mut(&mut self) -> &mut T {
        self.inner.get_mut().get_mut()
    }

    /// Takes the data payload value that was fully written to the socket
    pub(crate) fn take_last_data_frame(&mut self) -> Option<Data<B>> {
        self.framed_write().take_last_data_frame()
    }

    fn framed_write(&mut self) -> &mut FramedWrite<T, B> {
        self.inner.get_mut()
    }
}

impl<T, B> Codec<T, B>
where
    T: AsyncWrite + Unpin,
    B: Buf,
{
    /// Returns `Ready` when the codec can buffer a frame
    pub fn poll_ready(&mut self, cx: &mut Context) -> Poll<io::Result<()>> {
        self.framed_write().poll_ready(cx)
    }

    /// Buffer a frame.
    ///
    /// `poll_ready` must be called first to ensure that a frame may be
    /// accepted.
    ///
    /// TODO: Rename this to avoid conflicts with Sink::buffer
    pub fn buffer(&mut self, item: Frame<B>) -> Result<(), UserError> {
        self.framed_write().buffer(item)
    }

    /// Flush buffered data to the wire
    pub fn flush(&mut self, cx: &mut Context) -> Poll<io::Result<()>> {
        self.framed_write().flush(cx)
    }

    /// Shutdown the send half
    pub fn shutdown(&mut self, cx: &mut Context) -> Poll<io::Result<()>> {
        self.framed_write().shutdown(cx)
    }
}

impl<T, B> Stream for Codec<T, B>
where
    T: AsyncRead + Unpin,
{
    type Item = Result<Frame, Error>;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        Pin::new(&mut self.inner).poll_next(cx)
    }
}

impl<T, B> Sink<Frame<B>> for Codec<T, B>
where
    T: AsyncWrite + Unpin,
    B: Buf,
{
    type Error = SendError;

    fn start_send(mut self: Pin<&mut Self>, item: Frame<B>) -> Result<(), Self::Error> {
        Codec::buffer(&mut self, item)?;
        Ok(())
    }
    /// Returns `Ready` when the codec can buffer a frame
    fn poll_ready(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        self.framed_write().poll_ready(cx).map_err(Into::into)
    }

    /// Flush buffered data to the wire
    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        self.framed_write().flush(cx).map_err(Into::into)
    }

    fn poll_close(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        ready!(self.shutdown(cx))?;
        Poll::Ready(Ok(()))
    }
}

#[cfg(test)]
mod output_tests;

#[cfg(test)]
mod explicit_budget_tests {
    use super::*;
    use bytes::Bytes;
    use std::{error::Error, future::Future, pin::pin, task::Waker};
    use tokio::io::ReadBuf;

    struct Transport;
    impl AsyncRead for Transport {
        fn poll_read(
            self: Pin<&mut Self>,
            _: &mut Context<'_>,
            _: &mut ReadBuf<'_>,
        ) -> Poll<io::Result<()>> {
            Poll::Pending
        }
    }
    impl AsyncWrite for Transport {
        fn poll_write(
            self: Pin<&mut Self>,
            _: &mut Context<'_>,
            bytes: &[u8],
        ) -> Poll<io::Result<usize>> {
            Poll::Ready(Ok(bytes.len()))
        }
        fn poll_flush(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<io::Result<()>> {
            Poll::Ready(Ok(()))
        }
        fn poll_shutdown(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<io::Result<()>> {
            Poll::Ready(Ok(()))
        }
    }

    #[test]
    fn explicit_codec_and_both_builders_refuse_original_exhaustion_and_recover(
    ) -> Result<(), Box<dyn Error>> {
        let original = ByteBudget::try_new(8 * 1024 * 1024)?;
        let independent = ByteBudget::try_new(original.limit())?;
        assert!(!original.is_same_domain(&independent));
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?;
        let _entered = runtime.enter();
        let baseline = original.used_bytes();
        let independent_before = independent.used_bytes();
        let held = original
            .reserve(original.limit() - baseline)
            .ok_or("original reservation refused")?;
        assert!(
            matches!(Codec::<_, Bytes>::with_allocation_budget(Transport, Some(original.clone())), Err(error) if error.kind()==io::ErrorKind::OutOfMemory)
        );
        let mut server = crate::server::Builder::new();
        server.allocation_budget(original.clone());
        let mut client = crate::client::Builder::new();
        client.allocation_budget(original.clone());
        let mut cx = Context::from_waker(Waker::noop());
        {
            let mut attempt = pin!(server.handshake::<_, Bytes>(Transport));
            assert!(
                matches!(attempt.as_mut().poll(&mut cx), Poll::Ready(Err(error)) if error.is_io())
            );
        }
        {
            // The client may write its static preface before data backing is admitted.
            let mut attempt = pin!(client.handshake::<_, Bytes>(Transport));
            assert!(
                matches!(attempt.as_mut().poll(&mut cx), Poll::Ready(Err(error)) if error.is_io())
            );
        }
        assert_eq!(independent.used_bytes(), independent_before);
        drop(held);

        let codec = Codec::<_, Bytes>::with_allocation_budget(Transport, Some(original.clone()))?;
        assert!(codec
            .allocation_budget()
            .is_some_and(|value| value.is_same_domain(&original)));
        assert!(original.used_bytes() > baseline);
        drop(codec);
        assert_eq!(original.used_bytes(), baseline);
        let handshake = server.handshake::<_, Bytes>(Transport);
        assert!(original.used_bytes() > baseline);
        drop(handshake);
        assert_eq!(original.used_bytes(), baseline);
        {
            let mut attempt = pin!(client.handshake::<_, Bytes>(Transport));
            let Poll::Ready(result) = attempt.as_mut().poll(&mut cx) else {
                return Err("client handshake did not complete after original recovery".into());
            };
            let connection = result?;
            assert!(original.used_bytes() > baseline);
            drop(connection);
        }
        assert_eq!(original.used_bytes(), baseline);
        assert_eq!(independent.used_bytes(), independent_before);
        let occupied = independent
            .reserve(independent.limit() - independent.used_bytes())
            .ok_or("independent reservation refused")?;
        let ordinary = Codec::<_, Bytes>::new(Transport)?;
        assert!(ordinary.allocation_budget().is_none());
        drop(ordinary);
        drop(occupied);
        Ok(())
    }
}
