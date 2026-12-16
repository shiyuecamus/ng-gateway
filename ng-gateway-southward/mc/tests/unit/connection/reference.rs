//! Actual MC sessions with VirtualMelsecR and the limited manual 1E / long-record adapter.

use super::*;
use crate::value_codec::McCodec;
use ng_gateway_models::value::{data_type::DataType, NGValue};
use ng_gateway_test_support::peer::ScriptPeer;
use ng_proto_mc::{
    device::{Address, Addressing},
    frame::Format,
    planner::ReadStatus,
};
use serde_json::Value;
use std::{
    error::Error,
    io::{Error as IoError, Result as StdResult},
    process::Stdio,
    str::FromStr,
};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    net::{TcpListener, TcpStream},
    process::{Child, Command},
    task as tokio_task, time,
};

type TestResult = Result<(), Box<dyn Error + Send + Sync>>;

fn reference_config(format: Format, addressing: Addressing) -> Arc<ConnectionConfig> {
    Arc::new(ConnectionConfig {
        limits: Limits {
            format,
            addressing,
            frame_bytes: 256,
            batch_words: if format == Format::OneE { 128 } else { 960 },
            batch_bits: if format == Format::OneE { 256 } else { 7168 },
            random_read_items: 96,
            random_write_weight: 960,
            random_bit_items: 94,
            items: 4096,
            retained_bytes: 8 * 1024 * 1024,
            frames: 4096,
        },
        route: Route {
            network: 0,
            pc: 0xff,
            module_io: 0x03ff,
            station: 0,
        },
        monitoring_timer: 16,
        read_timeout: Duration::from_secs(2),
        write_timeout: Duration::from_secs(2),
        queue_items: 2,
        queue_bytes: 512,
    })
}

/// The peer handles only the original ordinary 4E batch word read of D100.
async fn receive_four_e_word(peer: &mut TcpStream, expected_serial: u16) -> StdResult<()> {
    let mut request = [0u8; 25];
    peer.read_exact(&mut request).await?;
    let [serial_low, serial_high] = expected_serial.to_le_bytes();
    let expected = [
        0x54,
        0,
        serial_low,
        serial_high,
        0,
        0,
        0,
        0xff,
        0xff,
        3,
        0,
        12,
        0,
        16,
        0,
        1,
        4,
        0,
        0,
        100,
        0,
        0,
        0xa8,
        1,
        0,
    ];
    if request != expected {
        return Err(IoError::other(format!(
            "unexpected original 4E word read at serial {expected_serial}"
        )));
    }
    Ok(())
}

/// Return one normal word for the independently qualified original request.
async fn reply_four_e_word(peer: &mut TcpStream, serial: u16, value: u16) -> StdResult<()> {
    let [serial_low, serial_high] = serial.to_le_bytes();
    let [value_low, value_high] = value.to_le_bytes();
    peer.write_all(&[
        0xd4,
        0,
        serial_low,
        serial_high,
        0,
        0,
        0,
        0xff,
        0xff,
        3,
        0,
        4,
        0,
        0,
        0,
        value_low,
        value_high,
    ])
    .await
}

async fn independent_four_e_word(peer: &mut TcpStream, serial: u16, value: u16) -> StdResult<()> {
    receive_four_e_word(peer, serial).await?;
    reply_four_e_word(peer, serial, value).await
}

