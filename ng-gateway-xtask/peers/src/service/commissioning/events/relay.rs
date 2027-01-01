//! Transparent private MMS relay. Capture complete upstream TPKTs between
//! activation and sealing for an independent scheduled-read audit.
use super::clock;
use anyhow::{ensure, Context, Error as AnyhowError, Result as AnyhowResult};
use std::{
    net::Ipv4Addr,
    pin::Pin,
    sync::{
        atomic::{AtomicBool, AtomicUsize, Ordering},
        Arc,
    },
    task::{ready, Context as TaskContext, Poll},
    time::Duration,
};
use tokio::{
    io::{
        self, AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, Error, ErrorKind as StdErrorKind,
        ReadBuf, Result as StdResult,
    },
    net::{
        tcp::{OwnedReadHalf, OwnedWriteHalf},
        TcpListener, TcpStream,
    },
    sync::oneshot::{self, Receiver, Sender},
    task::JoinHandle,
    time::{sleep, timeout},
};

const MAX_PACKETS: usize = 512;
const MAX_AUDIT_BYTES: usize = 1024 * 1024;

/// Parse just the fixed presentation prefix. A TSDU can span several
/// TPKTs. The independent reader validates the complete lengths and body.
fn content(bytes: &[u8], tag: u8) -> StdResult<&[u8]> {
    let invalid = || Error::new(StdErrorKind::InvalidData, "Invalid MMS prefix");
    let ([actual, length], rest) = bytes.split_first_chunk::<2>().ok_or_else(invalid)?;
    if *actual != tag {
        return Err(invalid());
    }
    match *length {
        0..=127 => Ok(rest),
        0x81..=0x83 => rest.get(usize::from(*length & 127)..).ok_or_else(invalid),
        _ => Err(invalid()),
    }
}

fn application(packet: &[u8]) -> StdResult<&[u8]> {
    let invalid = || Error::new(StdErrorKind::InvalidData, "Invalid MMS session or context");
    let body = packet[7..]
        .strip_prefix(&[1, 0, 1, 0])
        .ok_or_else(invalid)?;
    let fields = content(content(body, 0x61)?, 0x30)?;
    content(fields.strip_prefix(&[2, 1, 3]).ok_or_else(invalid)?, 0xa0)
}

/// The first complete report TPKT releases the waiter. Health traffic
/// remains in the full duplex transcripts and cannot supply this witness.
/// Retain at most one candidate TPKT and a fixed header for all other packets.
#[derive(Default)]
struct FirstFrame {
    first: Option<u64>,
    complete: Option<u64>,
    frame: Vec<u8>,
    observed: Option<Sender<()>>,
    prefix: [u8; 32],
    consumed: usize,
    collecting: bool,
    continuation: bool,
}

impl FirstFrame {
    fn record(&mut self, mut bytes: &[u8], at: u64, armed: bool) -> StdResult<usize> {
        let mut responses = 0;
        while !bytes.is_empty() {
            if self.consumed == 0 {
                self.collecting = armed && self.complete.is_none() && !self.continuation;
                if self.collecting {
                    self.first = Some(at);
                    self.frame.clear();
                }
            }
            let end = if self.consumed < 4 { 4 } else { self.length()? };
            let count = bytes.len().min(end - self.consumed);
            let (part, rest) = bytes.split_at(count);
            bytes = rest;
            if self.collecting {
                self.frame.extend_from_slice(part);
            }
            if self.consumed < self.prefix.len() {
                let prefix = &mut self.prefix[self.consumed..];
                let size = prefix.len().min(part.len());
                prefix[..size].copy_from_slice(&part[..size]);
            }
            self.consumed += count;
            if self.consumed < 4 || self.consumed < self.length()? {
                continue;
            }
            let final_packet = self.prefix[6] & 0x80 != 0;
            if self.prefix[4..6] != [2, 240] {
                return Err(Error::new(StdErrorKind::InvalidData, "Invalid COTP data"));
            }
            if !self.continuation {
                let head = &self.prefix[..self.consumed.min(self.prefix.len())];
                match application(head)?.first() {
                    Some(0xa1) if final_packet => responses += 1,
                    Some(0xa3) if self.collecting => self.release(at)?,
                    Some(0xa3) => {}
                    _ => {
                        return Err(Error::new(
                            StdErrorKind::InvalidData,
                            "Unexpected MMS service",
                        ))
                    }
                }
            }
            self.continuation = !final_packet;
            self.consumed = 0;
        }
        Ok(responses)
    }

