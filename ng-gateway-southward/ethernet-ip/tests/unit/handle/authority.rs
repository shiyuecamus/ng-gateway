//! Ready partial writes must observe both original deadline and cancellation at every poll.
use super::{execute_native_control, handshake, options};
use rust_ethernet_ip::{
    request::{MessagingMode, RequestOptions},
    EipClient, PlcValue,
};
use std::{
    io,
    pin::Pin,
    sync::{
        atomic::{AtomicBool, AtomicUsize, Ordering},
        Arc,
    },
    task::{Context, Poll},
    time::{Duration, Instant},
};
use tokio::{
    io::{AsyncRead, AsyncWrite, ReadBuf},
    net::{TcpListener, TcpStream},
};
use tokio_util::sync::CancellationToken;

struct ReadyPartial {
    stream: TcpStream,
    armed: Arc<AtomicBool>,
    sent: Arc<AtomicUsize>,
    cancel: Option<CancellationToken>,
}
impl AsyncRead for ReadyPartial {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buffer: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        Pin::new(&mut self.stream).poll_read(cx, buffer)
    }
}
impl AsyncWrite for ReadyPartial {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bytes: &[u8],
    ) -> Poll<io::Result<usize>> {
        if !self.armed.load(Ordering::Acquire) {
            return Pin::new(&mut self.stream).poll_write(cx, bytes);
        }
        let first = self.sent.load(Ordering::Acquire) == 0;
        if first {
            if let Some(cancel) = &self.cancel {
                cancel.cancel();
            } else {
                std::thread::sleep(Duration::from_millis(50));
            }
        }
        let size = if first {
            bytes.len().min(1)
        } else {
            bytes.len()
        };
        let result = Pin::new(&mut self.stream).poll_write(cx, &bytes[..size]);
        if let Poll::Ready(Ok(count)) = result {
            self.sent.fetch_add(count, Ordering::AcqRel);
        }
        result
    }
    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.stream).poll_flush(cx)
    }
    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.stream).poll_shutdown(cx)
    }
}

#[tokio::test]
async fn ready_suffix_cannot_cross_original_deadline_request_or_session_revocation(
) -> anyhow::Result<()> {
    for cause in 0..3 {
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let stream = TcpStream::connect(listener.local_addr()?).await?;
        let (mut peer, _) = listener.accept().await?;
        let armed = Arc::new(AtomicBool::new(false));
        let sent = Arc::new(AtomicUsize::new(0));
        let request = CancellationToken::new();
        let session = CancellationToken::new();
        let cancel = match cause {
            1 => Some(request.clone()),
            2 => Some(session.clone()),
            _ => None,
        };
        let (client, accepted) = tokio::join!(
            EipClient::connect_with_stream(
                ReadyPartial {
                    stream,
                    armed: Arc::clone(&armed),
                    sent: Arc::clone(&sent),
                    cancel
                },
                None,
                crate::test_support::native::controller_contract(
                    rust_ethernet_ip::controller::ControllerProfile::Logix5000
                )?,
                options(
                    MessagingMode::DirectCip,
                    Instant::now() + Duration::from_secs(1)
                )?,
            ),
            handshake(&mut peer)
        );
        accepted?;
        let client = client?;
        armed.store(true, Ordering::Release);
        let lifetime = if cause == 0 {
            Duration::from_millis(20)
        } else {
            Duration::from_secs(1)
        };
        let options = RequestOptions::new(
            Instant::now() + lifetime,
            request,
            session,
            MessagingMode::DirectCip,
            65535,
            rust_ethernet_ip::scalar::text::ScalarProfile::default(),
            rust_ethernet_ip::logix::MetadataLimits::default(),
        )?;
        let result = execute_native_control(client, "Counter", PlcValue::Dint(7), options).await;
        assert!(result.is_err());
        assert_eq!(
            sent.load(Ordering::Acquire),
            1,
            "only the originally accepted prefix may reach the transport"
        );
    }
    Ok(())
}
