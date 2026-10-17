//! Migrated legacy correlation/queue regressions plus real-poll ownership failures.

use super::*;
use bytes::Bytes;
use ng_proto_cjt188::{
    frame::{Control, Frame},
    identity::{Di, MeterType, Profile},
};
use std::{error::Error as StdError, io};
use tokio::io::{AsyncReadExt, DuplexStream};

type TestResult = Result<(), Box<dyn StdError>>;
fn config() -> Config {
    Config {
        wakeup_preamble: Vec::new(),
        idle: Duration::from_millis(30),
        noise_bytes: 16,
        pending_requests: 4,
    }
}
fn read() -> Result<Read, NativeError> {
    Read::new(
        Profile::Standard2018,
        MeterType::COLD_WATER,
        "00000000000001".parse()?,
        Di(0x901f),
    )
}
async fn request(peer: &mut DuplexStream) -> io::Result<u8> {
    let mut wire = [0u8; 16];
    peer.read_exact(&mut wire).await?;
    assert_eq!(&wire[9..13], &[1, 3, 0x1f, 0x90]);
    Ok(wire[13])
}
async fn response(peer: &mut DuplexStream, serial: u8, control: u8) -> TestResult {
    let mut data = vec![0x1f, 0x90, serial];
    data.extend_from_slice(&[
        0x34, 0x12, 0, 0, 0x2c, 0, 0, 0, 0, 0x2c, 0, 0, 0, 1, 1, 0x26, 0x20, 0, 0,
    ]);
    let frame = Frame {
        meter_type: MeterType::COLD_WATER,
        address: "00000000000001".parse()?,
        control: Control(control),
        data: Bytes::from(data),
    };
    peer.write_all(&frame.encode()?).await?;
    Ok(())
}
#[tokio::test]
async fn bad_sequence_or_d5_function_never_becomes_a_valid_read() -> TestResult {
    for bad_d5 in [false, true] {
        let (io, mut peer) = tokio::io::duplex(1024);
        let bus = MeterBus::with_stream(io, config(), CancellationToken::new())?;
        let responder = tokio::spawn(async move {
            let serial = request(&mut peer).await?;
            response(
                &mut peer,
                serial.wrapping_add(u8::from(!bad_d5)),
                if bad_d5 { 0xa1 } else { 0x81 },
            )
            .await
            .map_err(|error| io::Error::other(error.to_string()))
        });
        assert!(matches!(
            bus.read(
                read()?,
                Instant::now() + Duration::from_secs(1),
                CancellationToken::new()
            )
            .await,
            Err(Error::Native(NativeError::Field { .. }))
        ));
        responder.await??;
        assert!(matches!(
            bus.read(
                read()?,
                Instant::now() + Duration::from_secs(1),
                CancellationToken::new()
            )
            .await,
            Err(Error::Retired)
        ));
    }
    Ok(())
}
#[tokio::test]
async fn queued_read_expires_without_interleaving_or_getting_a_new_budget() -> TestResult {
    let (io, mut peer) = tokio::io::duplex(1024);
    let bus = Arc::new(MeterBus::with_stream(
        io,
        config(),
        CancellationToken::new(),
    )?);
    let first_bus = Arc::clone(&bus);
    let first = tokio::spawn(async move {
        first_bus
            .read(
                read().map_err(Error::from)?,
                Instant::now() + Duration::from_secs(1),
                CancellationToken::new(),
            )
            .await
    });
    let serial = request(&mut peer).await?;
    assert_eq!(serial, 1);
    assert!(matches!(
        bus.read(
            read()?,
            Instant::now() + Duration::from_millis(20),
            CancellationToken::new()
        )
        .await,
        Err(Error::AdmissionExpired)
    ));
    response(&mut peer, serial, 0x81).await?;
    assert_eq!(first.await??.record.fields().len(), 4);
    assert!(
        tokio::time::timeout(Duration::from_millis(40), peer.read_u8())
            .await
            .is_err()
    );
    let next_bus = Arc::clone(&bus);
    let next = tokio::spawn(async move {
        next_bus
            .read(
                read().map_err(Error::from)?,
                Instant::now() + Duration::from_secs(1),
                CancellationToken::new(),
            )
            .await
    });
    let serial = request(&mut peer).await?;
    assert_eq!(
        serial, 2,
        "expired queued work cannot allocate a native serial"
    );
    response(&mut peer, serial, 0x81).await?;
    next.await??;
    Ok(())
}
#[tokio::test]
async fn quiet_window_expiry_has_no_wire_effect_and_does_not_retire_idle_transport() -> TestResult {
    let (io, mut peer) = tokio::io::duplex(1024);
    let bus = Arc::new(MeterBus::with_stream(
        io,
        config(),
        CancellationToken::new(),
    )?);
    let first_bus = Arc::clone(&bus);
    let first = tokio::spawn(async move {
        first_bus
            .read(
                read().map_err(Error::from)?,
                Instant::now() + Duration::from_secs(1),
                CancellationToken::new(),
            )
            .await
    });
    let serial = request(&mut peer).await?;
    response(&mut peer, serial, 0x81).await?;
    first.await??;
    assert!(matches!(
        bus.read(
            read()?,
            Instant::now() + Duration::from_millis(5),
            CancellationToken::new()
        )
        .await,
        Err(Error::AdmissionExpired)
    ));
    assert!(
        tokio::time::timeout(Duration::from_millis(5), peer.read_u8())
            .await
            .is_err()
    );
    let next_bus = Arc::clone(&bus);
    let next = tokio::spawn(async move {
        next_bus
            .read(
                read().map_err(Error::from)?,
                Instant::now() + Duration::from_secs(1),
                CancellationToken::new(),
            )
            .await
    });
    let serial = request(&mut peer).await?;
    assert_eq!(serial, 2);
    response(&mut peer, serial, 0x81).await?;
    next.await??;
    Ok(())
}
#[tokio::test]
async fn owner_shutdown_cancels_active_read_and_join_closes_original_stream() -> TestResult {
    let (io, mut peer) = tokio::io::duplex(1024);
    let owner = CancellationToken::new();
    let bus = Arc::new(MeterBus::with_stream(io, config(), owner.clone())?);
    let active_bus = Arc::clone(&bus);
    let active = tokio::spawn(async move {
        active_bus
            .read(
                read().map_err(Error::from)?,
                Instant::now() + Duration::from_secs(10),
                CancellationToken::new(),
            )
            .await
    });
    request(&mut peer).await?;
    owner.cancel();
    tokio::time::timeout(Duration::from_secs(1), bus.close()).await??;
    assert!(matches!(active.await?, Err(Error::Cancelled)));
    assert_eq!(peer.read(&mut [0u8; 1]).await?, 0);
    Ok(())
}
#[tokio::test]
async fn dropped_active_future_retires_native_stream_instead_of_accepting_stale_reply() -> TestResult
{
    let (io, mut peer) = tokio::io::duplex(1024);
    let bus = Arc::new(MeterBus::with_stream(
        io,
        config(),
        CancellationToken::new(),
    )?);
    let active_bus = Arc::clone(&bus);
    let active = tokio::spawn(async move {
        active_bus
            .read(
                read().map_err(Error::from)?,
                Instant::now() + Duration::from_secs(10),
                CancellationToken::new(),
            )
            .await
    });
    request(&mut peer).await?;
    active.abort();
    assert!(active.await.is_err());
    assert_eq!(peer.read(&mut [0u8; 1]).await?, 0);
    assert!(matches!(
        bus.read(
            read()?,
            Instant::now() + Duration::from_secs(1),
            CancellationToken::new()
        )
        .await,
        Err(Error::Retired)
    ));
    Ok(())
}