    fn length(&self) -> StdResult<usize> {
        let size = usize::from(u16::from_be_bytes([self.prefix[2], self.prefix[3]]));
        if !self.prefix.starts_with(&[3, 0]) || size <= 7 {
            return Err(Error::new(StdErrorKind::InvalidData, "Bad MMS TPKT header"));
        }
        Ok(size)
    }

    fn release(&mut self, at: u64) -> StdResult<()> {
        let service = content(content(application(&self.frame)?, 0xa3)?, 0xa0)?;
        if !service.starts_with(b"\xa1\x05\x80\x03RPT\xa0") {
            return Err(Error::new(
                StdErrorKind::InvalidData,
                "Not an MMS information report",
            ));
        }
        self.complete = Some(at);
        if let Some(observer) = self.observed.take() {
            observer.send(()).map_err(|()| {
                Error::new(
                    StdErrorKind::BrokenPipe,
                    "Report observer retired before first report TPKT",
                )
            })?;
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

/// One bounded transcript for each side of Tokio's copy buffer. A read
/// or write can span arbitrary fractions of one or several TPKTs.
struct Transfer {
    before: u64,
    chunks: Vec<u8>,
}

impl Transfer {
    fn new() -> Self {
        Self {
            before: 0,
            chunks: Vec::with_capacity(MAX_AUDIT_BYTES),
        }
    }

    fn outside(&mut self, count: usize) -> StdResult<()> {
        if self.chunks.is_empty() {
            self.before = self
                .before
                .checked_add(count as u64)
                .ok_or_else(|| Error::new(StdErrorKind::InvalidData, "Relay position overflow"))?;
        }
        Ok(())
    }

    fn record(&mut self, bytes: &[u8], at: u64) -> StdResult<()> {
        if bytes.is_empty() {
            return Ok(());
        }
        if bytes.len() + 12 > MAX_AUDIT_BYTES - self.chunks.len() {
            return Err(Error::new(
                StdErrorKind::InvalidData,
                "MMS relay transcript overflow",
            ));
        }
        self.chunks.extend_from_slice(&at.to_le_bytes());
        self.chunks
            .extend_from_slice(&(bytes.len() as u32).to_le_bytes());
        self.chunks.extend_from_slice(bytes);
        Ok(())
    }
}

struct Forward {
    sink: OwnedWriteHalf,
    enabled: Arc<AtomicBool>,
    writes: Transfer,
}

impl AsyncWrite for Forward {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut TaskContext<'_>,
        buf: &[u8],
    ) -> Poll<StdResult<usize>> {
        let this = self.get_mut();
        let n = ready!(Pin::new(&mut this.sink).poll_write(cx, buf))?;
        if this.enabled.load(Ordering::Acquire) && n != 0 {
            this.writes.record(&buf[..n], clock())?;
        } else {
            this.writes.outside(n)?;
        }
        Poll::Ready(Ok(n))
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut TaskContext<'_>) -> Poll<StdResult<()>> {
        Pin::new(&mut self.get_mut().sink).poll_flush(cx)
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut TaskContext<'_>) -> Poll<StdResult<()>> {
        Pin::new(&mut self.get_mut().sink).poll_shutdown(cx)
    }
}

pub(super) struct FullChange {
    pub offset: u64,
    pub first: Vec<u8>,
    pub reads: Vec<u8>,
    pub writes: Vec<u8>,
}

struct Inbound {
    source: OwnedReadHalf,
    reads: Transfer,
    armed: Arc<AtomicBool>,
    enabled: Arc<AtomicBool>,
    pending: Arc<AtomicUsize>,
    first: FirstFrame,
}

impl AsyncRead for Inbound {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut TaskContext<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<StdResult<()>> {
        let this = self.get_mut();
        let offset = buf.filled().len();
        ready!(Pin::new(&mut this.source).poll_read(cx, buf))?;
        if this.enabled.load(Ordering::Acquire) && buf.filled().len() > offset {
            let at = clock();
            let bytes = &buf.filled()[offset..];
            let responses = this
                .first
                .record(bytes, at, this.armed.load(Ordering::Acquire))?;
            if responses != 0 {
                this.pending
                    .try_update(Ordering::AcqRel, Ordering::Acquire, |count| {
                        count.checked_sub(responses)
                    })
                    .map_err(|_| {
                        Error::new(StdErrorKind::InvalidData, "Unrequested MMS response")
                    })?;
            }
            this.reads.record(bytes, at)?;
        } else {
            this.reads.outside(buf.filled().len() - offset)?;
        }
        Poll::Ready(Ok(()))
    }
}

pub(super) struct Frames {
    pub requests: Vec<u8>,
    pub inbound: Option<FullChange>,
}

pub(super) struct Relay {
    pub port: u16,
    enabled: Arc<AtomicBool>,
    settled: Arc<AtomicBool>,
    pending: Arc<AtomicUsize>,
    stop: Sender<()>,
    first_frame: Option<Receiver<()>>,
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
        let pending = Arc::new(AtomicUsize::new(0));
        let outstanding = Arc::clone(&pending);
        let armed = Arc::new(AtomicBool::new(false));
        let first = Arc::clone(&armed);
        let (observed, first_frame) = oneshot::channel();
        let task = tokio::spawn(async move {
            let (client, remote) = listener.accept().await?;
            ensure!(remote.ip().is_loopback(), "Nonlocal MMS client");
            client.set_nodelay(true)?;
            let peer = TcpStream::connect((Ipv4Addr::LOCALHOST, service)).await?;
            peer.set_nodelay(true)?;
            let (mut send, sink) = client.into_split();
            let mut receive = Forward {
                sink,
                enabled: Arc::clone(&watch),
                writes: Transfer::new(),
            };
            let (source, mut station) = peer.into_split();
            let mut publisher = Inbound {
                source,
                reads: Transfer::new(),
                armed: first,
                enabled: Arc::clone(&watch),
                pending: Arc::clone(&outstanding),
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
                    send.read_exact(&mut buffer[4..size]).await?;
                    let observed = clock();
                    if capture {
                        count += 1;
                        ensure!(
                            count <= MAX_PACKETS && packets.len() + 8 + size <= MAX_AUDIT_BYTES,
                            "Unexpected MMS audit volume"
                        );
                        outstanding.fetch_add(1, Ordering::Release);
                        packets.extend_from_slice(&observed.to_le_bytes());
                        packets.extend_from_slice(&buffer[..size]);
                        if count.is_multiple_of(blocks) {
                            idle.store(true, Ordering::Release);
                        }
                    }
                    station.write_all(&buffer[..size]).await?;
                }
                Ok::<_, AnyhowError>(())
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
            ensure!(
                !publisher.armed.load(Ordering::Acquire),
                "MMS relay exited during full change"
            );
            let inbound = if publisher.first.complete.is_some() {
                ensure!(
                    publisher.reads.before == receive.writes.before,
                    "Relay armed with outstanding bytes"
                );
                Some(FullChange {
                    offset: publisher.reads.before,
                    first: publisher.first.encode()?,
                    reads: publisher.reads.chunks,
                    writes: receive.writes.chunks,
                })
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
            pending,
            stop,
            first_frame: Some(first_frame),
            task,
        })
    }

    pub fn arm(&self) -> AnyhowResult<()> {
        ensure!(
            self.first_frame.is_some()
                && self.enabled.load(Ordering::Acquire)
                && !self.armed.swap(true, Ordering::AcqRel),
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
            .context("Timed out waiting for the first report TPKT")?
            .context("MMS forwarding exited before the first report TPKT")
    }

    /// Seal before the next wave. The peer and both copy halves run on
    /// one current-thread runtime and cannot interleave in this call.
    pub fn finish_full_report(&self) -> AnyhowResult<()> {
        ensure!(
            self.first_frame.is_none() && self.armed.swap(false, Ordering::AcqRel),
            "Incomplete or repeated full-change settlement"
        );
        Ok(())
    }

    pub fn record(&self) {
        self.enabled.store(true, Ordering::Release);
    }

    /// Keep each sweep through the last response. The peer and relay share
    /// one current-thread runtime, with no yield between the check and sealing.
    pub async fn seal(&self) -> AnyhowResult<()> {
        timeout(Duration::from_secs(10), async {
            while !self.settled.load(Ordering::Acquire) || self.pending.load(Ordering::Acquire) != 0
            {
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
    use super::{
        oneshot::{self, error::TryRecvError},
        AnyhowResult, FirstFrame, Transfer, MAX_AUDIT_BYTES,
    };

    #[test]
    fn capture_overflow_cannot_erase_or_partially_append_a_write() -> AnyhowResult<()> {
        let mut trace = Transfer::new();
        trace.outside(23)?;
        trace.outside(5)?;
        trace.record(&[], 1)?;
        trace.record(&vec![5; MAX_AUDIT_BYTES - 12], 7)?;
        assert_eq!(trace.chunks.len(), MAX_AUDIT_BYTES);
        assert!(trace.record(&[9], 8).is_err());
        trace.outside(100)?;
        assert_eq!(trace.before, 28);
        assert_eq!(trace.chunks.len(), MAX_AUDIT_BYTES);
        assert_eq!(trace.chunks.last(), Some(&5));
        Ok(())
    }

    // Only the envelope is used by this wakeup observer. Full responses
    // and reports are checked by the independent transcript verifier.
    fn frame(tag: u8) -> Vec<u8> {
        let mut packet = vec![
            3, 0, 0, 0, 2, 240, 128, 1, 0, 1, 0, 0x61, 0, 0x30, 0, 2, 1, 3, 0xa0, 0, tag, 0,
        ];
        if tag == 0xa3 {
            packet.extend_from_slice(b"\xa0\x09\xa1\x05\x80\x03RPT\xa0\x00");
        }
        let size = u8::try_from(packet.len()).expect("short test frame");
        packet[3] = size;
        for at in [12_u8, 14, 19, 21] {
            packet[usize::from(at)] = size - at - 1;
        }
        packet
    }

    #[test]
    fn a_health_reply_cannot_start_report_settlement() -> AnyhowResult<()> {
        let (observed, mut wait) = oneshot::channel();
        let mut capture = FirstFrame {
            observed: Some(observed),
            ..FirstFrame::default()
        };
        let health = frame(0xa1);
        let report = frame(0xa3);
        capture.record(&report, 199, false)?;
        capture.record(&health[..8], 201, false)?;
        assert_eq!(
            capture.record(&[&health[8..], &report[..11]].concat(), 202, true)?,
            1
        );
        assert_eq!(wait.try_recv(), Err(TryRecvError::Empty));
        capture.record(&report[11..], 203, true)?;
        assert_eq!(wait.try_recv(), Ok(()));
        assert_eq!(capture.frame, report);
        assert_eq!((capture.first, capture.complete), (Some(202), Some(203)));
        Ok(())
    }

    #[test]
    fn a_continuation_or_unrelated_service_cannot_supply_the_first_report() -> AnyhowResult<()> {
        let mut prior = frame(0xa3);
        prior[6] = 0;
        let mut item = FirstFrame::default();
        item.record(&prior, 8, false)?;
        let next = frame(0xa3);
        item.record(&next, 10, true)?;
        assert!(item.complete.is_none());
        item.record(&next, 12, true)?;
        assert_eq!(item.complete, Some(12));
        let mut invalid = frame(0xa3);
        let at = invalid.len() - 3;
        invalid[at] = b'X';
        for message in [invalid, frame(0xa2), frame(0xa0)] {
            assert!(FirstFrame::default().record(&message, 10, true).is_err());
        }
        Ok(())
    }

    #[test]
    fn one_complete_packet_releases_the_observer_and_close_never_succeeds() -> AnyhowResult<()> {
        let (observed, mut wait) = oneshot::channel();
        let mut packet = FirstFrame {
            observed: Some(observed),
            ..FirstFrame::default()
        };
        let report = frame(0xa3);
        packet.record(&report[..6], 20, true)?;
        assert_eq!(wait.try_recv(), Err(TryRecvError::Empty));
        packet.record(&report[6..], 21, true)?;
        assert_eq!(wait.try_recv(), Ok(()));
        packet.record(&report, 22, true)?;
        assert_eq!(packet.complete, Some(21));
        let (gone, waiting) = oneshot::channel();
        drop(waiting);
        let mut lost = FirstFrame {
            observed: Some(gone),
            ..FirstFrame::default()
        };
        assert!(lost.record(&report, 23, true).is_err());
        Ok(())
    }

    #[test]
    fn only_the_first_frame_and_its_actual_read_boundaries_are_retained() -> AnyhowResult<()> {
        let first = frame(0xa3);
        let mut item = FirstFrame::default();
        item.record(&[], 5, true)?;
        item.record(&first[..1], 9, true)?;
        item.record(&first[1..6], 10, true)?;
        item.record(&[&first[6..], &first[..4]].concat(), 12, true)?;
        item.record(&first[4..], 16, true)?;
        assert_eq!(item.first, Some(9));
        assert_eq!(item.complete, Some(12));
        assert_eq!(item.frame, first);
        let mut partial = FirstFrame::default();
        partial.record(&first[..6], 1, true)?;
        assert!(partial.encode().is_err());
        assert!(FirstFrame::default()
            .record(&[3, 0, 0, 6], 5, true)
            .is_err());
        assert!(FirstFrame::default()
            .record(&[2, 0, 0, 8], 7, true)
            .is_err());
        Ok(())
    }
}
