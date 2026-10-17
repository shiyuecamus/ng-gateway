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
    Tls(Observed<Box<tokio_rustls::TlsStream<tokio::net::TcpStream>>>),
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
            Self::Tls(stream) => stream.observer = observer,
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
                let count = x.read(buffer).await?;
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
            Self::Tls(x) => write_stream(x, data, lifetime).await,
            #[cfg(feature = "serial")]
            Self::Serial(x) => write_stream(x, data, lifetime).await,
            #[cfg(test)]
            Self::Mock(x) => write_stream(x, data, lifetime).await,
            #[cfg(test)]
            Self::TestIo(x) => write_stream(x, data, lifetime).await,
        }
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
