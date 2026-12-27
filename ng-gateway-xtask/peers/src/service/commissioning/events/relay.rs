//! Transparent private MMS relay. Capture complete upstream TPKTs between
//! activation and sealing for an independent scheduled-read audit.
use super::clock;
use anyhow::{ensure, Context, Result as AnyhowResult};
use std::{
    net::Ipv4Addr,
    pin::Pin,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
    task::{ready, Context as TaskContext, Poll},
    time::Duration,
};
use tokio::{
    io::{self, AsyncRead, AsyncReadExt, AsyncWriteExt, ReadBuf},
    net::{tcp::OwnedReadHalf, TcpListener, TcpStream},
    sync::oneshot,
    task::JoinHandle,
    time::{sleep, timeout},
};

const MAX_PACKETS: usize = 512;
const MAX_AUDIT_BYTES: usize = 1024 * 1024;

/// Inspect exactly the first inbound TPKT after arming the full-change wave.
/// The forwarding loop still reads and writes through Tokio's original copy
/// buffers. Bound the side capture at one TPKT and stop before the next one.
#[derive(Default)]
struct FirstFrame {
    first: Option<u64>,
    complete: Option<u64>,
    frame: Vec<u8>,
    observed: Option<oneshot::Sender<()>>,
}

impl FirstFrame {
    fn record(&mut self, mut bytes: &[u8], at: u64) -> io::Result<()> {
        if bytes.is_empty() || self.complete.is_some() {
            return Ok(());
        }
        self.first.get_or_insert(at);
        if self.frame.len() < 4 {
            let (header, rest) = bytes.split_at(bytes.len().min(4 - self.frame.len()));
            self.frame.extend_from_slice(header);
            if self.frame.len() < 4 {
                return Ok(());
            }
            bytes = rest;
        }
        let size = usize::from(u16::from_be_bytes([self.frame[2], self.frame[3]]));
        if !self.frame.starts_with(&[3, 0]) || size < 7 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "Bad first MMS report header",
            ));
        }
        let count = bytes.len().min(size - self.frame.len());
        self.frame.extend_from_slice(&bytes[..count]);
        if self.frame.len() == size {
            self.complete = Some(at);
            if let Some(observer) = self.observed.take() {
                observer.send(()).map_err(|()| {
                    io::Error::new(
                        io::ErrorKind::BrokenPipe,
                        "Report observer retired before first TPKT",
                    )
                })?;
            }
        }
        Ok(())
    }

    fn encode(self) -> AnyhowResult<Vec<u8>> {
        let mut out = Vec::with_capacity(16 + self.frame.len());
        out.extend_from_slice(
            &self
                .first
                .context("Missing first inbound MMS data")?
                .to_le_bytes(),
        );
        out.extend_from_slice(
            &self
                .complete
                .context("Truncated first report TPKT")?
                .to_le_bytes(),
        );
        out.extend(self.frame);
        Ok(out)
    }
}

struct Inbound {
    source: OwnedReadHalf,
    armed: Arc<AtomicBool>,
    first: FirstFrame,
}

impl AsyncRead for Inbound {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut TaskContext<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        let offset = buf.filled().len();
        ready!(Pin::new(&mut this.source).poll_read(cx, buf))?;
        if this.first.complete.is_none() && this.armed.load(Ordering::Acquire) {
            this.first.record(&buf.filled()[offset..], clock())?;
        }
        Poll::Ready(Ok(()))
    }
}

pub(super) struct Frames {
    pub requests: Vec<u8>,
    pub inbound: Option<Vec<u8>>,
}

pub(super) struct Relay {
    pub port: u16,
    enabled: Arc<AtomicBool>,
    settled: Arc<AtomicBool>,
    stop: oneshot::Sender<()>,
    first_frame: Option<oneshot::Receiver<()>>,
    armed: Arc<AtomicBool>,
    task: JoinHandle<AnyhowResult<Frames>>,
}

