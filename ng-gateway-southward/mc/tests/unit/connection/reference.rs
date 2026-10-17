//! Actual session I/O against an independent Mitsubishi-manual-based Python memory peer.

use super::*;
use crate::value_codec::McCodec;
use ng_gateway_sdk::{southward::types::DataType, value::NGValue};
use ng_proto_mc::{
    device::{Address, Addressing},
    frame::Format,
    planner::ReadStatus,
};
use std::{error::Error, io, process::Stdio, str::FromStr};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, BufReader},
    process::{Child, Command},
};

type TestResult = Result<(), Box<dyn Error + Send + Sync>>;

#[tokio::test]
#[ignore = "requires NG_MC_REFERENCE_PEER pointing to the independent vendor-manual Python peer"]
async fn vendor_peer_actual_collection_writes_long_services_rejection_and_joined_shutdown(
) -> TestResult {
    for (format, addressing) in [
        (Format::OneE, Addressing::Legacy),
        (Format::ThreeE, Addressing::Standard),
        (Format::FourE, Addressing::Standard),
        (Format::ThreeE, Addressing::Extended),
        (Format::FourE, Addressing::Extended),
    ] {
        let fixture = std::env::var("NG_MC_REFERENCE_PEER")?;
        let mut child: Child = Command::new("python3")
            .args(["-u", &fixture])
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .kill_on_drop(true)
            .spawn()?;
        let mut stdout = BufReader::new(child.stdout.take().ok_or("peer stdout is absent")?);
        let mut ready = String::new();
        tokio::time::timeout(Duration::from_secs(5), stdout.read_line(&mut ready)).await??;
        let metadata: serde_json::Value =
            serde_json::from_str(ready.strip_prefix("READY ").ok_or("peer was not ready")?)?;
        let port = u16::try_from(metadata["port"].as_u64().ok_or("peer port is absent")?)?;
        let output_owner = tokio::spawn(async move {
            let mut output = String::new();
            stdout
                .take(8 * 1024 * 1024)
                .read_to_string(&mut output)
                .await?;
            Ok::<_, io::Error>(output)
        });
        let config = Arc::new(ConnectionConfig {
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
        });
        let stream = tokio::net::TcpStream::connect(("127.0.0.1", port)).await?;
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
        tokio::time::timeout(Duration::from_secs(2), runner).await??;
        let pid = child.id().ok_or("independent peer already ended")?;
        let signal = Command::new("kill")
            .args(["-TERM", &pid.to_string()])
            .status()
            .await?;
        assert!(signal.success());
        assert!(tokio::time::timeout(Duration::from_secs(5), child.wait())
            .await??
            .success());
        let output = output_owner.await??;
        let final_line = output
            .lines()
            .find_map(|line| line.strip_prefix("FINAL "))
            .ok_or("peer final memory proof is absent")?;
        let final_memory: serde_json::Value = serde_json::from_str(final_line)?;
        assert_eq!(final_memory["d100"], 15);
        assert_eq!(final_memory["d120"], 65531);
        assert_eq!(final_memory["d121"], 200);
        assert_eq!(final_memory["activeConnections"], 0);
        if addressing == Addressing::Extended {
            assert_eq!(final_memory["lt0"], "04030201a26aad9b");
        }
        println!(
            "MC independent profile {format:?}/{addressing:?} PASS: {} requests; {final_line}",
            output
                .lines()
                .filter(|line| line.starts_with("EVENT "))
                .count()
        );
    }
    Ok(())
}
