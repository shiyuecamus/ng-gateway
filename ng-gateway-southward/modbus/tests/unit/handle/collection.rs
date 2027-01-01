use super::ModbusHandle;
use crate::{
    connection::Connection,
    types::{Endianness, ModbusChannel, ModbusDevice, ModbusFunctionCode, ModbusPoint},
};
use ng_gateway_models::{
    collection::{CollectionPlanCacheKey, SessionCapabilities},
    generation::{ActivationGeneration, ConfigEpoch, SessionEpoch, SessionGeneration},
    sample::QualityValidity,
    value::{data_type::DataType, NGValue},
};
use ng_gateway_sdk::{
    admission::ByteBudget,
    collection::{plan::CollectionPlan, CollectionContext, CollectionIdentity, CollectionOutcome},
    error::{DriverError, DriverResult},
    ingress::IngressGeneration,
    northward::NorthwardData,
    southward::{
        model::ConnectionPolicy,
        supervised::SouthwardHandle,
        types::{AccessMode, CollectionType, DataPointType, ReportType, Status},
        CollectItem, RuntimeDevice, RuntimePoint,
    },
    transform::Transform,
};

use std::{
    error::Error,
    io::{Error as IoError, Result as StdResult},
    sync::Arc,
    time::{Duration, Instant},
};
use tokio::{
    io::{self as tokio_io, AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, DuplexStream},
    net::{TcpListener, TcpStream},
    time,
};
use tokio_util::sync::CancellationToken;

fn fixture(
    byte_order: Endianness,
    word_order: Endianness,
) -> Result<(ModbusHandle, Arc<ModbusDevice>, DuplexStream), Box<dyn Error>> {
    let channel = ModbusChannel {
        id: 1,
        name: "native-collection".into(),
        driver_id: 1,
        collection_type: CollectionType::Collection,
        report_type: ReportType::Always,
        period: Some(1000),
        status: Status::Enabled,
        connection_policy: ConnectionPolicy::default(),
        config: serde_json::from_value(serde_json::json!({
            "connection":{"kind":"tcp","host":"127.0.0.1","port":1},
            "byteOrder":byte_order,"wordOrder":word_order,
            "maxBatchRegisters":125,"maxGapRegisters":0,
        }))?,
    };
    let handle = ModbusHandle::new(Arc::new(channel));
    let (stream, peer) = tokio_io::duplex(4096);
    handle.attach(Arc::new(Connection::tcp(
        stream,
        CancellationToken::new(),
        32,
        32 * 1024 * 1024,
        None,
    )));
    let device = Arc::new(ModbusDevice {
        id: 1,
        channel_id: 1,
        device_name: "native-collection".into(),
        device_type: "test".into(),
        status: Status::Enabled,
        slave_id: 1,
    });
    Ok((handle, device, peer))
}

fn point(id: i32, address: u16, quantity: u16, data_type: DataType) -> ModbusPoint {
    ModbusPoint {
        id,
        device_id: 1,
        name: format!("p{id}"),
        key: format!("p{id}"),
        r#type: DataPointType::Telemetry,
        data_type,
        access_mode: AccessMode::Read,
        unit: None,
        min_value: None,
        max_value: None,
        transform: Transform::default(),
        function_code: ModbusFunctionCode::ReadHoldingRegisters,
        address,
        quantity,
    }
}

fn items(device: Arc<ModbusDevice>, points: Vec<ModbusPoint>) -> Vec<CollectItem> {
    vec![(
        device as Arc<dyn RuntimeDevice>,
        points
            .into_iter()
            .map(|point| Arc::new(point) as Arc<dyn RuntimePoint>)
            .collect(),
    )]
}

fn context(items: &[CollectItem]) -> Result<CollectionContext, Box<dyn Error>> {
    Ok(CollectionContext::new(
        CollectionIdentity {
            generation: IngressGeneration {
                config_epoch: ConfigEpoch::initial(),
                session_epoch: SessionEpoch::initial(),
            },
            attempt: 1,
        },
        CollectionPlan::from_items(items, {
            let root = ByteBudget::control_bytes().expect("test root layout");
            ByteBudget::try_new(
                root.checked_add(16 * 1024 * 1024)
                    .expect("test quota total"),
            )
            .expect("test budget admission")
        })?,
        Instant::now() + Duration::from_millis(500),
        CancellationToken::new(),
    )?)
}