/// Exhaust the original 4E wire space, close its TCP owner, then issue one fresh observation.
#[tokio::test]
async fn four_e_wire_serial_space_retires_the_tcp_owner_and_a_fresh_connection_starts_at_zero(
) -> TestResult {
    time::timeout(Duration::from_secs(45), async {
        let listener = TcpListener::bind(("127.0.0.1", 0)).await?;
        let address = listener.local_addr()?;
        let peer = tokio::spawn(async move {
            let (mut first, _) = listener.accept().await?;
            first.set_nodelay(true)?;
            for serial in 0..=u16::MAX {
                independent_four_e_word(&mut first, serial, serial).await?;
            }
            if first.read(&mut [0u8; 1]).await? != 0 {
                return Err(IoError::other("retired 4E connection wrote again"));
            }
            let (mut next, _) = listener.accept().await?;
            next.set_nodelay(true)?;
            independent_four_e_word(&mut next, 0, 0x1234).await?;
            if next.read(&mut [0u8; 1]).await? != 0 {
                return Err(IoError::other("fresh 4E owner did not close normally"));
            }
            Ok::<(), IoError>(())
        });
        let config = reference_config(Format::FourE, Addressing::Standard);
        let spec = [ReadSpec {
            address: Address::from_str("D100").map_err(configuration)?,
            value_bytes: 2,
        }];
        let cancel = CancellationToken::new();
        let stream = TcpStream::connect(address).await?;
        stream.set_nodelay(true)?;
        let (first, first_task) = Connection::with_stream(Arc::clone(&config), stream)?;
        let first_task = first_task.spawn();
        assert!(first.wait_for_active().await);
        for serial in 0..=u16::MAX {
            let result = first
                .read(&spec, Instant::now() + Duration::from_secs(2), &cancel)
                .await?;
            let [(item, received_at)] = result.as_slice() else {
                return Err("expected one original 4E result".into());
            };
            assert_eq!(item.status, ReadStatus::Success);
            assert!(received_at.is_some());
            assert_eq!(item.value.as_deref(), Some(serial.to_le_bytes().as_slice()));
        }
        first_task.await?;
        assert_eq!(*first.lifecycle().borrow(), ConnectionLifecycle::Closed);
        assert_eq!(first.slots.available_permits(), config.queue_items);
        assert_eq!(first.bytes.available_permits(), config.queue_bytes);
        assert_eq!(first.window.available_permits(), 1);
        let result = first
            .read(&spec, Instant::now() + Duration::from_secs(2), &cancel)
            .await?;
        let [(item, stamp)] = result.as_slice() else {
            return Err("expected one retired 4E result".into());
        };
        assert_eq!(item.status, ReadStatus::Unavailable);
        assert!(item.value.is_none() && stamp.is_none());

        let stream = TcpStream::connect(address).await?;
        stream.set_nodelay(true)?;
        let (next, next_task) = Connection::with_stream(config, stream)?;
        let next_task = next_task.spawn();
        assert!(next.wait_for_active().await);
        let result = next
            .read(&spec, Instant::now() + Duration::from_secs(2), &cancel)
            .await?;
        let [(item, received_at)] = result.as_slice() else {
            return Err("expected one fresh 4E result".into());
        };
        assert_eq!(item.status, ReadStatus::Success);
        assert_eq!(item.value.as_deref(), Some([0x34, 0x12].as_slice()));
        assert!(received_at.is_some());
        next.shutdown();
        next_task.await?;
        assert_eq!(*next.lifecycle().borrow(), ConnectionLifecycle::Closed);
        peer.await??;
        Ok::<(), Box<dyn Error + Send + Sync>>(())
    })
    .await??;
    Ok(())
}

