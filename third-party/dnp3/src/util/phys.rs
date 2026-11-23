use crate::decode::PhysDecodeLevel;
use std::io::ErrorKind;
use std::net::SocketAddr;

use crate::udp::layer::UdpLayer;
use crate::util::lifetime::RequestLifetime;
use std::{
    pin::Pin,
    sync::Arc,
    task::{Context, Poll},
};
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

#[cfg(feature = "enable-tls")]
const TLS_CLOSE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(1);

pub(crate) struct Observed<T> {
    inner: T,
    observer: Option<Arc<dyn crate::physical::PhysicalObserver>>,
}
impl<T> From<T> for Observed<T> {
    fn from(inner: T) -> Self {
        Self {
            inner,
            observer: None,
        }
    }
}
impl<T: AsyncRead + Unpin> AsyncRead for Observed<T> {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buffer: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        let before = buffer.filled().len();
        let result = Pin::new(&mut self.inner).poll_read(cx, buffer);
        if let Poll::Ready(Ok(())) = result {
            if let Some(observer) = &self.observer {
                observer.received(buffer.filled().len() - before);
            }
        }
        result
    }
}
impl<T: AsyncWrite + Unpin> AsyncWrite for Observed<T> {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bytes: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        let result = Pin::new(&mut self.inner).poll_write(cx, bytes);
        if let Poll::Ready(Ok(count)) = result {
            if let Some(observer) = &self.observer {
                observer.transmitted(count);
            }
        }
        result
    }
    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.inner).poll_flush(cx)
    }
    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.inner).poll_shutdown(cx)
    }
}

/// The TLS stream and the completion status of its last physical frame write.
#[cfg(feature = "enable-tls")]
pub(crate) struct TlsIo {
    stream: Observed<Box<tokio_rustls::TlsStream<tokio::net::TcpStream>>>,
    // An accepted prefix remains visible if the write future is dropped.
    frame_pending: bool,
}

#[cfg(feature = "enable-tls")]
impl TlsIo {
    async fn write_frame(
        &mut self,
        data: &[u8],
        lifetime: Option<&RequestLifetime>,
    ) -> std::io::Result<()> {
        match lifetime {
            Some(lifetime) => {
                let mut guarded = GuardedWrite {
                    inner: &mut self.stream,
                    lifetime,
                };
                write_tls_frame(&mut guarded, data, &mut self.frame_pending).await
            }
            None => write_tls_frame(&mut self.stream, data, &mut self.frame_pending).await,
        }
    }
}

/// An original capability fences every actual stream write/flush poll, including Ready suffixes.
struct GuardedWrite<'a, T: ?Sized> {
    inner: &'a mut T,
    lifetime: &'a RequestLifetime,
}
impl<T: AsyncWrite + Unpin + ?Sized> AsyncWrite for GuardedWrite<'_, T> {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bytes: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        if let Err(error) = self.lifetime.admit() {
            return Poll::Ready(Err(error));
        }
        let result = Pin::new(&mut *self.inner).poll_write(cx, bytes);
        if let Poll::Ready(Ok(count)) = result {
            self.lifetime.record_write(count);
        }
        result
    }
    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        if let Err(error) = self.lifetime.admit() {
            return Poll::Ready(Err(error));
        }
        Pin::new(&mut *self.inner).poll_flush(cx)
    }
    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut *self.inner).poll_shutdown(cx)
    }
}

async fn write_stream<T: AsyncWrite + Unpin + ?Sized>(
    stream: &mut T,
    data: &[u8],
    lifetime: Option<&RequestLifetime>,
) -> std::io::Result<()> {
    match lifetime {
        Some(lifetime) => {
            GuardedWrite {
                inner: stream,
                lifetime,
            }
            .write_all(data)
            .await
        }
        None => stream.write_all(data).await,
    }
}

/// Record physical frame progress before the next cancellable native write.
#[cfg(feature = "enable-tls")]
async fn write_tls_frame<T: AsyncWrite + Unpin>(
    stream: &mut T,
    mut bytes: &[u8],
    frame_pending: &mut bool,
) -> std::io::Result<()> {
    let earlier_incomplete = *frame_pending;
    while !bytes.is_empty() {
        let count = stream.write(bytes).await?;
        if count == 0 {
            return Err(ErrorKind::WriteZero.into());
        }
        bytes = &bytes[count..];
        *frame_pending = earlier_incomplete || !bytes.is_empty();
    }
    Ok(())
}