async fn collect_compiled(
    handle: &ModbusHandle,
    items: &[CollectItem],
    context: CollectionContext,
) -> DriverResult<CollectionOutcome> {
    let caps = handle
        .session_capabilities()
        .unwrap_or_else(SessionCapabilities::static_default);
    let key = CollectionPlanCacheKey {
        activation_generation: ActivationGeneration::initial(),
        session_generation: SessionGeneration::initial(),
        capabilities: caps,
        concurrency_profile: 1,
    };
    let root = ByteBudget::control_bytes().expect("test root layout");
    let budget = ByteBudget::try_new(root.checked_add(1024 * 1024).expect("test quota total"))
        .expect("test budget admission");
    let compiled = handle.compile_collection_plan(items, context.plan(), key, &budget)?;
    handle.execute_compiled_plan(&compiled, context).await
}

async fn request<T: AsyncRead + Unpin>(peer: &mut T) -> StdResult<[u8; 12]> {
    let mut bytes = [0; 12];
    peer.read_exact(&mut bytes).await?;
    Ok(bytes)
}

async fn respond<T: AsyncWrite + Unpin>(
    peer: &mut T,
    request: &[u8; 12],
    pdu: &[u8],
) -> StdResult<()> {
    let mut response = Vec::from(&request[..4]);
    response.extend_from_slice(
        &u16::try_from(pdu.len() + 1)
            .map_err(IoError::other)?
            .to_be_bytes(),
    );
    response.push(request[6]);
    response.extend_from_slice(pdu);
    peer.write_all(&response).await
}

async fn attach_loopback(
    handle: &ModbusHandle,
    listener: &TcpListener,
) -> StdResult<(Arc<Connection>, TcpStream)> {
    let stream = TcpStream::connect(listener.local_addr()?).await?;
    let (peer, _) = listener.accept().await?;
    let owner = Arc::new(Connection::tcp(
        stream,
        CancellationToken::new(),
        8,
        64 * 1024,
        None,
    ));
    handle.attach(Arc::clone(&owner));
    Ok((owner, peer))
}