/// A native byte wait can expire with count slots free, without consuming a wire serial.
#[tokio::test]
async fn nondefault_four_e_byte_admission_expires_before_wire_then_recovers() -> TestResult {
    time::timeout(Duration::from_secs(12), async {
        let listener = TcpListener::bind(("127.0.0.1", 0)).await?;
        let address = listener.local_addr()?;
        let (first_observed, first_request) = oneshot::channel();
        let (release_first, release) = oneshot::channel();
        let peer = tokio::spawn(async move {
            let (mut connection, _) = listener.accept().await?;
            connection.set_nodelay(true)?;
            receive_four_e_word(&mut connection, 0).await?;
            first_observed
                .send(())
                .map_err(|_| IoError::other("original request observer left"))?;
            release.await.map_err(IoError::other)?;
            reply_four_e_word(&mut connection, 0, 0x1111).await?;
            independent_four_e_word(&mut connection, 1, 0x2222).await?;
            independent_four_e_word(&mut connection, 2, 0x3333).await?;
            if connection.read(&mut [0u8; 1]).await? != 0 {
                return Err(IoError::other("unexpected request after native retirement"));
            }
            Ok::<(), IoError>(())
        });
        let mut config = reference_config(Format::FourE, Addressing::Standard);
        let limits = Arc::get_mut(&mut config).ok_or("reference configuration is shared")?;
        limits.limits.frame_bytes = 32;
        limits.queue_items = 8;
        limits.queue_bytes = 64;
        let stream = TcpStream::connect(address).await?;
        stream.set_nodelay(true)?;
        let (owner, task) = Connection::with_stream(config, stream)?;
        let runner = task.spawn();
        assert!(owner.wait_for_active().await);
        let spec = [ReadSpec {
            address: Address::from_str("D100").map_err(configuration)?,
            value_bytes: 2,
        }];
        let first_owner = Arc::clone(&owner);
        let first_deadline = Instant::now() + Duration::from_secs(3);
        let first = tokio::spawn(async move {
            first_owner
                .read(&spec, first_deadline, CancellationToken::new())
                .await
        });
        first_request.await?;
        let second_owner = Arc::clone(&owner);
        let second_deadline = Instant::now() + Duration::from_secs(3);
        let second = tokio::spawn(async move {
            second_owner
                .read(&spec, second_deadline, CancellationToken::new())
                .await
        });
        time::timeout(Duration::from_secs(1), async {
            while owner.bytes.available_permits() != 14 {
                tokio_task::yield_now().await;
            }
        })
        .await?;
        assert_eq!(owner.slots.available_permits(), 6);
        assert_eq!(owner.window.available_permits(), 0);
        let blocked_deadline = Instant::now() + Duration::from_millis(75);
        let denied = owner
            .read(&spec, blocked_deadline, CancellationToken::new())
            .await?;
        let [(result, received_at)] = denied.as_slice() else {
            return Err("expected the original timed-out word result".into());
        };
        assert!(Instant::now() >= blocked_deadline);
        assert_eq!(result.status, ReadStatus::Unavailable);
        assert!(result.value.is_none() && received_at.is_none());
        assert_eq!(owner.slots.available_permits(), 6);
        assert_eq!(owner.bytes.available_permits(), 14);
        release_first
            .send(())
            .map_err(|_| "original peer retired early")?;
        let first = first.await??;
        let second = second.await??;
        let third = owner
            .read(
                &spec,
                Instant::now() + Duration::from_secs(2),
                CancellationToken::new(),
            )
            .await?;
        for (result, value) in [(first, 0x11), (second, 0x22), (third, 0x33)] {
            let [(item, received_at)] = result.as_slice() else {
                return Err("expected one complete original word result".into());
            };
            assert_eq!(item.status, ReadStatus::Success);
            assert!(received_at.is_some());
            assert_eq!(item.value.as_deref(), Some([value, value].as_slice()));
        }
        owner.shutdown();
        runner.await?;
        peer.await??;
        assert_eq!(*owner.lifecycle().borrow(), ConnectionLifecycle::Closed);
        assert_eq!(owner.slots.available_permits(), 8);
        assert_eq!(owner.bytes.available_permits(), 64);
        assert_eq!(owner.window.available_permits(), 1);
        Ok::<(), Box<dyn Error + Send + Sync>>(())
    })
    .await??;
    Ok(())
}