/// Source or destination at the physical layer from which a link frame was read/written
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub(crate) enum PhysAddr {
    /// The default type used for everything other than UDP
    None,
    /// Frames carried over UDP come to/from a SocketAddr
    Udp(SocketAddr),
}

#[cfg(test)]
pub(crate) trait TestIo:
    tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send
{
}
#[cfg(test)]
impl<T: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send> TestIo for T {}

/// encapsulates all possible physical layers as an enum
pub(crate) enum PhysLayer {
    Tcp(Observed<tokio::net::TcpStream>),
    Udp(UdpLayer),
    /// TLS type is boxed because its size is huge
    #[cfg(feature = "enable-tls")]
    Tls(TlsIo),
    #[cfg(feature = "serial")]
    Serial(Observed<tokio_serial::SerialStream>),
    #[cfg(test)]
    Mock(Observed<sfio_tokio_mock_io::Mock>),
    #[cfg(test)]
    TestIo(Observed<Box<dyn TestIo>>),
}

impl std::fmt::Debug for PhysLayer {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        match self {
            PhysLayer::Tcp(_) => f.write_str("Tcp"),
            PhysLayer::Udp(_) => f.write_str("Udp"),
            #[cfg(feature = "enable-tls")]
            PhysLayer::Tls(_) => f.write_str("Tls"),
            #[cfg(feature = "serial")]
            PhysLayer::Serial(_) => f.write_str("Serial"),
            #[cfg(test)]
            PhysLayer::Mock(_) => f.write_str("Mock"),
            #[cfg(test)]
            PhysLayer::TestIo(_) => f.write_str("TestIo"),
        }
    }
}

impl PhysLayer {
    /// Move one fully negotiated TLS connection into its physical owner.
    #[cfg(feature = "enable-tls")]
    pub(crate) fn tls(stream: tokio_rustls::TlsStream<tokio::net::TcpStream>) -> Self {
        Self::Tls(TlsIo {
            stream: Box::new(stream).into(),
            frame_pending: false,
        })
    }

    /// Send one bounded TLS closure alert when no application bytes can be flushed.
    pub(crate) async fn close_tls(&mut self) {
        #[cfg(feature = "enable-tls")]
        if let Self::Tls(io) = self {
            if io.frame_pending || io.stream.inner.get_ref().1.wants_write() {
                tracing::debug!("dropping DNP3 TLS with unfinished frame or queued records");
                return;
            }
            match tokio::time::timeout(TLS_CLOSE_TIMEOUT, io.stream.shutdown()).await {
                Ok(Ok(())) => {}
                Ok(Err(error)) => tracing::warn!(%error, "DNP3 TLS close_notify failed"),
                Err(_) => tracing::warn!("DNP3 TLS close_notify timed out"),
            }
        }
    }