impl Relay {
    pub async fn bind(port: u16, service: u16, blocks: usize) -> AnyhowResult<Self> {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, port)).await?;
        let port = listener.local_addr()?.port();
        let (stop, mut stopped) = oneshot::channel();
        let enabled = Arc::new(AtomicBool::new(false));
        ensure!(blocks != 0, "Empty RCB sweep");
        let settled = Arc::new(AtomicBool::new(true));
        let idle = Arc::clone(&settled);
        let watch = Arc::clone(&enabled);
        let armed = Arc::new(AtomicBool::new(false));
        let first = Arc::clone(&armed);
        let (observed, first_frame) = oneshot::channel();
        let task = tokio::spawn(async move {
            let (client, remote) = listener.accept().await?;
            ensure!(remote.ip().is_loopback(), "Nonlocal MMS client");
            client.set_nodelay(true)?;
            let peer = TcpStream::connect((Ipv4Addr::LOCALHOST, service)).await?;
            peer.set_nodelay(true)?;
            let (mut send, mut receive) = client.into_split();
            let (source, mut station) = peer.into_split();
            let mut publisher = Inbound {
                source,
                armed: first,
                first: FirstFrame {
                    frame: Vec::with_capacity(usize::from(u16::MAX)),
                    observed: Some(observed),
                    ..FirstFrame::default()
                },
            };
            let mut buffer = vec![0u8; 65535];
            let mut packets = Vec::new();
            let mut count = 0_usize;
            let outgoing = async {
                loop {
                    if send.read(&mut buffer[..1]).await? == 0 {
                        break;
                    }
                    let capture = watch.load(Ordering::Acquire);
                    if capture {
                        idle.store(false, Ordering::Release);
                    }
                    send.read_exact(&mut buffer[1..4]).await?;
                    let size = usize::from(u16::from_be_bytes([buffer[2], buffer[3]]));
                    ensure!(buffer[..2] == [3, 0] && size >= 7, "Invalid TPKT header");
                    let observed = clock();
                    send.read_exact(&mut buffer[4..size]).await?;
                    if capture {
                        count += 1;
                        ensure!(
                            count <= MAX_PACKETS && packets.len() + 8 + size <= MAX_AUDIT_BYTES,
                            "Unexpected MMS audit volume"
                        );
                        packets.extend_from_slice(&observed.to_le_bytes());
                        packets.extend_from_slice(&buffer[..size]);
                        if count.is_multiple_of(blocks) {
                            idle.store(true, Ordering::Release);
                        }
                    }
                    station.write_all(&buffer[..size]).await?;
                }
                Ok::<_, anyhow::Error>(())
            };
            tokio::select! {
                complete = outgoing => complete?,
                result = io::copy(&mut publisher, &mut receive) => { result?; },
                result = listener.accept() => {
                    result?;
                    anyhow::bail!("Unexpected second connection on MMS relay");
                },
                result = &mut stopped => result?,
            }
            let inbound = if publisher.armed.load(Ordering::Acquire) {
                Some(publisher.first.encode()?)
            } else {
                None
            };
            Ok(Frames {
                requests: packets,
                inbound,
            })
        });
        Ok(Self {
            port,
            enabled,
            armed,
            settled,
            stop,
            first_frame: Some(first_frame),
            task,
        })
    }

    pub fn arm(&self) -> AnyhowResult<()> {
        ensure!(
            self.enabled.load(Ordering::Acquire) && !self.armed.swap(true, Ordering::AcqRel),
            "Rearmed or inactive report relay"
        );
        Ok(())
    }

    /// Wait without polling the station's log from the same runtime that
    /// forwards the report. The verifier still checks packet and log separately.
    pub async fn first_report(&mut self) -> AnyhowResult<()> {
        ensure!(
            self.armed.load(Ordering::Acquire),
            "Unarmed report boundary"
        );
        let first = self
            .first_frame
            .take()
            .context("Repeated report boundary")?;
        timeout(Duration::from_secs(10), first)
            .await
            .context("Timed out waiting for first TPKT")?
            .context("MMS forwarding exited before its first TPKT")
    }

    pub fn record(&self) {
        self.enabled.store(true, Ordering::Release);
    }

    /// Keep any outstanding sweep until its last TPKT. The peer and relay share
    /// one current-thread runtime, with no yield between the check and sealing.
    pub async fn seal(&self) -> AnyhowResult<()> {
        timeout(Duration::from_secs(10), async {
            while !self.settled.load(Ordering::Acquire) {
                sleep(Duration::from_millis(2)).await;
            }
            self.enabled.store(false, Ordering::Release);
        })
        .await
        .context("Incomplete MMS health sweep")?;
        Ok(())
    }

    pub async fn retire(self) -> AnyhowResult<Frames> {
        let _closed = self.stop.send(());
        timeout(Duration::from_secs(5), self.task)
            .await
            .context("MMS relay did not retire")??
    }
}

#[cfg(test)]
mod tests {
    use super::{oneshot, AnyhowResult, FirstFrame};

    #[test]
    fn one_complete_packet_releases_the_observer_and_close_never_succeeds() -> AnyhowResult<()> {
        let (observed, mut wait) = oneshot::channel();
        let mut packet = FirstFrame {
            observed: Some(observed),
            ..FirstFrame::default()
        };
        packet.record(&[3, 0, 0, 7, 2, 240], 20)?;
        assert_eq!(wait.try_recv(), Err(oneshot::error::TryRecvError::Empty));
        packet.record(&[128], 21)?;
        assert_eq!(wait.try_recv(), Ok(()));
        packet.record(&[3, 0, 0, 7, 2, 240, 128], 22)?;
        assert_eq!(packet.complete, Some(21));
        let (gone, waiting) = oneshot::channel();
        drop(waiting);
        let mut lost = FirstFrame {
            observed: Some(gone),
            ..FirstFrame::default()
        };
        assert!(lost.record(&[3, 0, 0, 7, 2, 240, 128], 23).is_err());
        Ok(())
    }

    #[test]
    fn only_the_first_frame_and_its_actual_read_boundaries_are_retained() -> AnyhowResult<()> {
        let first = [3, 0, 0, 8, 2, 240, 128, 0xa3];
        let mut item = FirstFrame::default();
        item.record(&[], 5)?;
        item.record(&first[..1], 9)?;
        item.record(&first[1..6], 10)?;
        item.record(&[128, 0xa3, 3, 0, 0, 8], 12)?;
        item.record(&first, 16)?;
        assert_eq!(item.first, Some(9));
        assert_eq!(item.complete, Some(12));
        assert_eq!(item.frame, first);
        let mut partial = FirstFrame::default();
        partial.record(&first[..6], 1)?;
        assert!(partial.encode().is_err());
        assert!(FirstFrame::default().record(&[3, 0, 0, 6], 5).is_err());
        assert!(FirstFrame::default().record(&[2, 0, 0, 8], 7).is_err());
        Ok(())
    }
}