#[tokio::test]
#[ignore = "requires the source-pinned MC server and bounded 1E reference"]
async fn vendor_peer_actual_collection_writes_long_services_rejection_and_joined_shutdown(
) -> TestResult {
    for (format, addressing) in [
        (Format::OneE, Addressing::Legacy),
        (Format::ThreeE, Addressing::Standard),
        (Format::FourE, Addressing::Standard),
        (Format::ThreeE, Addressing::Extended),
        (Format::FourE, Addressing::Extended),
    ] {
        let family = match format {
            Format::OneE => "1e",
            Format::ThreeE => "3e",
            Format::FourE => "4e",
        };
        let mut child: Child = Command::from(ScriptPeer::Mc.command(env!("CARGO_MANIFEST_DIR"))?)
            .args(["--frame", family])
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .kill_on_drop(true)
            .spawn()?;
        let mut stdout = BufReader::new(child.stdout.take().ok_or("peer stdout is absent")?);
        let mut ready = String::new();
        time::timeout(Duration::from_secs(5), stdout.read_line(&mut ready)).await??;
        let metadata: Value =
            serde_json::from_str(ready.strip_prefix("READY ").ok_or("peer was not ready")?)?;
        let port = u16::try_from(metadata["port"].as_u64().ok_or("peer port is absent")?)?;
        let output_owner = tokio::spawn(async move {
            let mut output = String::new();
            stdout
                .take(8 * 1024 * 1024)
                .read_to_string(&mut output)
                .await?;
            Ok::<_, IoError>(output)
        });
        let config = reference_config(format, addressing);
        let stream = TcpStream::connect(("127.0.0.1", port)).await?;
        let (session, event_loop) = Connection::with_stream(config, stream)?;
        let runner = event_loop.spawn();
        assert!(session.wait_for_active().await);
        let mut typed = vec![
            ("D100", DataType::UInt16, None),
            ("D110", DataType::Float32, None),
            ("D120", DataType::Int8, None),
            ("D121", DataType::UInt8, None),
            ("D130", DataType::String, Some(4)),
            ("M100", DataType::Boolean, None),
            ("D100.2", DataType::Boolean, None),
        ];
        if addressing == Addressing::Extended {
            typed.extend([
                ("LTN0", DataType::UInt32, None),
                ("LTS0", DataType::Boolean, None),
                ("LTC0", DataType::Boolean, None),
                ("LCN0", DataType::UInt32, None),
                ("LZ0", DataType::UInt32, None),
            ]);
        }
        let specs = typed
            .iter()
            .map(|(text, data_type, length)| {
                let address = Address::from_str(text).map_err(configuration)?;
                Ok(ReadSpec {
                    address,
                    value_bytes: McCodec::value_bytes(address, *data_type, *length)?,
                })
            })
            .collect::<DriverResult<Vec<_>>>()?;
        let result = session
            .read(
                &specs,
                Instant::now() + Duration::from_secs(2),
                CancellationToken::new(),
            )
            .await?;
        let mut values = Vec::new();
        for ((result, received_at), (address, (_, data_type, length))) in result
            .into_iter()
            .zip(specs.iter().map(|spec| spec.address).zip(&typed))
        {
            assert_eq!(result.status, ReadStatus::Success, "{format:?}/{address:?}");
            assert!(received_at.is_some());
            values.push(McCodec::decode(
                address,
                *data_type,
                *length,
                &result.value.ok_or("native value is absent")?,
            )?);
        }
        assert_eq!(
            values[..7],
            [
                NGValue::UInt16(0x1234),
                NGValue::Float32(12.5),
                NGValue::Int8(-2),
                NGValue::UInt8(254),
                NGValue::String("abc".into()),
                NGValue::Boolean(true),
                NGValue::Boolean(true)
            ]
        );
        if addressing == Addressing::Extended {
            assert_eq!(
                values[7..],
                [
                    NGValue::UInt32(0x12345678),
                    NGValue::Boolean(true),
                    NGValue::Boolean(true),
                    NGValue::UInt32(0x2468ace0),
                    NGValue::UInt32(0x01020304)
                ]
            );
        }
        let mut values = vec![
            ("D100", DataType::UInt16, None, NGValue::UInt16(15)),
            ("D120", DataType::Int8, None, NGValue::Int8(-5)),
            ("D121", DataType::UInt8, None, NGValue::UInt8(200)),
            (
                "D130",
                DataType::String,
                Some(4),
                NGValue::String("go".into()),
            ),
            ("M100", DataType::Boolean, None, NGValue::Boolean(false)),
        ];
        if addressing == Addressing::Extended {
            values.extend([
                ("LTN0", DataType::UInt32, None, NGValue::UInt32(0x01020304)),
                ("LTC0", DataType::Boolean, None, NGValue::Boolean(false)),
            ]);
        }
        let writes = values
            .iter()
            .map(|(text, data_type, length, value)| {
                let address = Address::from_str(text).map_err(configuration)?;
                Ok(WriteSpec {
                    address,
                    value: McCodec::encode(address, *data_type, *length, value)?,
                })
            })
            .collect::<DriverResult<Vec<_>>>()?;
        let report = session
            .send_prepared_writes(
                session.prepare_writes(&writes)?,
                Instant::now() + Duration::from_secs(2),
                CancellationToken::new(),
            )
            .await;
        assert!(report
            .frames
            .iter()
            .all(|frame| matches!(frame, WriteFrameResult::Acknowledged)));
        let written_specs = writes
            .iter()
            .map(|spec| ReadSpec {
                address: spec.address,
                value_bytes: spec.value.len() as u16,
            })
            .collect::<Vec<_>>();
        let readback = session
            .read(
                &written_specs,
                Instant::now() + Duration::from_secs(2),
                CancellationToken::new(),
            )
            .await?;
        for ((readback, _), write) in readback.into_iter().zip(&writes) {
            assert_eq!(readback.status, ReadStatus::Success);
            assert_eq!(readback.value.as_ref(), Some(&write.value));
        }
        let rejected = session
            .send_prepared_writes(
                session.prepare_writes(&[WriteSpec {
                    address: "D9999".parse()?,
                    value: Bytes::from_static(&[1, 0]),
                }])?,
                Instant::now() + Duration::from_secs(2),
                CancellationToken::new(),
            )
            .await;
        assert!(matches!(
            rejected.frames.as_slice(),
            [WriteFrameResult::Rejected { .. }]
        ));
        session.shutdown();
        time::timeout(Duration::from_secs(2), runner).await??;
        let pid = child.id().ok_or("independent peer already ended")?;
        let signal = Command::new("kill")
            .args(["-TERM", &pid.to_string()])
            .status()
            .await?;
        assert!(signal.success());
        assert!(time::timeout(Duration::from_secs(5), child.wait())
            .await??
            .success());
        let output = output_owner.await??;
        let records = output
            .lines()
            .filter_map(|line| line.strip_prefix("EVENT "))
            .map(serde_json::from_str::<Value>)
            .collect::<Result<Vec<_>, _>>()?;
        assert!(!records.is_empty());
        assert!(records.iter().all(|row| row["family"] == family
            && row["requestHex"]
                .as_str()
                .is_some_and(|raw| !raw.is_empty())
            && row["responseHex"]
                .as_str()
                .is_some_and(|raw| !raw.is_empty())));
        assert_eq!(records.iter().filter(|row| row["status"] != 0).count(), 1);
        assert!(records
            .iter()
            .any(|row| row["command"] == 0x0401 && row["status"] == 0));
        assert!(records.iter().any(
            |row| matches!(row["command"].as_u64(), Some(0x1401 | 0x1402)) && row["status"] == 0
        ));
        if format != Format::OneE {
            assert!(records
                .iter()
                .any(|row| row["implementation"] == "virtualmelsecr" && row["status"] == 0));
        }
        let final_line = output
            .lines()
            .find_map(|line| line.strip_prefix("FINAL "))
            .ok_or("peer final memory proof is absent")?;
        let final_memory: Value = serde_json::from_str(final_line)?;
        assert_eq!(final_memory["d100"], 15);
        assert_eq!(final_memory["d120"], 65531);
        assert_eq!(final_memory["d121"], 200);
        assert_eq!(final_memory["activeConnections"], 0);
        if addressing == Addressing::Extended {
            assert_eq!(final_memory["lt0"], "04030201a26aad9b");
        }
        println!(
            "MC independent profile {format:?}/{addressing:?} PASS: {} requests; {final_line}",
            records.len()
        );
    }
    Ok(())
}