/// Real TCP distinguishes bad identities from a qualified exception and a new owner.
#[tokio::test]
async fn tcp_mismatches_and_partial_adu_retire_owner_but_matched_exception_can_recover(
) -> Result<(), Box<dyn Error>> {
    let (handle, device, unused) = fixture(Endianness::BigEndian, Endianness::BigEndian)?;
    drop(unused);
    let items = items(device, vec![point(1, 10, 1, DataType::UInt16)]);
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    for mode in ["transaction", "unit", "function", "partial"] {
        let (owner, mut peer) = attach_loopback(&handle, &listener).await?;
        let server = async {
            let mut original = request(&mut peer).await?;
            assert_eq!(&original[2..], &[0, 0, 0, 6, 1, 3, 0, 10, 0, 1]);
            match mode {
                "transaction" => {
                    original[1] ^= 1;
                    respond(&mut peer, &original, &[3, 2, 0x12, 0x34]).await?;
                }
                "unit" => {
                    original[6] = 2;
                    respond(&mut peer, &original, &[3, 2, 0x12, 0x34]).await?;
                }
                "function" => respond(&mut peer, &original, &[4, 2, 0x12, 0x34]).await?,
                _ => {
                    peer.write_all(&[original[0], original[1], 0, 0, 0, 5, 1, 3, 2, 0x12])
                        .await?;
                    peer.shutdown().await?;
                }
            }
            Ok::<_, IoError>(peer)
        };
        let context = context(&items)?;
        let (result, peer) = time::timeout(Duration::from_secs(3), async {
            tokio::join!(collect_compiled(&handle, &items, context), server)
        })
        .await?;
        let mut peer = peer?;
        assert!(
            matches!(result, Err(DriverError::ExecutionError(_))),
            "accepted {mode} response"
        );
        assert!(owner.cancellation().is_cancelled() && !owner.available().await);
        assert_eq!(
            time::timeout(Duration::from_secs(2), peer.read(&mut [0; 1])).await??,
            0
        );
    }

    let (owner, mut peer) = attach_loopback(&handle, &listener).await?;
    let server = async {
        let first = request(&mut peer).await?;
        respond(&mut peer, &first, &[0x83, 2]).await?;
        let second = request(&mut peer).await?;
        assert_ne!(&first[..2], &second[..2]);
        assert_eq!(&first[2..], &second[2..]);
        respond(&mut peer, &second, &[3, 2, 0x12, 0x34]).await?;
        Ok::<_, IoError>(peer)
    };
    let caller = async {
        let rejected = collect_compiled(&handle, &items, context(&items)?).await;
        assert!(
            matches!(rejected, Err(DriverError::ExecutionError(message)) if message.contains("IllegalDataAddress"))
        );
        assert!(owner.available().await && !owner.cancellation().is_cancelled());
        let recovered = collect_compiled(&handle, &items, context(&items)?).await?;
        assert!(recovered.fully_observed());
        let [NorthwardData::Telemetry(telemetry)] = recovered.data() else {
            return Err("fresh TCP sample absent".into());
        };
        let [sample] = telemetry.values.as_slice() else {
            return Err("wrong fresh TCP sample count".into());
        };
        assert_eq!(sample.value, Some(NGValue::UInt16(0x1234)));
        Ok::<_, Box<dyn Error>>(())
    };
    let (result, peer) = time::timeout(Duration::from_secs(3), async {
        tokio::join!(caller, server)
    })
    .await?;
    result?;
    let mut peer = peer?;
    owner.close().await;
    assert_eq!(
        time::timeout(Duration::from_secs(2), peer.read(&mut [0; 1])).await??,
        0
    );
    Ok(())
}

#[tokio::test]
async fn complete_large_fields_aliases_last_address_and_all_orders_use_each_pdu_once(
) -> Result<(), Box<dyn Error>> {
    for byte_order in [Endianness::BigEndian, Endianness::LittleEndian] {
        for word_order in [Endianness::BigEndian, Endianness::LittleEndian] {
            let (handle, device, mut peer) = fixture(byte_order, word_order)?;
            let items = items(
                device,
                vec![
                    point(1, 65400, 136, DataType::Binary),
                    point(2, 65535, 1, DataType::UInt16),
                    point(3, 65400, 136, DataType::Binary),
                ],
            );
            let context = context(&items)?;
            let server = async {
                let mut observed = Vec::new();
                for (start, count) in [(65400u16, 125u16), (65525, 11)] {
                    let request = request(&mut peer).await?;
                    assert_eq!((request[6], request[7]), (1, 3));
                    assert_eq!(u16::from_be_bytes([request[8], request[9]]), start);
                    assert_eq!(u16::from_be_bytes([request[10], request[11]]), count);
                    observed.push((start, count));
                    let mut pdu = vec![3, (count * 2) as u8];
                    for address in u32::from(start)..u32::from(start) + u32::from(count) {
                        pdu.extend_from_slice(&(0x1200 + (address - 65400) as u16).to_be_bytes());
                    }
                    respond(&mut peer, &request, &pdu).await?;
                }
                Ok::<_, IoError>((peer, observed))
            };
            let (result, peer) = tokio::join!(collect_compiled(&handle, &items, context), server);
            let (mut peer, observed) = peer?;
            assert_eq!(observed.len(), 2);
            let result = result?;
            assert!(result.fully_observed());
            let samples = match result.data() {
                [NorthwardData::Telemetry(telemetry)] => &telemetry.values,
                _ => return Err("unexpected Modbus envelopes".into()),
            };
            assert_eq!(samples.len(), 3);
            let mut expected_words = (0..136u16).map(|index| 0x1200 + index).collect::<Vec<_>>();
            if word_order == Endianness::LittleEndian {
                expected_words.reverse();
            }
            let expected = expected_words
                .iter()
                .flat_map(|word| match byte_order {
                    Endianness::BigEndian => word.to_be_bytes(),
                    Endianness::LittleEndian => word.to_le_bytes(),
                })
                .collect::<Vec<_>>();
            assert!(
                matches!(&samples[0].value, Some(NGValue::Binary(value)) if value.as_ref() == expected)
            );
            assert_eq!(samples[0].value, samples[2].value);
            assert_eq!(samples[0].received_time, samples[2].received_time);
            assert_eq!(samples[0].received_time, samples[1].received_time);
            let last = if byte_order == Endianness::BigEndian {
                0x1287
            } else {
                0x8712
            };
            assert_eq!(samples[1].value, Some(NGValue::UInt16(last)));
            for sample in samples {
                assert_eq!(sample.source_quality.validity, QualityValidity::Unknown);
                assert!(sample.source_time.is_none());
                assert!(sample.received_time.is_some());
            }
            assert!(handle.connection()?.available().await);
            assert!(
                time::timeout(Duration::from_millis(10), peer.read(&mut [0; 1]))
                    .await
                    .is_err()
            );
        }
    }
    Ok(())
}

