//! Migrated legacy correlation/queue regressions plus real-poll ownership failures.

use super::*;
use bytes::Bytes;
use ng_proto_cjt188::{
    frame::{Control, Frame},
    identity::{Di, MeterType, Profile},
    record::{FixedUnit, Value},
    value::{Calendar, Decimal, State, Status, Unit},
};
use std::{error::Error as StdError, io};
use tokio::{
    io::{AsyncReadExt, DuplexStream},
    net::{TcpListener, TcpStream},
};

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

/// Admit complete original Table 10 records through the actual read-only TCP owner.
#[tokio::test]
async fn original_2018_heat_history_price_and_amount_round_trip_on_one_native_connection(
) -> TestResult {
    const CURRENT_HEAT: &[u8] = &[
        0x34, 0x12, 0, 0, 0x06, // settlement heat
        0x00, 0x05, 0, 0, 0x05, // current heat
        0x00, 0x10, 0, 0, 0x17, // power
        0x00, 0x25, 0x01, 0, 0x35, // flow rate
        0x45, 0x23, 0x01, 0, 0x2c, // cumulative flow
        0x25, 0x48, 0, 0x25, 0x01, 0xf0, // supply and signed return temperatures
        0x34, 0x12, 0, // hours
        0x56, 0x34, 0x12, 0x19, 0x11, 0x26, 0x20, // original meter calendar
        0x20, 0xa5, // two status octets
    ];
    const EXTENDED_HEAT: &[u8] = &[
        0x34, 0x12, 0, 0, 0x06, 0x50, 0x10, 0, 0, 0x0e, // settlement heat and cooling
        0x00, 0x05, 0, 0, 0x05, 0x25, 0x03, 0, 0, 0x0e, // current heat and cooling
        0x00, 0x10, 0, 0, 0x17, 0x00, 0x25, 0x01, 0, 0x35, // power and flow rate
        0x45, 0x23, 0x01, 0, 0x2c, // cumulative flow
        0x25, 0x48, 0, 0x25, 0x01, 0xf0, // temperatures
        0x30, 0x12, 0, 0x12, 0x08, 0, // fixed pressure in kPa
        0x34, 0x12, 0, // hours
        0x56, 0x34, 0x12, 0x19, 0x11, 0x26, 0x20, 0x20, 0xa5,
    ];
    const HEAT_HISTORY: &[u8] = &[
        0x34, 0x12, 0, 0, 0x06, 0x50, 0x10, 0, 0, 0x0e, 0x45, 0x23, 0x01, 0, 0x2c,
    ];
    const HEAT_FREEZE: &[u8] = &[
        0x56, 0x34, 0x12, 0x19, 0x11, 0x26, 0x20, 0x34, 0x12, 0, 0, 0x06, 0x50, 0x10, 0, 0,
        0x0e, // frozen heat and cooling
        0x00, 0x10, 0, 0, 0x17, 0x00, 0x25, 0x01, 0, 0x35, 0x45, 0x23, 0x01, 0, 0x2c, 0x25, 0x48,
        0, 0x25, 0x01, 0xf0, 0x30, 0x12, 0, 0x12, 0x08, 0,
    ];
    const PRICES: &[u8] = &[
        0x34, 0x12, 0, 0x30, 0, 0, 0x67, 0x15, 0, 0x50, 0, 0, 0x01, 0x20, 0,
    ];
    const AMOUNTS: &[u8] = &[
        0xff, 0x78, 0x56, 0x34, 0x12, 0x99, 0x99, 0x99, 0x99, 0x34, 0x12, 0, 0xf0, 0xff, 0xff,
    ];
    let cases = [
        (MeterType::HEAT, 0x901fu16, 0x2e, CURRENT_HEAT, 10),
        (MeterType::HEAT, 0x911f, 0x3e, EXTENDED_HEAT, 14),
        (MeterType::HEAT, 0xd202, 0x12, HEAT_HISTORY, 3),
        (MeterType::HEAT, 0xd302, 0x2f, HEAT_FREEZE, 10),
        (MeterType::COLD_WATER, 0x8102, 0x12, PRICES, 5),
        (MeterType::COLD_WATER, 0x8105, 0x12, AMOUNTS, 5),
    ];

    let listener = TcpListener::bind(("127.0.0.1", 0)).await?;
    let client = TcpStream::connect(listener.local_addr()?).await?;
    let (mut peer, _) = listener.accept().await?;
    let responder = tokio::spawn(async move {
        for (meter, di, length, payload, _) in cases {
            let mut request = [0u8; 16];
            peer.read_exact(&mut request).await?;
            let [low, high] = di.to_le_bytes();
            if request[1] != u8::from(meter) || request[9..13] != [0x01, 0x03, low, high] {
                return Err(io::Error::other("unexpected original meter Read request"));
            }
            // The peer forms the normal reply directly from the original wire table.
            let mut frame = request[..9].to_vec();
            frame.extend_from_slice(&[0x81, length, low, high, request[13]]);
            frame.extend_from_slice(payload);
            let checksum = frame.iter().copied().fold(0u8, u8::wrapping_add);
            frame.extend_from_slice(&[checksum, 0x16]);
            peer.write_all(&frame).await?;
        }
        if peer.read(&mut [0u8; 1]).await? != 0 {
            return Err(io::Error::other(
                "unexpected bytes after the original reads",
            ));
        }
        Ok::<(), io::Error>(())
    });

    let owner = MeterBus::with_stream(client, config(), CancellationToken::new())?;
    let mut records = Vec::with_capacity(cases.len());
    for (meter, di, length, payload, fields) in cases {
        assert_eq!(usize::from(length), payload.len() + 3);
        let read = Read::new(
            Profile::Standard2018,
            meter,
            "00000000000001".parse()?,
            Di(di),
        )?;
        let observation = owner
            .read(
                read,
                Instant::now() + Duration::from_secs(2),
                CancellationToken::new().into(),
            )
            .await?;
        assert_eq!(observation.record.schema().meter_type(), meter);
        assert_eq!(observation.record.schema().di(), Di(di));
        assert_eq!(observation.record.fields().len(), fields);
        records.push(observation.record);
    }
    owner.close().await?;
    tokio::time::timeout(Duration::from_secs(2), responder).await???;

    let [heat, extended, history, freeze, prices, amounts] = records.as_slice() else {
        return Err("the original six records were not admitted".into());
    };
    assert_eq!(
        heat.field("return_temp")
            .ok_or("missing return temperature")?
            .state,
        State::Present(Value::Decimal {
            number: Decimal {
                mantissa: -125,
                decimals: 2
            },
            unit: None,
        })
    );
    assert_eq!(
        heat.field("datetime")
            .ok_or("missing meter calendar")?
            .state,
        State::Present(Value::Calendar(Calendar {
            year: 2026,
            month: 11,
            day: 19,
            hour: 12,
            minute: 34,
            second: 56,
        }))
    );
    let pressure = extended
        .field("return_pressure")
        .ok_or("missing return pressure")?;
    assert_eq!(pressure.field.fixed_unit(), Some(FixedUnit::Kilopascal));
    assert_eq!(
        pressure.state,
        State::Present(Value::Decimal {
            number: Decimal {
                mantissa: 812,
                decimals: 2
            },
            unit: None,
        })
    );
    let energy = history
        .field("settlement_heat")
        .ok_or("missing settlement heat")?;
    let State::Present(Value::Decimal {
        number,
        unit: Some(unit),
    }) = energy.state
    else {
        return Err("the historical energy lost its transmitted unit".into());
    };
    assert_eq!(number.to_string(), "12.34");
    assert_eq!(unit, Unit::try_from(0x06)?);
    assert_eq!(unit.basis_factor(), (36_000_000, 1));
    let frozen = freeze
        .field("frozen_cooling")
        .ok_or("missing frozen cooling")?;
    assert_eq!(
        frozen.state,
        State::Present(Value::Decimal {
            number: Decimal {
                mantissa: 1050,
                decimals: 2
            },
            unit: Some(Unit::try_from(0x0e)?),
        })
    );
    assert_eq!(
        prices.field("price_3").ok_or("missing third price")?.state,
        State::Present(Value::Money(Decimal {
            mantissa: 2001,
            decimals: 2
        }))
    );
    assert_eq!(
        amounts
            .field("purchase_seq")
            .ok_or("missing binary sequence")?
            .state,
        State::Present(Value::Octet(255))
    );
    assert_eq!(
        amounts
            .field("remaining_amount")
            .ok_or("missing remaining amount")?
            .state,
        State::Present(Value::Money(Decimal {
            mantissa: -1234,
            decimals: 2
        }))
    );
    assert_eq!(
        amounts
            .field("status")
            .ok_or("missing two-octet status")?
            .state,
        State::Present(Value::Status(Status(65535)))
    );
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
                CancellationToken::new().into()
            )
            .await,
            Err(Error::Native(NativeError::Field { .. }))
        ));
        responder.await??;
        assert!(matches!(
            bus.read(
                read()?,
                Instant::now() + Duration::from_secs(1),
                CancellationToken::new().into()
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
                CancellationToken::new().into(),
            )
            .await
    });
    let serial = request(&mut peer).await?;
    assert_eq!(serial, 1);
    assert!(matches!(
        bus.read(
            read()?,
            Instant::now() + Duration::from_millis(20),
            CancellationToken::new().into()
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
                CancellationToken::new().into(),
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
                CancellationToken::new().into(),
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
            CancellationToken::new().into()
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
                CancellationToken::new().into(),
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
                CancellationToken::new().into(),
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
                CancellationToken::new().into(),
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
            CancellationToken::new().into()
        )
        .await,
        Err(Error::Retired)
    ));
    Ok(())
}
