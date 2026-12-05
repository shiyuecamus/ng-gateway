//! Original regression journeys migrate with the actual bus owner.

use super::{Bus, Config, MeterBus};
use crate::{error::Error, framing::Framing};
use bytes::Bytes;
use futures::{SinkExt, StreamExt};
use ng_proto_dlt645::{
    address::Address,
    control::{Control, Version},
    di::Di,
    frame::Frame,
    read::Limits,
    request::{Request, Security},
};
use std::{
    error::Error as StdError,
    io::Result as StdResult,
    pin::Pin,
    sync::{
        atomic::{AtomicUsize, Ordering},
        Arc,
    },
    task::{Context, Poll},
    thread,
    time::{Duration, Instant},
};
use tokio::{
    io::{self as tokio_io, AsyncRead, AsyncReadExt, AsyncWrite, ReadBuf},
    time,
};
use tokio_util::{codec::Framed, sync::CancellationToken};

fn config(version: Version) -> Config {
    Config {
        version,
        wakeup_preamble: Vec::new(),
        response: Limits {
            frames: 8,
            bytes: 1600,
        },
        noise_bytes: 1024,
        pending_requests: 32,
    }
}
fn security() -> Security {
    Security {
        password: [0; 4],
        operator: [0; 4],
    }
}

/// An intentionally slow ready writer exposes repeated writes inside one future poll.
struct SlowReadyWriter(Arc<AtomicUsize>);
impl AsyncRead for SlowReadyWriter {
    fn poll_read(
        self: Pin<&mut Self>,
        _: &mut Context<'_>,
        _: &mut ReadBuf<'_>,
    ) -> Poll<StdResult<()>> {
        Poll::Pending
    }
}
impl AsyncWrite for SlowReadyWriter {
    fn poll_write(self: Pin<&mut Self>, _: &mut Context<'_>, _: &[u8]) -> Poll<StdResult<usize>> {
        thread::sleep(Duration::from_millis(15));
        self.0.fetch_add(1, Ordering::AcqRel);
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
async fn original_write_deadline_fences_every_ready_poll_instead_of_only_the_outer_future(
) -> Result<(), Box<dyn StdError>> {
    let written = Arc::new(AtomicUsize::new(0));
    let bus = MeterBus::with_stream(
        SlowReadyWriter(Arc::clone(&written)),
        config(Version::V1997),
    )?;
    let request = Request::clear_maximum(Version::V1997, "000000000001".parse()?, security())?;
    assert!(matches!(
        bus.control(
            request,
            Instant::now() + Duration::from_millis(10),
            CancellationToken::new()
        )
        .await,
        Err(Error::Timeout(_))
    ));
    assert_eq!(
        written.load(Ordering::Acquire),
        1,
        "no later poll may transfer any byte after original expiry"
    );
    bus.close().await?;
    Ok(())
}

#[tokio::test]
async fn a_waiting_control_expires_unsent_while_the_original_reader_keeps_the_whole_bus(
) -> Result<(), Box<dyn StdError>> {
    let (transport, peer) = tokio_io::duplex(1024);
    let bus = MeterBus::with_stream(transport, config(Version::V2007))?;
    let address = "000000000001".parse()?;
    let request = Request::write(Version::V2007, address, Di(1), &[1], security())?;
    let reader = bus.read(
        address,
        Di(1),
        Instant::now() + Duration::from_millis(100),
        CancellationToken::new().into(),
    );
    let contender = async {
        let mut peer = Framed::new(peer, Framing::new(Version::V2007, 1024));
        let original = peer.next().await.ok_or("missing owned read")??;
        assert_eq!(original.control.0, 0x11);
        assert!(matches!(
            bus.control(
                request,
                Instant::now() + Duration::from_millis(20),
                CancellationToken::new()
            )
            .await,
            Err(Error::NotSent(_))
        ));
        assert!(
            time::timeout(Duration::from_millis(30), peer.next())
                .await
                .is_err(),
            "queued control must emit zero bytes"
        );
        Ok::<_, Box<dyn StdError>>(())
    };
    let (read, contender) = tokio::join!(reader, contender);
    contender?;
    assert!(read.is_err());
    bus.close().await?;
    Ok(())
}

#[tokio::test]
async fn logical_read_sends_the_original_version_followup_and_retains_one_value(
) -> Result<(), Box<dyn StdError>> {
    for version in [Version::V1997, Version::V2007] {
        let address = "000000000001".parse::<Address>()?;
        let (initial, follow, di, data, next_data) = if version == Version::V1997 {
            (
                0x01,
                0x02,
                Di(0x9010),
                vec![0x10, 0x90, 0x34],
                vec![0x10, 0x90, 0x12],
            )
        } else {
            (
                0x11,
                0x12,
                Di(0x02010100),
                vec![0, 1, 1, 2, 0x34],
                vec![0, 1, 1, 2, 0x12, 1],
            )
        };
        let (transport, peer) = tokio_io::duplex(1024);
        let bus = MeterBus::with_stream(transport, config(version))?;
        let server = async {
            let mut peer = Framed::new(peer, Framing::new(version, 1024));
            let first = peer.next().await.ok_or("missing initial read")??;
            assert_eq!(first.control.0, initial);
            peer.send(Frame {
                address,
                control: Control(initial | 0xa0),
                data: Bytes::from(data),
            })
            .await?;
            let next = time::timeout(Duration::from_millis(100), peer.next())
                .await?
                .ok_or("missing continuation request")??;
            assert_eq!(next.control.0, follow);
            if version == Version::V2007 {
                assert_eq!(next.data.as_ref(), [0, 1, 1, 2, 1]);
            } else {
                assert_eq!(next.data.as_ref(), [0x10, 0x90]);
            }
            peer.send(Frame {
                address,
                control: Control(follow | 0x80),
                data: Bytes::from(next_data),
            })
            .await?;
            Ok::<_, Box<dyn StdError>>(())
        };
        let (result, server) = tokio::join!(
            bus.read(
                address,
                di,
                Instant::now() + Duration::from_secs(1),
                CancellationToken::new().into()
            ),
            server
        );
        server?;
        assert_eq!(result?.data.as_ref(), [0x34, 0x12]);
        bus.close().await?;
    }
    Ok(())
}

#[tokio::test]
async fn control_timeout_drops_partial_transport_and_later_reads_cannot_flush_it(
) -> Result<(), Box<dyn StdError>> {
    let (transport, mut peer) = tokio_io::duplex(1);
    let bus = Arc::new(MeterBus::with_stream(transport, config(Version::V2007))?);
    let address = "000000000001".parse()?;
    let request = Request::write(Version::V2007, address, Di(1), &[1, 2], security())?;
    let result = bus
        .control(
            request,
            Instant::now() + Duration::from_millis(100),
            CancellationToken::new(),
        )
        .await;
    assert!(matches!(result, Err(Error::Timeout(_))));
    let mut bytes = Vec::new();
    time::timeout(Duration::from_secs(1), peer.read_to_end(&mut bytes)).await??;
    assert_eq!(
        bytes.len(),
        1,
        "only the prefix before original expiry reaches the wire"
    );
    assert!(bus
        .read(
            address,
            Di(1),
            Instant::now() + Duration::from_secs(1),
            CancellationToken::new().into()
        )
        .await
        .is_err());
    bus.close().await?;
    Ok(())
}

#[tokio::test]
async fn a_send_only_control_returns_transport_evidence_without_service_acceptance(
) -> Result<(), Box<dyn StdError>> {
    let (transport, mut peer) = tokio_io::duplex(1024);
    let bus = MeterBus::with_stream(transport, config(Version::V1997))?;
    let request = Request::clear_maximum(Version::V1997, "000000000001".parse()?, security())?;
    let expected = request.wire().len();
    assert!(
        !bus.control(
            request,
            Instant::now() + Duration::from_secs(1),
            CancellationToken::new()
        )
        .await?
    );
    let mut bytes = vec![0; expected];
    peer.read_exact(&mut bytes).await?;
    assert_eq!(bytes[8], 0x10);
    bus.close().await?;
    Ok(())
}

#[tokio::test]
async fn cancelled_queued_control_proves_zero_bytes_and_does_not_poison_idle_transport(
) -> Result<(), Box<dyn StdError>> {
    let (transport, mut peer) = tokio_io::duplex(1024);
    let bus = MeterBus::with_stream(transport, config(Version::V1997))?;
    let request = Request::clear_maximum(Version::V1997, "000000000001".parse()?, security())?;
    let cancelled = CancellationToken::new();
    cancelled.cancel();
    assert!(matches!(
        bus.control(
            request.clone(),
            Instant::now() + Duration::from_secs(1),
            cancelled
        )
        .await,
        Err(Error::NotSent(_))
    ));
    assert!(time::timeout(Duration::from_millis(20), peer.read_u8())
        .await
        .is_err());
    assert!(
        !bus.control(
            request,
            Instant::now() + Duration::from_secs(1),
            CancellationToken::new()
        )
        .await?
    );
    bus.close().await?;
    Ok(())
}
