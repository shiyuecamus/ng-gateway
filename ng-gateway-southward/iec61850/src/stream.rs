//! One MMS IO adapter over explicit plain TCP or authenticated TLS.

use crate::tls::Security;
use ng_gateway_sdk::southward::transport::stream::MeteredStream;
use std::{
    io,
    pin::Pin,
    sync::Arc,
    task::{Context, Poll},
};
use tokio::{
    io::{AsyncRead, AsyncWrite, ReadBuf},
    net::TcpStream,
};
use tokio_rustls::client::TlsStream;

/// Raw TCP is metered below encryption, including handshake and TLS records.
pub(crate) enum Stream {
    /// Explicitly selected unencrypted MMS.
    Tcp(MeteredStream<TcpStream>),
    /// The peer is authenticated before constructing any MMS association state.
    Tls {
        /// Native cryptographic IO is owned through shutdown, never shared between tasks.
        io: Box<TlsStream<MeteredStream<TcpStream>>>,
        /// Immutable material and actual peer lifetime stay bound to this exact session.
        security: Arc<Security>,
    },
}

impl From<MeteredStream<TcpStream>> for Stream {
    fn from(stream: MeteredStream<TcpStream>) -> Self {
        Self::Tcp(stream)
    }
}

impl Stream {
    /// Return the genuine TLS obligation before the IO halves are split.
    pub(crate) fn security(&self) -> Option<Arc<Security>> {
        match self {
            Self::Tcp(_) => None,
            Self::Tls { security, .. } => Some(Arc::clone(security)),
        }
    }
}

impl AsyncRead for Stream {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buffer: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        match self.get_mut() {
            Self::Tcp(stream) => Pin::new(stream).poll_read(cx, buffer),
            Self::Tls { io, security } => {
                if let Err(error) = security.check_time() {
                    return Poll::Ready(Err(io::Error::new(
                        io::ErrorKind::PermissionDenied,
                        error,
                    )));
                }
                Pin::new(io.as_mut()).poll_read(cx, buffer)
            }
        }
    }
}

impl AsyncWrite for Stream {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bytes: &[u8],
    ) -> Poll<io::Result<usize>> {
        match self.get_mut() {
            Self::Tcp(stream) => Pin::new(stream).poll_write(cx, bytes),
            Self::Tls { io, security } => {
                if let Err(error) = security.check_time() {
                    return Poll::Ready(Err(io::Error::new(
                        io::ErrorKind::PermissionDenied,
                        error,
                    )));
                }
                Pin::new(io.as_mut()).poll_write(cx, bytes)
            }
        }
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        match self.get_mut() {
            Self::Tcp(stream) => Pin::new(stream).poll_flush(cx),
            Self::Tls { io, security } => {
                if let Err(error) = security.check_time() {
                    return Poll::Ready(Err(io::Error::new(
                        io::ErrorKind::PermissionDenied,
                        error,
                    )));
                }
                Pin::new(io.as_mut()).poll_flush(cx)
            }
        }
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        match self.get_mut() {
            Self::Tcp(stream) => Pin::new(stream).poll_shutdown(cx),
            Self::Tls { io, .. } => Pin::new(io.as_mut()).poll_shutdown(cx),
        }
    }
}