    #[cfg(test)]
    pub(crate) fn test_io<T: TestIo + 'static>(stream: T) -> Self {
        let stream: Box<dyn TestIo> = Box::new(stream);
        Self::TestIo(stream.into())
    }
    pub(crate) fn set_observer(
        &mut self,
        observer: Option<Arc<dyn crate::physical::PhysicalObserver>>,
    ) {
        match self {
            Self::Tcp(stream) => stream.observer = observer,
            Self::Udp(layer) => layer.set_observer(observer),
            #[cfg(feature = "enable-tls")]
            Self::Tls(io) => io.stream.observer = observer,
            #[cfg(feature = "serial")]
            Self::Serial(stream) => stream.observer = observer,
            #[cfg(test)]
            Self::Mock(stream) => stream.observer = observer,
            #[cfg(test)]
            Self::TestIo(stream) => stream.observer = observer,
        }
    }
    pub(crate) async fn read(
        &mut self,
        buffer: &mut [u8],
        level: PhysDecodeLevel,
    ) -> Result<(usize, PhysAddr), std::io::Error> {
        let (length, addr) = match self {
            Self::Tcp(x) => {
                let count = x.read(buffer).await?;
                (count, PhysAddr::None)
            }
            Self::Udp(x) => x.read(buffer).await?,
            #[cfg(feature = "enable-tls")]
            Self::Tls(x) => {
                let count = x.stream.read(buffer).await?;
                (count, PhysAddr::None)
            }
            #[cfg(feature = "serial")]
            Self::Serial(x) => {
                let count = x.read(buffer).await?;
                (count, PhysAddr::None)
            }
            #[cfg(test)]
            Self::Mock(x) => {
                let count = x.read(buffer).await?;
                (count, PhysAddr::None)
            }
            #[cfg(test)]
            Self::TestIo(x) => {
                let count = x.read(buffer).await?;
                (count, PhysAddr::None)
            }
        };

        if length == 0 {
            return Err(std::io::Error::new(
                ErrorKind::UnexpectedEof,
                "read return 0",
            ));
        }

        if level.enabled() {
            if let Some(x) = buffer.get(0..length) {
                tracing::info!("PHYS RX - {}", PhysDisplay::new(level, x))
            }
        }

        Ok((length, addr))
    }

    pub(crate) async fn write(
        &mut self,
        data: &[u8],
        addr: PhysAddr,
        level: PhysDecodeLevel,
        lifetime: Option<&RequestLifetime>,
    ) -> Result<(), std::io::Error> {
        if level.enabled() {
            tracing::info!("PHYS TX - {}", PhysDisplay::new(level, data));
        }

        match self {
            Self::Tcp(x) => write_stream(x, data, lifetime).await,
            Self::Udp(x) => x.write_all(data, addr, lifetime).await,
            #[cfg(feature = "enable-tls")]
            Self::Tls(io) => io.write_frame(data, lifetime).await,
            #[cfg(feature = "serial")]
            Self::Serial(x) => write_stream(x, data, lifetime).await,
            #[cfg(test)]
            Self::Mock(x) => write_stream(x, data, lifetime).await,
            #[cfg(test)]
            Self::TestIo(x) => write_stream(x, data, lifetime).await,
        }
    }
}

#[cfg(all(test, feature = "enable-tls"))]
mod tls_write_tests {
    use super::*;
    use std::future::{poll_fn, Future};
    use tokio_util::sync::CancellationToken;

    #[tokio::test]
    async fn dropped_frame_write_retains_accepted_prefix() -> std::io::Result<()> {
        let (mut stream, mut peer) = tokio::io::duplex(2);
        let mut incomplete = false;
        {
            let mut write = std::pin::pin!(write_tls_frame(&mut stream, b"four", &mut incomplete));
            poll_fn(|cx| {
                assert!(write.as_mut().poll(cx).is_pending());
                Poll::Ready(())
            })
            .await;
        }
        assert!(incomplete);
        let mut prefix = [0; 2];
        peer.read_exact(&mut prefix).await?;
        assert_eq!(&prefix, b"fo");
        Ok(())
    }

    #[tokio::test]
    async fn cancellation_before_send_leaves_no_incomplete_frame() {
        let (mut stream, _peer) = tokio::io::duplex(8);
        let cancel = CancellationToken::new();
        let lifetime = RequestLifetime::new(
            std::time::Instant::now() + std::time::Duration::from_secs(1),
            cancel.clone(),
        );
        cancel.cancel();
        let mut guarded = GuardedWrite {
            inner: &mut stream,
            lifetime: &lifetime,
        };
        let mut incomplete = false;
        let result = write_tls_frame(&mut guarded, b"frame", &mut incomplete).await;
        assert!(matches!(result, Err(error) if error.kind() == ErrorKind::Interrupted));
        assert!(!lifetime.was_written() && !incomplete);
    }
}

pub(crate) struct PhysDisplay<'a> {
    level: PhysDecodeLevel,
    data: &'a [u8],
}

impl<'a> PhysDisplay<'a> {
    pub(crate) fn new(level: PhysDecodeLevel, data: &'a [u8]) -> Self {
        PhysDisplay { level, data }
    }
}

impl std::fmt::Display for PhysDisplay<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        write!(f, "{} bytes", self.data.len())?;
        if self.level.data_enabled() {
            crate::util::decode::format_bytes(f, self.data)?;
        }
        Ok(())
    }
}