#[tokio::test]
async fn a_failed_later_pdu_never_publishes_zero_filled_or_partial_original_fields(
) -> Result<(), Box<dyn Error>> {
    for mode in 0..4 {
        let (handle, device, mut peer) = fixture(Endianness::BigEndian, Endianness::BigEndian)?;
        let items = items(device, vec![point(1, 65400, 136, DataType::Binary)]);
        let server = async {
            let first = request(&mut peer).await?;
            let mut pdu = vec![3, 250];
            pdu.extend_from_slice(&[0x12; 250]);
            respond(&mut peer, &first, &pdu).await?;
            let mut second = request(&mut peer).await?;
            match mode {
                0 => respond(&mut peer, &second, &[3, 0]).await?,
                1 => respond(&mut peer, &second, &[0x83, 2]).await?,
                2 => {
                    second[1] ^= 1;
                    let mut pdu = vec![3, 22];
                    pdu.extend_from_slice(&[0x12; 22]);
                    respond(&mut peer, &second, &pdu).await?;
                }
                _ => {
                    peer.write_all(&[second[0], second[1], 0, 0, 0xff, 0xff, 1])
                        .await?;
                }
            }
            Ok::<_, IoError>(peer)
        };
        let (result, peer) =
            tokio::join!(collect_compiled(&handle, &items, context(&items)?), server);
        let mut peer = peer?;
        assert!(
            result.is_err(),
            "failed PDU cannot become a partial or fabricated sample"
        );
        if mode == 1 {
            assert!(
                handle.connection()?.available().await,
                "a complete native exception preserves the connection"
            );
        } else {
            assert!(!handle.connection()?.available().await);
            assert_eq!(peer.read(&mut [0; 1]).await?, 0);
        }
    }
    Ok(())
}

#[tokio::test]
async fn invalid_field_shape_or_address_is_denied_before_any_wire_byte(
) -> Result<(), Box<dyn Error>> {
    for invalid in [
        point(1, 65535, 2, DataType::Binary),
        point(1, 1, 0, DataType::UInt16),
        point(1, 1, 3, DataType::Float32),
        point(1, 1, 126, DataType::UInt16),
        ModbusPoint {
            function_code: ModbusFunctionCode::ReadCoils,
            ..point(1, 1, 2, DataType::Boolean)
        },
    ] {
        let (handle, device, mut peer) = fixture(Endianness::BigEndian, Endianness::BigEndian)?;
        let items = items(device, vec![invalid]);
        assert!(collect_compiled(&handle, &items, context(&items)?)
            .await
            .is_err());
        assert!(
            time::timeout(Duration::from_millis(10), peer.read(&mut [0; 1]))
                .await
                .is_err()
        );
        assert!(handle.connection()?.available().await);
    }
    Ok(())
}

/// Changing Modbus `maxBatchRegisters` changes `session_capabilities` and recompiles wire batching.
#[tokio::test]
async fn modbus_config_max_batch_registers_change_changes_capabilities_and_rebatches_plan(
) -> Result<(), Box<dyn Error>> {
    let make_handle =
        |max_batch_registers: u16| -> Result<(ModbusHandle, DuplexStream), Box<dyn Error>> {
            let channel = ModbusChannel {
                id: 1,
                name: "rebatch-collection".into(),
                driver_id: 1,
                collection_type: CollectionType::Collection,
                report_type: ReportType::Always,
                period: Some(1000),
                status: Status::Enabled,
                connection_policy: ConnectionPolicy::default(),
                config: serde_json::from_value(serde_json::json!({
                    "connection": {"kind": "tcp", "host": "127.0.0.1", "port": 1},
                    "byteOrder": Endianness::BigEndian,
                    "wordOrder": Endianness::BigEndian,
                    "maxBatchRegisters": max_batch_registers,
                    "maxGapRegisters": 0,
                }))?,
            };
            let handle = ModbusHandle::new(Arc::new(channel));
            let (stream, peer) = tokio_io::duplex(4096);
            handle.attach(Arc::new(Connection::tcp(
                stream,
                CancellationToken::new(),
                32,
                32 * 1024 * 1024,
                None,
            )));
            Ok((handle, peer))
        };

    let device = Arc::new(ModbusDevice {
        id: 1,
        channel_id: 1,
        device_name: "rebatch-device".into(),
        device_type: "test".into(),
        status: Status::Enabled,
        slave_id: 1,
    });
    let points: Vec<ModbusPoint> = (0u16..8)
        .map(|i| point(i32::from(i) + 1, i, 1, DataType::UInt16))
        .collect();
    let items = items(device, points);

    // maxBatchRegisters = 4 -> 2 wire PDUs (4 registers each).
    let (handle_4, mut peer_4) = make_handle(4)?;
    let caps_4 = handle_4
        .session_capabilities()
        .ok_or("missing capabilities for batch 4")?;
    assert_eq!(caps_4.max_items_per_request, 4);
    let server_4 = async {
        let mut pdu_count = 0usize;
        for _ in 0..2 {
            let req = request(&mut peer_4).await?;
            assert_eq!(u16::from_be_bytes([req[10], req[11]]), 4);
            let pdu = [3, 8, 0, 1, 0, 2, 0, 3, 0, 4];
            respond(&mut peer_4, &req, &pdu).await?;
            pdu_count += 1;
        }
        Ok::<_, IoError>(pdu_count)
    };
    let (res_4, count_4) = tokio::join!(
        collect_compiled(&handle_4, &items, context(&items)?),
        server_4
    );
    assert!(res_4?.fully_observed());
    assert_eq!(count_4?, 2);

    // maxBatchRegisters = 8 -> capabilities change & recompiled plan issues 1 single 8-register PDU.
    let (handle_8, mut peer_8) = make_handle(8)?;
    let caps_8 = handle_8
        .session_capabilities()
        .ok_or("missing capabilities for batch 8")?;
    assert_eq!(caps_8.max_items_per_request, 8);
    assert_ne!(caps_4, caps_8);
    let server_8 = async {
        let req = request(&mut peer_8).await?;
        assert_eq!(u16::from_be_bytes([req[10], req[11]]), 8);
        let pdu = [3, 16, 0, 1, 0, 2, 0, 3, 0, 4, 0, 5, 0, 6, 0, 7, 0, 8];
        respond(&mut peer_8, &req, &pdu).await?;
        Ok::<_, IoError>(1usize)
    };
    let (res_8, count_8) = tokio::join!(
        collect_compiled(&handle_8, &items, context(&items)?),
        server_8
    );
    assert!(res_8?.fully_observed());
    assert_eq!(count_8?, 1);
    Ok(())
}
