//! Isolated native transport tests. No field-device addresses are used.
#[path = "handle/authority.rs"]
mod authority;
use crate::test_support::native::{execute_native_control, read_physical};

use crate::test_support::wire::{data_request, handshake, reply, write_reply};

use super::EthernetIpHandle;
use crate::types::{EthernetIpChannel, EthernetIpDevice, EthernetIpPoint};
use ng_gateway_sdk::{
    collection::{CollectionContext, CollectionIdentity, CollectionPoint},
    control::{ControlBindingRequest, ControlOutcome, ControlSendPhase},
    ingress::{IngressGeneration, PendingIngressBudget},
    southward::{
        model::ConnectionPolicy,
        supervised::SouthwardHandle,
        types::{AccessMode, CollectionType, DataPointType, DataType, ReportType, Status},
        RuntimeDevice, RuntimePoint,
    },
    transform::Transform,
    value::NGValue,
};

use crate::test_support::{
    control_context,
    fixture::{connected, ManagedFixture},
};

use rust_ethernet_ip::{
    request::{MessagingMode, RequestOptions},
    EipClient, PlcValue, RoutePath,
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
    io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, ReadBuf},
    net::{TcpListener, TcpStream},
};

fn options(mode: MessagingMode, deadline: Instant) -> rust_ethernet_ip::Result<RequestOptions> {
    RequestOptions::new(
        deadline,
        tokio_util::sync::CancellationToken::new(),
        tokio_util::sync::CancellationToken::new(),
        mode,
        65535,
        rust_ethernet_ip::scalar::text::ScalarProfile::default(),
        rust_ethernet_ip::logix::MetadataLimits::default(),
    )
}
fn staging() -> Arc<PendingIngressBudget> {
    Arc::new(PendingIngressBudget::new(8 * 1024 * 1024))
}

async fn dropped_native_request_retires_epoch(control: bool) -> anyhow::Result<()> {
    let (client, mut peer) =
        connected(rust_ethernet_ip::request::MessagingMode::UnconnectedSend).await?;
    let fixture = ManagedFixture::new(client)?;
    let device: Arc<dyn RuntimeDevice> = Arc::clone(&fixture.device) as Arc<dyn RuntimeDevice>;
    let point: Arc<dyn RuntimePoint> = Arc::clone(&fixture.point) as Arc<dyn RuntimePoint>;
    let points: Arc<[Arc<dyn RuntimePoint>]> = Arc::from([point]);
    let items = [(device, points)];
    let collection = CollectionContext::new(
        CollectionIdentity {
            generation: IngressGeneration {
                config_epoch: 1,
                session_epoch: 1,
            },
            attempt: 1,
        },
        CollectionPoint::from_items(&items)?,
        Instant::now() + Duration::from_secs(2),
        tokio_util::sync::CancellationToken::new(),
        staging(),
    )?;
    let writes = vec![crate::control::PreparedTagWrite {
        address: "Counter".parse()?,
        value: PlcValue::Dint(17),
    }];
    let context = control_context::context(
        fixture.device.as_ref(),
        crate::control::binding(control_context::authority_id(), &writes),
        Duration::from_secs(2),
        Some(Arc::new(control_context::JournalProbe::new(Some(
            16 * 1024,
        )))),
    );
    let (observed, sent) = tokio::sync::oneshot::channel();
    let operation = async {
        let request = async {
            if control {
                fixture
                    .handle
                    .dispatch_writes(writes, context, ControlSendPhase::ParameterWrite)
                    .await
                    .map(|_| ())
            } else {
                fixture
                    .handle
                    .collect_data(&items, collection)
                    .await
                    .map(|_| ())
            }
        };
        let mut request = Box::pin(request);
        tokio::select! {
            result=&mut request => return Err(anyhow::anyhow!("native operation ended before deliberate drop: {result:?}")),
            result=sent => result?,
        }
        drop(request);
        assert!(
            fixture.pool.cancellation.is_cancelled(),
            "dropped native owner left a live empty pool epoch"
        );
        assert!(fixture.pool.pick().is_err());
        Ok::<_, anyhow::Error>(())
    };
    let target = async {
        let request =
            tokio::time::timeout(Duration::from_secs(1), data_request(&mut peer)).await??;
        assert_eq!(request[50], if control { 0x4D } else { 0x0A });
        observed
            .send(())
            .map_err(|_| anyhow::anyhow!("observation receiver retired prematurely"))?;
        let mut byte = [0];
        assert_eq!(
            tokio::time::timeout(Duration::from_secs(1), peer.read(&mut byte)).await??,
            0
        );
        Ok::<_, anyhow::Error>(())
    };
    let (operation, target) = tokio::join!(operation, target);
    operation?;
    target?;
    Ok(())
}

#[tokio::test]
async fn dropping_pending_collection_retires_its_pool_epoch() -> anyhow::Result<()> {
    dropped_native_request_retires_epoch(false).await
}

#[tokio::test]
async fn dropping_pending_control_retires_its_pool_epoch() -> anyhow::Result<()> {
    dropped_native_request_retires_epoch(true).await
}

#[tokio::test]
async fn audit_capacity_refusal_precedes_profile_reads_and_preserves_the_idle_pool(
) -> anyhow::Result<()> {
    let (client, mut peer) =
        connected(rust_ethernet_ip::request::MessagingMode::UnconnectedSend).await?;
    let fixture = ManagedFixture::new(client)?;
    let writes = vec![crate::control::PreparedTagWrite {
        address: "Text".parse()?,
        value: PlcValue::String("value".into()),
    }];
    let journal = Arc::new(control_context::JournalProbe::new(Some(64)));
    let context = control_context::context(
        fixture.device.as_ref(),
        crate::control::binding(control_context::authority_id(), &writes),
        Duration::from_secs(1),
        Some(Arc::clone(&journal)),
    );
    let result = fixture
        .handle
        .dispatch_writes(writes, context, ControlSendPhase::ParameterWrite)
        .await;
    assert!(matches!(
        result,
        Err(ng_gateway_sdk::error::DriverError::ResourceExhausted { .. })
    ));
    assert_eq!(journal.preflights.load(Ordering::Acquire), 1);
    assert_eq!(journal.dispatches.load(Ordering::Acquire), 0);
    assert!(fixture.pool.check().is_ok());
    assert!(fixture.pool.clients[0].client.lock().await.is_some());
    let mut byte = [0];
    assert!(
        tokio::time::timeout(Duration::from_millis(20), peer.read(&mut byte))
            .await
            .is_err()
    );
    Ok(())
}

#[tokio::test]
async fn complete_native_status_and_unsent_tail_fit_the_admitted_audit_envelope(
) -> anyhow::Result<()> {
    let (client, mut peer) =
        connected(rust_ethernet_ip::request::MessagingMode::UnconnectedSend).await?;
    let fixture = ManagedFixture::new(client)?;
    let writes = (0..3)
        .map(|index| {
            Ok(crate::control::PreparedTagWrite {
                address: format!("Counter{index}").parse()?,
                value: PlcValue::Dint(17),
            })
        })
        .collect::<rust_ethernet_ip::Result<Vec<_>>>()?;
    let journal = Arc::new(control_context::JournalProbe::new(Some(16 * 1024)));
    let context = control_context::context(
        fixture.device.as_ref(),
        crate::control::binding(control_context::authority_id(), &writes),
        Duration::from_secs(1),
        Some(Arc::clone(&journal)),
    );
    let words =
        vec![u16::MAX; rust_ethernet_ip::request::ServiceStatus::MAX_ADDITIONAL_STATUS_WORDS];
    let target = async {
        let first = data_request(&mut peer).await?;
        assert_eq!(journal.preflights.load(Ordering::Acquire), 1);
        write_reply(&mut peer, &first, &[0xCD, 0, 0, 0]).await?;
        let second = data_request(&mut peer).await?;
        let mut rejection = vec![0xCD, 0, 1, u8::MAX];
        for word in &words {
            rejection.extend_from_slice(&word.to_le_bytes());
        }
        write_reply(&mut peer, &second, &rejection).await?;
        Ok::<_, anyhow::Error>(())
    };
    let (result, target) = tokio::join!(
        fixture
            .handle
            .dispatch_writes(writes, context, ControlSendPhase::Action),
        target
    );
    target?;
    let result = result?;
    let ControlOutcome::PartialServiceAcceptance { evidence } = &result else {
        return Err(anyhow::anyhow!("wrong native completion: {result:?}"));
    };
    assert_eq!(evidence["acceptedRequests"], 1);
    assert_eq!(evidence["rejectedRequests"], 1);
    assert_eq!(evidence["indeterminateRequests"], 0);
    assert_eq!(evidence["unsentRequests"], 1);
    assert_eq!(evidence["totalRequests"], 3);
    assert_eq!(evidence["requestIndex"], 1);
    assert_eq!(evidence["additionalStatus"], serde_json::json!(words));
    let encoded = serde_json::to_vec(&serde_json::json!({"driverCompletion":result}))?;
    assert!(
        encoded.len()
            <= journal
                .max_admitted_completion_bytes
                .load(Ordering::Acquire)
    );
    assert_eq!(journal.dispatches.load(Ordering::Acquire), 1);
    assert!(fixture.pool.check().is_ok());
    assert!(fixture.pool.clients[0].client.lock().await.is_some());
    let mut byte = [0];
    assert!(
        tokio::time::timeout(Duration::from_millis(20), peer.read(&mut byte))
            .await
            .is_err()
    );
    Ok(())
}

#[tokio::test]
async fn rejected_string_profile_is_known_unsent_without_a_dispatch_grant() -> anyhow::Result<()> {
    let (client, mut peer) =
        connected(rust_ethernet_ip::request::MessagingMode::UnconnectedSend).await?;
    let fixture = ManagedFixture::new(client)?;
    let writes = vec![crate::control::PreparedTagWrite {
        address: "Text".parse()?,
        value: PlcValue::String("value".into()),
    }];
    let journal = Arc::new(control_context::JournalProbe::new(Some(16 * 1024)));
    let context = control_context::context(
        fixture.device.as_ref(),
        crate::control::binding(control_context::authority_id(), &writes),
        Duration::from_secs(1),
        Some(Arc::clone(&journal)),
    );
    let target = async {
        let read = data_request(&mut peer).await?;
        assert_eq!(read[50], 0x4C);
        assert_eq!(journal.dispatches.load(Ordering::Acquire), 0);
        reply(&mut peer, &read, Some(&[0xCC, 0, 5, 1, 0x34, 0x12])).await?;
        Ok::<_, anyhow::Error>(())
    };
    let (outcome, target) = tokio::join!(
        fixture
            .handle
            .dispatch_writes(writes, context, ControlSendPhase::ParameterWrite),
        target
    );
    target?;
    assert!(
        matches!(outcome?, ControlOutcome::NotSent { evidence, .. } if evidence["writerBoundaryEntered"] == false && evidence["acceptedRequests"] == 0 && evidence["preparationStatus"]["service"] == 0xCC && evidence["preparationStatus"]["additionalStatus"] == serde_json::json!([0x1234]))
    );
    assert_eq!(journal.dispatches.load(Ordering::Acquire), 0);
    assert!(fixture.pool.check().is_ok());
    assert!(fixture.pool.clients[0].client.lock().await.is_some());
    let mut byte = [0];
    assert!(
        tokio::time::timeout(Duration::from_millis(20), peer.read(&mut byte))
            .await
            .is_err()
    );
    Ok(())
}

#[tokio::test]
async fn known_unsent_tail_after_an_accepted_write_is_exact_partial_acceptance(
) -> anyhow::Result<()> {
    let (client, mut peer) =
        connected(rust_ethernet_ip::request::MessagingMode::UnconnectedSend).await?;
    let fixture = ManagedFixture::new(client)?;
    let writes = vec![
        crate::control::PreparedTagWrite {
            address: "Counter".parse()?,
            value: PlcValue::Dint(17),
        },
        crate::control::PreparedTagWrite {
            address: "Text".parse()?,
            value: PlcValue::String("a".repeat(83)),
        },
    ];
    let journal = Arc::new(control_context::JournalProbe::new(Some(16 * 1024)));
    let context = control_context::context(
        fixture.device.as_ref(),
        crate::control::binding(control_context::authority_id(), &writes),
        Duration::from_secs(1),
        Some(Arc::clone(&journal)),
    );
    let target = async {
        let first = data_request(&mut peer).await?;
        assert_eq!(first[50], 0x4D);
        write_reply(&mut peer, &first, &[0xCD, 0, 0, 0]).await?;
        let metadata = data_request(&mut peer).await?;
        assert_eq!(metadata[50], 0x4C);
        let mut string = vec![0xCC, 0, 0, 0, 0xA0, 2, 0xCE, 0x0F];
        string.resize(8 + 88, 0);
        reply(&mut peer, &metadata, Some(&string)).await?;
        // A handle and byte count alone are insufficient. Supply the real Symbol
        // association, Template members and stable controller attributes before
        // the native owner rejects 83 octets against the declared DATA[82].
        let symbols = vec![
            0xD5, 0, 0, 0, 9, 0, 0, 0, 4, 0, b'T', b'e', b'x', b't', 0xE9, 0x82,
        ];
        let attributes = vec![
            0x83, 0, 0, 0, 4, 0, 4, 0, 0, 0, 15, 0, 0, 0, 5, 0, 0, 0, 88, 0, 0, 0, 2, 0, 0, 0, 2,
            0, 1, 0, 0, 0, 0xCE, 0x0F,
        ];
        let mut definition = vec![
            0xCC, 0, 0, 0, 0, 0, 0xC4, 0, 0, 0, 0, 0, 82, 0, 0xC2, 0x20, 4, 0, 0, 0,
        ];
        definition.extend_from_slice(b"STRING;ABCD\0LEN\0DATA\0");
        for (service, class, payload) in [
            (0x55, 0x6B, symbols),
            (3, 0x6C, attributes),
            (0x4C, 0x6C, definition),
        ] {
            let request = data_request(&mut peer).await?;
            assert_eq!(
                (request[50], request[52], request[53]),
                (service, 0x20, class)
            );
            reply(&mut peer, &request, Some(&payload)).await?;
        }

        crate::test_support::wire::controller_guard(&mut peer).await?;
        Ok::<_, anyhow::Error>(())
    };
    let (outcome, target) = tokio::join!(
        fixture
            .handle
            .dispatch_writes(writes, context, ControlSendPhase::Action),
        target
    );
    target?;
    assert!(
        matches!(outcome?, ControlOutcome::PartialServiceAcceptance { evidence } if evidence["acceptedRequests"] == 1 && evidence["unsentRequests"] == 1 && evidence["writerBoundaryEntered"] == false)
    );
    assert_eq!(journal.dispatches.load(Ordering::Acquire), 1);
    assert!(fixture.pool.check().is_ok());
    let mut byte = [0];
    assert!(
        tokio::time::timeout(Duration::from_millis(20), peer.read(&mut byte))
            .await
            .is_err()
    );
    Ok(())
}

#[tokio::test]
async fn local_string_limit_rejects_only_its_leaf_and_preserves_numeric_collection(
) -> anyhow::Result<()> {
    let (client, mut peer) =
        connected(rust_ethernet_ip::request::MessagingMode::UnconnectedSend).await?;
    let mut fixture = ManagedFixture::new(client)?;
    Arc::get_mut(&mut fixture.handle.inner)
        .ok_or_else(|| anyhow::anyhow!("shared test configuration"))?
        .config
        .max_string_bytes = 3;
    let mut text = fixture.point.as_ref().clone();
    text.id = 2;
    text.key = "text".into();
    text.target = crate::types::ScalarTarget::try_from((
        serde_json::json!({"tagName":"Text"}),
        DataType::String,
    ))?;
    text.data_type = DataType::String;
    let device: Arc<dyn RuntimeDevice> = Arc::clone(&fixture.device) as Arc<dyn RuntimeDevice>;
    let numeric: Arc<dyn RuntimePoint> = Arc::clone(&fixture.point) as Arc<dyn RuntimePoint>;
    let points: Arc<[Arc<dyn RuntimePoint>]> =
        Arc::from([Arc::new(text) as Arc<dyn RuntimePoint>, numeric]);
    let items = [(device, points)];
    let context = CollectionContext::new(
        CollectionIdentity {
            generation: IngressGeneration {
                config_epoch: 1,
                session_epoch: 1,
            },
            attempt: 1,
        },
        CollectionPoint::from_items(&items)?,
        Instant::now() + Duration::from_secs(1),
        tokio_util::sync::CancellationToken::new(),
        staging(),
    )?;
    let target = async {
        let probe = data_request(&mut peer).await?;
        assert_eq!(probe[if probe[40] == 0x52 { 50 } else { 40 }], 0x4C);
        reply(
            &mut peer,
            &probe,
            Some(&[0xCC, 0, 0, 0, 0xD0, 0, 4, 0, b't', b'e', b's', b't']),
        )
        .await?;
        let read = data_request(&mut peer).await?;
        reply(
            &mut peer,
            &read,
            Some(&[
                0x8A, 0, 0, 0, 2, 0, 6, 0, 18, 0, 0xCC, 0, 0, 0, 0xD0, 0, 4, 0, b't', b'e', b's',
                b't', 0xCC, 0, 0, 0, 0xC4, 0, 17, 0, 0, 0,
            ]),
        )
        .await?;
        Ok::<_, anyhow::Error>(())
    };
    let (result, target) = tokio::join!(fixture.handle.collect_data(&items, context), target);
    target?;
    let result = result?;
    assert!(!result.fully_observed());
    let values = result
        .data()
        .iter()
        .filter_map(|data| match data {
            ng_gateway_sdk::northward::NorthwardData::Telemetry(data) => Some(&data.values),
            _ => None,
        })
        .flatten()
        .collect::<Vec<_>>();
    assert_eq!(values.len(), 1);
    assert_eq!(values[0].point_id, 1);
    assert_eq!(values[0].value, Some(NGValue::Int32(17)));
    assert!(fixture.pool.check().is_ok());
    assert!(fixture.pool.clients[0].client.lock().await.is_some());
    Ok(())
}

#[tokio::test]
async fn integer_bit_control_is_atomic_and_alias_reads_share_one_native_service(
) -> anyhow::Result<()> {
    let (client, mut peer) = connected(rust_ethernet_ip::request::MessagingMode::DirectCip).await?;
    let target = async {
        let query = data_request(&mut peer).await?;
        assert_eq!(query[40], 0x4C);
        assert_eq!(&query[42..56], b"\x91\x0bControlWord\x00");
        reply(
            &mut peer,
            &query,
            Some(&[0xCC, 0, 0, 0, 0xC4, 0, 32, 0, 0, 0]),
        )
        .await?;

        let update = data_request(&mut peer).await?;
        assert_eq!(
            &update[40..],
            b"\x4e\x07\x91\x0bControlWord\x00\x04\x00\x04\x00\x00\x00\xff\xff\xff\xff"
        );
        // The PLC changes unrelated bits after the profile read. RMW preserves that change.
        let actual = (1u32 << 17) | 4;
        write_reply(&mut peer, &update, &[0xCE, 0, 0, 0]).await?;

        let reads = data_request(&mut peer).await?;
        assert_eq!(&reads[40..48], &[0x0A, 2, 0x20, 2, 0x24, 1, 1, 0]);
        let mut response = vec![0x8A, 0, 0, 0, 1, 0, 4, 0, 0xCC, 0, 0, 0, 0xC4, 0];
        response.extend_from_slice(&actual.to_le_bytes());
        reply(&mut peer, &reads, Some(&response)).await?;
        let mut byte = [0];
        assert_eq!(
            tokio::time::timeout(Duration::from_secs(1), peer.read(&mut byte)).await??,
            0
        );
        Ok::<_, anyhow::Error>(())
    };
    let control = async {
        let completed = execute_native_control(
            client,
            "ControlWord.2",
            PlcValue::Bool(true),
            options(
                MessagingMode::DirectCip,
                Instant::now() + Duration::from_secs(1),
            )?,
        )
        .await?;
        assert_eq!(completed.status.service, 0xCE);
        assert_eq!(completed.status.general_status, 0);
        let read = read_physical(
            completed.client,
            &["ControlWord"],
            rust_ethernet_ip::scalar::ScalarType::Dint.into(),
            options(
                MessagingMode::DirectCip,
                Instant::now() + Duration::from_secs(1),
            )?,
        )
        .await?;
        let received = read.values[0].received_at;
        assert!(read
            .values
            .iter()
            .all(|value| value.received_at == received));
        assert_eq!(read.values.len(), 1);
        let raw = read.values[0]
            .value
            .as_ref()
            .map_err(|error| anyhow::anyhow!(error.to_string()))?;
        let values = [
            "ControlWord",
            "ControlWord.2",
            "ControlWord.17",
            "ControlWord.5",
        ]
        .iter()
        .map(|name| {
            let address: rust_ethernet_ip::scalar::ScalarAddress = name.parse()?;
            Ok(address
                .project(raw, read.values[0].source_type)?
                .into_owned())
        })
        .collect::<rust_ethernet_ip::Result<Vec<_>>>()?;
        assert_eq!(
            values,
            [
                PlcValue::Dint((1 << 17) | 4),
                PlcValue::Bool(true),
                PlcValue::Bool(true),
                PlcValue::Bool(false)
            ]
        );
        drop(read.client);
        Ok::<_, anyhow::Error>(())
    };
    let (control, target) = tokio::join!(control, target);
    control?;
    target?;
    Ok(())
}

#[tokio::test]
async fn more_poll_batches_than_pool_slots_start_native_io_without_admission_deadlock(
) -> anyhow::Result<()> {
    let (client, mut peer) =
        connected(rust_ethernet_ip::request::MessagingMode::UnconnectedSend).await?;
    let handle = EthernetIpHandle::new(
        Arc::new(EthernetIpChannel {
            id: 1,
            name: "fixture".into(),
            driver_id: 1,
            collection_type: CollectionType::Collection,
            report_type: ReportType::Change,
            period: Some(1000),
            status: Status::Enabled,
            connection_policy: ConnectionPolicy::default(),
            config: serde_json::from_value(
                serde_json::json!({"controllerProfile":"logix5000","controllerIdentity":{"vendorId":1,"deviceType":14,"productCode":4660,"revisionMajor":32,"revisionMinor":2,"serialNumber":1985229328},"host":"127.0.0.1","batchSize":1,"timeout":500}),
            )?,
        }),
        staging(),
    );
    handle.attach_pool(Arc::new(crate::test_support::fixture::pool(
        vec![client],
        tokio_util::sync::CancellationToken::new(),
        handle.inner.as_ref(),
    )?));
    let device: Arc<dyn RuntimeDevice> = Arc::new(EthernetIpDevice {
        id: 1,
        channel_id: 1,
        device_name: "fixture".into(),
        device_type: "fixture".into(),
        status: Status::Enabled,
    });
    let points: Arc<[Arc<dyn RuntimePoint>]> = (1..=2)
        .map(|id| {
            Ok(Arc::new(EthernetIpPoint {
                id,
                device_id: 1,
                name: format!("point-{id}"),
                key: format!("point-{id}"),
                r#type: DataPointType::Telemetry,
                data_type: DataType::Int32,
                access_mode: AccessMode::Read,
                unit: None,
                min_value: None,
                max_value: None,
                transform: Transform::default(),
                target: crate::types::ScalarTarget::try_from((serde_json::json!({"tagName":format!("Counter{id}"),"addressKind":crate::types::TagAddressKind::Scalar}),DataType::Int32))?,
            }) as Arc<dyn RuntimePoint>)
        })
        .collect::<anyhow::Result<Vec<_>>>()?
        .into();
    let items = [(device, points)];
    let context = CollectionContext::new(
        CollectionIdentity {
            generation: IngressGeneration {
                config_epoch: 1,
                session_epoch: 1,
            },
            attempt: 1,
        },
        CollectionPoint::from_items(&items)?,
        Instant::now() + Duration::from_secs(1),
        tokio_util::sync::CancellationToken::new(),
        Arc::new(PendingIngressBudget::new(2 * 1024 * 1024)),
    )?;
    let observe = async move {
        let request =
            tokio::time::timeout(Duration::from_millis(250), data_request(&mut peer)).await??;
        assert!(!request.is_empty());
        drop(peer);
        Ok::<_, anyhow::Error>(())
    };
    let (_, evidence) = tokio::join!(handle.collect_data(&items, context), observe);
    evidence?;
    Ok(())
}

#[tokio::test]
async fn rejection_never_replays_with_direct_cip() -> anyhow::Result<()> {
    let (client, mut peer) =
        connected(rust_ethernet_ip::request::MessagingMode::UnconnectedSend).await?;
    let response = async {
        let request = data_request(&mut peer).await?;
        assert_eq!(request[40], 0x52);
        assert_eq!(request[50], 0x4D);
        reply(&mut peer, &request, Some(&[0xD2, 0, 8, 0])).await?;
        let mut byte = [0];
        assert_eq!(
            tokio::time::timeout(Duration::from_millis(100), peer.read(&mut byte)).await??,
            0,
            "an unconfirmed inner write must close without a direct replay"
        );
        Ok::<_, anyhow::Error>(())
    };
    let (result, peer_result) = tokio::join!(
        execute_native_control(
            client,
            "Counter",
            PlcValue::Dint(7),
            options(
                MessagingMode::UnconnectedSend,
                Instant::now() + Duration::from_secs(2)
            )?
        ),
        response
    );
    peer_result?;
    assert!(matches!(
        result,
        Err(failure) if failure.stage == rust_ethernet_ip::control::FailureStage::WriterEntered
            && failure.client.is_none()
            && matches!(&failure.error,rust_ethernet_ip::error::EtherNetIpError::ServiceRejected {
                service:0xD2,general_status:8,additional_status,
            } if additional_status.is_empty())
    ));
    Ok(())
}

#[tokio::test]
async fn router_timeout_after_forwarding_preserves_uncertainty_status_and_unsent_tail(
) -> anyhow::Result<()> {
    for (accepted_prefix, word_count) in [
        (0, 1),
        (
            1,
            rust_ethernet_ip::request::ServiceStatus::MAX_ADDITIONAL_STATUS_WORDS,
        ),
    ] {
        let (client, mut peer) =
            connected(rust_ethernet_ip::request::MessagingMode::UnconnectedSend).await?;
        let fixture = ManagedFixture::new(client)?;
        let total = accepted_prefix + 2;
        let writes = (0..total)
            .map(|index| {
                Ok(crate::control::PreparedTagWrite {
                    address: format!("Counter{index}").parse()?,
                    value: PlcValue::Dint(7),
                })
            })
            .collect::<rust_ethernet_ip::Result<Vec<_>>>()?;
        let journal = Arc::new(control_context::JournalProbe::new(Some(16 * 1024)));
        let context = control_context::context(
            fixture.device.as_ref(),
            crate::control::binding(control_context::authority_id(), &writes),
            Duration::from_secs(2),
            Some(Arc::clone(&journal)),
        );
        let applied = AtomicUsize::new(0);
        let mut words = vec![u16::MAX; word_count];
        words[0] = 0x0204;
        let bridge = async {
            for _ in 0..accepted_prefix {
                let request = data_request(&mut peer).await?;
                assert_eq!(request[50], 0x4D);
                write_reply(&mut peer, &request, &[0xCD, 0, 0, 0]).await?;
            }
            let request = data_request(&mut peer).await?;
            assert_eq!(request[50], 0x4D);
            applied.store(7, Ordering::Release);
            let mut timeout = vec![0xD2, 0, 1, u8::try_from(words.len())?];
            for word in &words {
                timeout.extend_from_slice(&word.to_le_bytes());
            }
            reply(&mut peer, &request, Some(&timeout)).await?;
            let mut byte = [0];
            assert_eq!(
                tokio::time::timeout(Duration::from_secs(1), peer.read(&mut byte)).await??,
                0,
                "router timeout replayed a write or retained the old native transport"
            );
            Ok::<_, anyhow::Error>(())
        };
        let (outcome, bridge) = tokio::join!(
            fixture
                .handle
                .dispatch_writes(writes, context, ControlSendPhase::Action),
            bridge
        );
        bridge?;
        let outcome = outcome?;
        let ControlOutcome::Indeterminate { evidence, .. } = &outcome else {
            return Err(anyhow::anyhow!("router reply became definite: {outcome:?}"));
        };
        let evidence = evidence
            .as_ref()
            .ok_or_else(|| anyhow::anyhow!("missing native failure evidence"))?;
        assert_eq!(evidence["acceptedRequests"], accepted_prefix);
        assert_eq!(evidence["rejectedRequests"], 0);
        assert_eq!(evidence["indeterminateRequests"], 1);
        assert_eq!(evidence["unsentRequests"], 1);
        assert_eq!(evidence["totalRequests"], total);
        assert_eq!(evidence["nativeFailureStatus"]["service"], 0xD2);
        assert_eq!(evidence["nativeFailureStatus"]["generalStatus"], 1);
        assert_eq!(
            evidence["nativeFailureStatus"]["additionalStatus"],
            serde_json::json!(words)
        );
        if word_count > 1 {
            assert_eq!(evidence["reasonTruncated"], true);
        }
        let encoded = serde_json::to_vec(&serde_json::json!({"driverCompletion":outcome}))?;
        assert!(
            encoded.len()
                <= journal
                    .max_admitted_completion_bytes
                    .load(Ordering::Acquire)
        );
        assert_eq!(journal.dispatches.load(Ordering::Acquire), 1);
        assert_eq!(applied.load(Ordering::Acquire), 7);
        assert!(fixture.pool.cancellation.is_cancelled());
        assert!(fixture.pool.pick().is_err());
    }
    Ok(())
}

#[tokio::test]
async fn explicit_direct_mode_checks_matching_service() -> anyhow::Result<()> {
    for (service, accepted) in [(0xCD, true), (0xCC, false)] {
        let (client, mut peer) =
            connected(rust_ethernet_ip::request::MessagingMode::DirectCip).await?;
        let response = async {
            let request = data_request(&mut peer).await?;
            assert_eq!(request[40], 0x4D);
            write_reply(&mut peer, &request, &[service, 0, 0, 0]).await
        };
        let (result, peer_result) = tokio::join!(
            execute_native_control(
                client,
                "Counter",
                PlcValue::Dint(7),
                options(
                    MessagingMode::DirectCip,
                    Instant::now() + Duration::from_secs(2)
                )?
            ),
            response
        );
        peer_result?;
        assert_eq!(result.is_ok(), accepted);
    }
    Ok(())
}

#[tokio::test]
async fn route_shared_owner_and_expired_deadline_reject_without_bytes() -> anyhow::Result<()> {
    for case in 0..3 {
        let (mut client, mut peer) =
            connected(rust_ethernet_ip::request::MessagingMode::DirectCip).await?;
        let clone = if case == 1 {
            Some(client.clone())
        } else {
            None
        };
        if case == 0 {
            client.set_route_path(RoutePath::new().add_slot(1));
        }
        let deadline = if case == 2 {
            Instant::now() - Duration::from_millis(1)
        } else {
            Instant::now() + Duration::from_secs(1)
        };
        let result = execute_native_control(
            client,
            "Counter",
            PlcValue::Dint(7),
            options(MessagingMode::DirectCip, deadline)?,
        )
        .await;
        assert!(result.is_err());
        let mut byte = [0];
        if case == 1 {
            assert!(
                tokio::time::timeout(Duration::from_millis(30), peer.read(&mut byte))
                    .await
                    .is_err()
            );
        } else {
            assert_eq!(
                tokio::time::timeout(Duration::from_millis(100), peer.read(&mut byte)).await??,
                0
            );
        }
        drop(clone);
    }
    Ok(())
}

#[tokio::test]
async fn dropping_owned_control_closes_native_stream() -> anyhow::Result<()> {
    let (client, mut peer) = connected(rust_ethernet_ip::request::MessagingMode::DirectCip).await?;
    let operation = async {
        let result = tokio::time::timeout(
            Duration::from_millis(100),
            execute_native_control(
                client,
                "Counter",
                PlcValue::Dint(7),
                options(
                    MessagingMode::DirectCip,
                    Instant::now() + Duration::from_millis(100),
                )?,
            ),
        )
        .await;
        assert!(!matches!(result, Ok(Ok(_))));
        Ok::<_, anyhow::Error>(())
    };
    let observe = async {
        let request = data_request(&mut peer).await?;
        assert_eq!(request[40], 0x4D);
        let mut byte = [0];
        let count = tokio::time::timeout(Duration::from_secs(1), peer.read(&mut byte)).await??;
        assert_eq!(count, 0, "cancelled client must close the native stream");
        Ok::<_, anyhow::Error>(())
    };
    let (finished, observed) = tokio::join!(operation, observe);
    finished?;
    observed
}

#[derive(Default)]
struct WriteProbe {
    stall: AtomicBool,
    bytes: AtomicUsize,
    dropped: AtomicBool,
}
struct GatedStream {
    inner: TcpStream,
    probe: Arc<WriteProbe>,
}
impl Drop for GatedStream {
    fn drop(&mut self) {
        self.probe.dropped.store(true, Ordering::Release);
    }
}
impl AsyncRead for GatedStream {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        out: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        Pin::new(&mut self.inner).poll_read(cx, out)
    }
}
impl AsyncWrite for GatedStream {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bytes: &[u8],
    ) -> Poll<io::Result<usize>> {
        if !self.probe.stall.load(Ordering::Acquire) {
            return Pin::new(&mut self.inner).poll_write(cx, bytes);
        }
        if self.probe.bytes.load(Ordering::Acquire) != 0 {
            return Poll::Pending;
        }
        // Identity/model reads remain live; stall only the actual direct write.
        if bytes.get(40) != Some(&0x4D) {
            return Pin::new(&mut self.inner).poll_write(cx, bytes);
        }
        let result = Pin::new(&mut self.inner).poll_write(cx, &bytes[..bytes.len().min(1)]);
        if let Poll::Ready(Ok(count)) = &result {
            self.probe.bytes.fetch_add(*count, Ordering::AcqRel);
        }
        result
    }
    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.inner).poll_flush(cx)
    }
    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.inner).poll_shutdown(cx)
    }
}

#[tokio::test]
async fn partial_write_deadline_destroys_pool_lease_before_next_operation() -> anyhow::Result<()> {
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let stream = TcpStream::connect(listener.local_addr()?).await?;
    let (mut peer, _) = listener.accept().await?;
    let probe = Arc::new(WriteProbe::default());
    let (client, handshake_result) = tokio::join!(
        EipClient::connect_with_stream(
            GatedStream {
                inner: stream,
                probe: Arc::clone(&probe)
            },
            None,
            crate::test_support::native::controller_contract(
                rust_ethernet_ip::controller::ControllerProfile::Logix5000
            )?,
            options(
                MessagingMode::DirectCip,
                Instant::now() + Duration::from_secs(2)
            )?,
        ),
        handshake(&mut peer)
    );
    handshake_result?;
    let channel = EthernetIpChannel {
        id: 1,
        name: "fixture".into(),
        driver_id: 1,
        collection_type: CollectionType::Collection,
        report_type: ReportType::Change,
        period: Some(1000),
        status: Status::Enabled,
        connection_policy: ConnectionPolicy::default(),
        config: serde_json::from_value(
            serde_json::json!({"controllerProfile":"logix5000","controllerIdentity":{"vendorId":1,"deviceType":14,"productCode":4660,"revisionMajor":32,"revisionMinor":2,"serialNumber":1985229328},"host":"127.0.0.1","messageMode":"directCip"}),
        )?,
    };
    let handle = EthernetIpHandle::new(Arc::new(channel), staging());
    let pool = Arc::new(crate::test_support::fixture::pool(
        vec![client?],
        tokio_util::sync::CancellationToken::new(),
        handle.inner.as_ref(),
    )?);
    handle.attach_pool(Arc::clone(&pool));
    let device = EthernetIpDevice {
        id: 1,
        channel_id: 1,
        device_name: "fixture".into(),
        device_type: "fixture".into(),
        status: Status::Enabled,
    };
    let point = EthernetIpPoint {
        id: 1,
        device_id: 1,
        name: "fixture".into(),
        key: "fixture".into(),
        r#type: DataPointType::Telemetry,
        data_type: DataType::Int32,
        access_mode: AccessMode::ReadWrite,
        unit: None,
        min_value: None,
        max_value: None,
        transform: Transform::default(),
        target: crate::types::ScalarTarget::try_from((
            serde_json::json!({"tagName":"Counter","addressKind":crate::types::TagAddressKind::Scalar}),
            DataType::Int32,
        ))?,
    };
    let value = NGValue::Int32(17);
    let prepare = || {
        crate::control::prepare(
            ControlBindingRequest::Point {
                device: &device,
                point: &point,
                value: &value,
            },
            handle.inner.config.scalar_profile()?,
        )
    };
    let writes = prepare()?;
    let binding = crate::control::binding(control_context::authority_id(), &writes);
    let journal = Arc::new(control_context::JournalProbe::new(Some(16 * 1024)));
    probe.stall.store(true, Ordering::Release);
    let operation = handle.dispatch_writes(
        writes,
        control_context::context(
            &device,
            binding.clone(),
            Duration::from_millis(100),
            Some(Arc::clone(&journal)),
        ),
        ControlSendPhase::ParameterWrite,
    );
    let observer = async {
        crate::test_support::wire::controller_guard(&mut peer).await?;
        crate::test_support::wire::controller_guard(&mut peer).await?;
        let mut byte = [0];
        assert_eq!(peer.read(&mut byte).await?, 1);
        assert_eq!(byte[0], 0x6F);
        assert_eq!(peer.read(&mut byte).await?, 0);
        Ok::<_, anyhow::Error>(vec![0x6F])
    };
    let (result, observed) = tokio::join!(operation, observer);
    let mut bytes = observed?;
    assert!(matches!(result, Ok(ControlOutcome::Indeterminate { .. })));
    assert_eq!(journal.dispatches.load(Ordering::Acquire), 1);
    assert!(probe.dropped.load(Ordering::Acquire));
    assert!(pool.clients[0].client.lock().await.is_none());
    probe.stall.store(false, Ordering::Release);
    assert!(handle
        .dispatch_writes(
            prepare()?,
            control_context::context(
                &device,
                binding,
                Duration::from_secs(1),
                Some(Arc::clone(&journal))
            ),
            ControlSendPhase::ParameterWrite
        )
        .await
        .is_err());
    assert_eq!(journal.dispatches.load(Ordering::Acquire), 1);
    tokio::time::timeout(Duration::from_secs(1), peer.read_to_end(&mut bytes)).await??;
    assert_eq!(
        bytes,
        vec![0x6F],
        "destroyed lease cannot flush the remaining native packet"
    );
    Ok(())
}

#[tokio::test]
async fn only_complete_matching_negative_replies_are_definite_rejections() -> anyhow::Result<()> {
    for (wire, definite) in [
        (vec![0xCD, 0, 5, 1, 0x34, 0x12], true),
        (vec![0xCD, 1, 5, 1, 0x34, 0x12], false),
        (vec![0xCC, 0, 5, 1, 0x34, 0x12], false),
        (vec![0xCD, 0, 5, 2, 0x34, 0x12], false),
    ] {
        let (client, mut peer) =
            connected(rust_ethernet_ip::request::MessagingMode::DirectCip).await?;
        let responder = async {
            let request = data_request(&mut peer).await?;
            write_reply(&mut peer, &request, &wire).await
        };
        let (outcome, peer_result) = tokio::join!(
            execute_native_control(
                client,
                "Counter",
                PlcValue::Dint(7),
                options(
                    MessagingMode::DirectCip,
                    Instant::now() + Duration::from_secs(1)
                )?
            ),
            responder
        );
        peer_result?;
        assert_eq!(
            matches!(outcome, Ok(completion) if completion.status.service==0xCD && completion.status.general_status==5 && completion.status.additional_status==[0x1234]),
            definite
        );
    }
    Ok(())
}

#[tokio::test]
async fn malformed_cpf_cannot_be_a_definite_control_result() -> anyhow::Result<()> {
    let valid = vec![
        0, 0, 0, 0, 0, 0, 2, 0, 0, 0, 0, 0, 0xB2, 0, 4, 0, 0xCD, 0, 5, 0,
    ];
    let mut cases = Vec::new();
    let mut interface = valid.clone();
    interface[0] = 1;
    cases.push(interface);
    let mut trailing = valid.clone();
    trailing.push(0);
    cases.push(trailing);
    let mut missing_item = valid.clone();
    missing_item[6] = 3;
    cases.push(missing_item);
    let mut duplicate = valid.clone();
    duplicate[6] = 3;
    duplicate.extend_from_slice(&[0xB2, 0, 4, 0, 0xCD, 0, 5, 0]);
    cases.push(duplicate);
    let mut wrong_address = valid;
    wrong_address[8] = 1;
    cases.push(wrong_address);
    for body in cases {
        let (client, mut peer) =
            connected(rust_ethernet_ip::request::MessagingMode::DirectCip).await?;
        let target = async {
            let request = data_request(&mut peer).await?;
            let mut response = request[..24].to_vec();
            response[2..4].copy_from_slice(&(body.len() as u16).to_le_bytes());
            response.extend_from_slice(&body);
            peer.write_all(&response).await?;
            Ok::<_, anyhow::Error>(())
        };
        let (result, target) = tokio::join!(
            execute_native_control(
                client,
                "Counter",
                PlcValue::Dint(7),
                options(
                    MessagingMode::DirectCip,
                    Instant::now() + Duration::from_secs(1)
                )?
            ),
            target
        );
        target?;
        assert!(result.is_err(), "malformed CPF was accepted: {body:02x?}");
    }
    Ok(())
}

#[tokio::test]
async fn direct_mode_cannot_accept_an_unconnected_send_envelope() -> anyhow::Result<()> {
    for mode in [MessagingMode::UnconnectedSend, MessagingMode::DirectCip] {
        let (client, mut peer) = connected(mode).await?;
        let target = async {
            let request = data_request(&mut peer).await?;
            write_reply(&mut peer, &request, &[0xD2, 0, 0, 0, 0xCD, 0, 0, 0]).await
        };
        let (result, target) = tokio::join!(
            execute_native_control(
                client,
                "Counter",
                PlcValue::Dint(7),
                options(mode, Instant::now() + Duration::from_secs(1))?
            ),
            target
        );
        target?;
        assert_eq!(result.is_ok(), mode == MessagingMode::UnconnectedSend);
        if let Ok(completion) = result {
            assert_eq!(completion.status.service, 0xCD);
            assert_eq!(completion.status.general_status, 0);
        }
    }
    Ok(())
}

#[tokio::test]
async fn buffered_stream_flushes_registration_and_control_under_the_original_capability(
) -> anyhow::Result<()> {
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let stream = TcpStream::connect(listener.local_addr()?).await?;
    let (mut peer, _) = listener.accept().await?;
    let (client, registered) = tokio::join!(
        EipClient::connect_with_stream(
            tokio::io::BufStream::new(stream),
            None,
            crate::test_support::native::controller_contract(
                rust_ethernet_ip::controller::ControllerProfile::Logix5000
            )?,
            options(
                MessagingMode::DirectCip,
                Instant::now() + Duration::from_secs(1)
            )?
        ),
        handshake(&mut peer)
    );
    registered?;
    let client = client?;
    let target = async {
        let request = data_request(&mut peer).await?;
        assert_eq!(request[40], 0x4D);
        write_reply(&mut peer, &request, &[0xCD, 0, 0, 0]).await
    };
    let (completion, target) = tokio::join!(
        execute_native_control(
            client,
            "Counter",
            PlcValue::Dint(17),
            options(
                MessagingMode::DirectCip,
                Instant::now() + Duration::from_secs(1)
            )?
        ),
        target
    );
    target?;
    assert_eq!(completion?.status.general_status, 0);
    Ok(())
}

#[tokio::test]
async fn bit_aliases_share_one_physical_read_across_batch_and_pool_partitioning(
) -> anyhow::Result<()> {
    let (first, mut peer1) =
        connected(rust_ethernet_ip::request::MessagingMode::UnconnectedSend).await?;
    let (second, mut peer2) =
        connected(rust_ethernet_ip::request::MessagingMode::UnconnectedSend).await?;
    let mut fixture = ManagedFixture::new(first)?;
    let first = fixture.pool.clients[0]
        .client
        .lock()
        .await
        .take()
        .ok_or_else(|| anyhow::anyhow!("missing fixture client"))?;
    fixture.pool.retire();
    Arc::get_mut(&mut fixture.handle.inner)
        .ok_or_else(|| anyhow::anyhow!("shared fixture"))?
        .config
        .pool_size = 2;
    fixture.pool = Arc::new(crate::test_support::fixture::pool(
        vec![first, second],
        tokio_util::sync::CancellationToken::new(),
        fixture.handle.inner.as_ref(),
    )?);
    fixture.handle.attach_pool(Arc::clone(&fixture.pool));
    let config = &mut Arc::get_mut(&mut fixture.handle.inner)
        .ok_or_else(|| anyhow::anyhow!("shared fixture"))?
        .config;
    config.batch_size = 1;
    config.pool_size = 2;
    let mut bit2 = fixture.point.as_ref().clone();
    bit2.id = 2;
    bit2.key = "counter-bit2".into();
    bit2.target = crate::types::ScalarTarget::try_from((
        serde_json::json!({"tagName":"Counter.2"}),
        DataType::Boolean,
    ))?;
    bit2.data_type = DataType::Boolean;
    let mut bit17 = bit2.clone();
    bit17.id = 3;
    bit17.key = "counter-bit17".into();
    bit17.target = crate::types::ScalarTarget::try_from((
        serde_json::json!({"tagName":"Counter.17"}),
        DataType::Boolean,
    ))?;
    let device: Arc<dyn RuntimeDevice> = Arc::clone(&fixture.device) as Arc<dyn RuntimeDevice>;
    let numeric: Arc<dyn RuntimePoint> = Arc::clone(&fixture.point) as Arc<dyn RuntimePoint>;
    let points: Arc<[Arc<dyn RuntimePoint>]> =
        Arc::from([numeric, Arc::new(bit2), Arc::new(bit17)]);
    let items = [(device, points)];
    let context = CollectionContext::new(
        CollectionIdentity {
            generation: IngressGeneration {
                config_epoch: 1,
                session_epoch: 1,
            },
            attempt: 1,
        },
        CollectionPoint::from_items(&items)?,
        Instant::now() + Duration::from_secs(2),
        tokio_util::sync::CancellationToken::new(),
        staging(),
    )?;
    let count = Arc::new(AtomicUsize::new(0));
    let stop = tokio_util::sync::CancellationToken::new();
    let collect = async {
        let result = fixture.handle.collect_data(&items, context).await;
        stop.cancel();
        result
    };
    let (result, left, right) = tokio::join!(
        collect,
        serve_changing_alias_word(&mut peer1, &count, &stop),
        serve_changing_alias_word(&mut peer2, &count, &stop)
    );
    left?;
    right?;
    let result = result?;
    assert_eq!(
        count.load(Ordering::Acquire),
        1,
        "all projections of one encoded physical word require one native read"
    );
    assert!(result.fully_observed());
    let samples = result
        .data()
        .iter()
        .filter_map(|data| match data {
            ng_gateway_sdk::northward::NorthwardData::Telemetry(data) => Some(&data.values),
            _ => None,
        })
        .flatten()
        .collect::<Vec<_>>();
    assert_eq!(samples.len(), 3);
    let received = samples[0].received_time;
    assert!(samples
        .iter()
        .all(|sample| sample.received_time == received));
    assert!(samples
        .iter()
        .any(|sample| sample.point_id == 1 && sample.value == Some(NGValue::Int32((1 << 17) | 4))));
    assert!(samples
        .iter()
        .filter(|sample| sample.point_id != 1)
        .all(|sample| sample.value == Some(NGValue::Boolean(true))));
    Ok(())
}

/// A changing source exposes accidental duplicate reads without relying on scheduling order.
async fn serve_changing_alias_word(
    peer: &mut TcpStream,
    count: &AtomicUsize,
    stop: &tokio_util::sync::CancellationToken,
) -> anyhow::Result<()> {
    loop {
        let request = tokio::select! {biased;_=stop.cancelled()=>return Ok(()),request=data_request(peer)=>request?};
        assert_eq!(request[50], 0x0A);
        let ordinal = count.fetch_add(1, Ordering::AcqRel);
        let value = if ordinal == 0 { (1i32 << 17) | 4 } else { 0 };
        let mut response = vec![0x8A, 0, 0, 0, 1, 0, 4, 0, 0xCC, 0, 0, 0, 0xC4, 0];
        response.extend_from_slice(&value.to_le_bytes());
        reply(peer, &request, Some(&response)).await?;
    }
}

#[tokio::test]
async fn device_metadata_is_charged_before_plan_allocation_or_native_io() -> anyhow::Result<()> {
    let (client, mut peer) =
        connected(rust_ethernet_ip::request::MessagingMode::UnconnectedSend).await?;
    let mut fixture = ManagedFixture::new(client)?;
    Arc::get_mut(&mut fixture.device)
        .ok_or_else(|| anyhow::anyhow!("shared fixture device"))?
        .device_name = "n".repeat(100_000);
    Arc::get_mut(&mut fixture.handle.inner)
        .ok_or_else(|| anyhow::anyhow!("shared fixture channel"))?
        .config
        .max_pending_bytes = 250_000;
    let device: Arc<dyn RuntimeDevice> = Arc::clone(&fixture.device) as Arc<dyn RuntimeDevice>;
    let point: Arc<dyn RuntimePoint> = Arc::clone(&fixture.point) as Arc<dyn RuntimePoint>;
    let points: Arc<[Arc<dyn RuntimePoint>]> = Arc::from([point]);
    let items = [(device, points)];
    let context = CollectionContext::new(
        CollectionIdentity {
            generation: IngressGeneration {
                config_epoch: 1,
                session_epoch: 1,
            },
            attempt: 1,
        },
        CollectionPoint::from_items(&items)?,
        Instant::now() + Duration::from_secs(1),
        tokio_util::sync::CancellationToken::new(),
        staging(),
    )?;
    assert!(fixture.handle.collect_data(&items, context).await.is_err());
    assert!(fixture.pool.check().is_ok());
    assert!(fixture.pool.clients[0].client.lock().await.is_some());
    let mut byte = [0];
    assert!(
        tokio::time::timeout(Duration::from_millis(20), peer.read(&mut byte))
            .await
            .is_err()
    );
    Ok(())
}

#[tokio::test]
async fn packed_boolean_32_uses_second_dword_and_rejects_a_different_storage_type(
) -> anyhow::Result<()> {
    for code in [0xD3, 0xC8] {
        let (client, mut peer) =
            connected(rust_ethernet_ip::request::MessagingMode::UnconnectedSend).await?;
        let fixture = ManagedFixture::new(client)?;
        let mut point = fixture.point.as_ref().clone();
        point.target = crate::types::ScalarTarget::try_from((
            serde_json::json!({"tagName":"Flags[32]","addressKind":"packedBooleanElement"}),
            DataType::Boolean,
        ))?;
        point.data_type = DataType::Boolean;
        let value = NGValue::Boolean(true);
        let binding = fixture.handle.resolve_control_binding(
            control_context::authority_id(),
            ControlBindingRequest::Point {
                device: fixture.device.as_ref(),
                point: &point,
                value: &value,
            },
        )?;
        let journal = Arc::new(control_context::JournalProbe::new(Some(16 * 1024)));
        let context = control_context::context(
            fixture.device.as_ref(),
            binding,
            Duration::from_secs(1),
            Some(Arc::clone(&journal)),
        );
        let device: Arc<dyn RuntimeDevice> = Arc::clone(&fixture.device) as Arc<dyn RuntimeDevice>;
        let point: Arc<dyn RuntimePoint> = Arc::new(point);
        let target = async {
            let query = data_request(&mut peer).await?;
            assert_eq!(&query[50..62], b"\x4c\x05\x91\x05Flags\x00\x28\x01");
            assert_eq!(journal.dispatches.load(Ordering::Acquire), 0);
            reply(
                &mut peer,
                &query,
                Some(&[0xCC, 0, 0, 0, code, 0, 16, 0, 0, 0]),
            )
            .await?;
            if code == 0xD3 {
                let write = data_request(&mut peer).await?;
                assert_eq!(
                    &write[50..72],
                    b"\x4e\x05\x91\x05Flags\x00\x28\x01\x04\x00\x01\x00\x00\x00\xff\xff\xff\xff"
                );
                assert_eq!(journal.dispatches.load(Ordering::Acquire), 1);
                let current = 128u32;
                let or = u32::from_le_bytes(write[64..68].try_into()?);
                let and = u32::from_le_bytes(write[68..72].try_into()?);
                assert_eq!(
                    (current | or) & and,
                    129,
                    "RMW preserves a different bit changed after the metadata read"
                );
                write_reply(&mut peer, &write, &[0xCE, 0, 0, 0]).await?;
            }
            Ok::<_, anyhow::Error>(())
        };
        let (result, target) = tokio::join!(
            fixture.handle.write_point(device, point, &value, context),
            target
        );
        target?;
        let result = result?;
        if code == 0xD3 {
            assert!(matches!(result, ControlOutcome::ServiceAccepted { .. }));
        } else {
            assert!(matches!(result, ControlOutcome::NotSent { .. }));
            assert_eq!(journal.dispatches.load(Ordering::Acquire), 0);
            let mut byte = [0];
            assert!(
                tokio::time::timeout(Duration::from_millis(20), peer.read(&mut byte))
                    .await
                    .is_err()
            );
        }
        assert!(fixture.pool.check().is_ok());
        assert!(fixture.pool.clients[0].client.lock().await.is_some());
    }
    Ok(())
}

#[tokio::test]
async fn packed_bool_collection_31_and_32_share_words_and_preserve_type_identity(
) -> anyhow::Result<()> {
    for wrong_second_type in [false, true] {
        let (client, mut peer) =
            connected(rust_ethernet_ip::request::MessagingMode::UnconnectedSend).await?;
        let mut fixture = ManagedFixture::new(client)?;
        Arc::get_mut(&mut fixture.handle.inner)
            .ok_or_else(|| anyhow::anyhow!("shared fixture channel"))?
            .config
            .batch_size = 1;
        let mut points: Vec<Arc<dyn RuntimePoint>> = Vec::new();
        for (id, tag, kind, data_type) in [
            (
                1,
                "Flags[0]",
                crate::types::TagAddressKind::Scalar,
                DataType::UInt32,
            ),
            (
                2,
                "Flags[31]",
                crate::types::TagAddressKind::PackedBooleanElement,
                DataType::Boolean,
            ),
            (
                3,
                "Flags[1]",
                crate::types::TagAddressKind::Scalar,
                DataType::UInt32,
            ),
            (
                4,
                "Flags[32]",
                crate::types::TagAddressKind::PackedBooleanElement,
                DataType::Boolean,
            ),
        ] {
            let mut point = fixture.point.as_ref().clone();
            point.id = id;
            point.key = format!("point-{id}");
            point.target = crate::types::ScalarTarget::try_from((
                serde_json::json!({"tagName":tag,"addressKind":kind}),
                data_type,
            ))?;
            point.data_type = data_type;
            points.push(Arc::new(point));
        }
        let device: Arc<dyn RuntimeDevice> = Arc::clone(&fixture.device) as Arc<dyn RuntimeDevice>;
        let points: Arc<[Arc<dyn RuntimePoint>]> = points.into();
        let items = [(device, points)];
        let context = CollectionContext::new(
            CollectionIdentity {
                generation: IngressGeneration {
                    config_epoch: 1,
                    session_epoch: 1,
                },
                attempt: 1,
            },
            CollectionPoint::from_items(&items)?,
            Instant::now() + Duration::from_secs(1),
            tokio_util::sync::CancellationToken::new(),
            staging(),
        )?;
        let target = async {
            for (index, value) in [(0, 0x8000_0000u32), (1, 1)] {
                let request = data_request(&mut peer).await?;
                let mut expected = b"\x4c\x05\x91\x05Flags\x00\x28\x00".to_vec();
                expected[11] = index;
                assert_eq!(&request[60..72], expected);
                let code = if index == 1 && wrong_second_type {
                    0xC8
                } else {
                    0xD3
                };
                let mut response = vec![0x8A, 0, 0, 0, 1, 0, 4, 0, 0xCC, 0, 0, 0, code, 0];
                response.extend_from_slice(&value.to_le_bytes());
                reply(&mut peer, &request, Some(&response)).await?;
            }
            Ok::<_, anyhow::Error>(())
        };
        let (result, target) = tokio::join!(fixture.handle.collect_data(&items, context), target);
        target?;
        let result = result?;
        assert_eq!(result.fully_observed(), !wrong_second_type);
        let samples = result
            .data()
            .iter()
            .filter_map(|data| match data {
                ng_gateway_sdk::northward::NorthwardData::Telemetry(data) => Some(&data.values),
                _ => None,
            })
            .flatten()
            .collect::<Vec<_>>();
        assert_eq!(samples.len(), if wrong_second_type { 3 } else { 4 });
        assert!(samples
            .iter()
            .any(|sample| sample.point_id == 2 && sample.value == Some(NGValue::Boolean(true))));
        assert!(samples
            .iter()
            .any(|sample| sample.point_id == 3 && sample.value == Some(NGValue::UInt32(1))));
        if !wrong_second_type {
            assert!(
                samples
                    .iter()
                    .any(|sample| sample.point_id == 4
                        && sample.value == Some(NGValue::Boolean(true)))
            );
        }
        assert!(fixture.pool.check().is_ok());
    }
    Ok(())
}

#[tokio::test]
async fn numeric_first_alias_cannot_hide_text_storage_admitted_by_a_shared_target(
) -> anyhow::Result<()> {
    let (client, mut peer) =
        connected(rust_ethernet_ip::request::MessagingMode::UnconnectedSend).await?;
    let fixture = ManagedFixture::new(client)?;
    let mut text = fixture.point.as_ref().clone();
    text.id = 2;
    text.key = "text-alias".into();
    text.data_type = DataType::String;
    text.target = crate::types::ScalarTarget::try_from((
        serde_json::json!({"tagName":"Counter"}),
        DataType::String,
    ))?;
    let numeric: Arc<dyn RuntimePoint> = Arc::clone(&fixture.point) as Arc<dyn RuntimePoint>;
    let device: Arc<dyn RuntimeDevice> = Arc::clone(&fixture.device) as Arc<dyn RuntimeDevice>;
    let points: Arc<[Arc<dyn RuntimePoint>]> = Arc::from([numeric, Arc::new(text)]);
    let items = [(device, points)];
    let context = CollectionContext::new(
        CollectionIdentity {
            generation: IngressGeneration {
                config_epoch: 1,
                session_epoch: 1,
            },
            attempt: 1,
        },
        CollectionPoint::from_items(&items)?,
        Instant::now() + Duration::from_secs(2),
        tokio_util::sync::CancellationToken::new(),
        staging(),
    )?;
    let target = async {
        let leaf = [0xCC, 0, 0, 0, 0xD0, 0, 3, 0, b't', b'a', b'g'];
        let probe = data_request(&mut peer).await?;
        assert_eq!(probe[if probe[40] == 0x52 { 50 } else { 40 }], 0x4C);
        reply(&mut peer, &probe, Some(&leaf)).await?;
        let read = data_request(&mut peer).await?;
        let at = if read[40] == 0x52 { 50 } else { 40 };
        assert_eq!(&read[at..at + 8], &[0x0A, 2, 0x20, 2, 0x24, 1, 1, 0]);
        let mut data = vec![0x8A, 0, 0, 0, 1, 0, 4, 0];
        data.extend_from_slice(&leaf);
        reply(&mut peer, &read, Some(&data)).await?;
        Ok::<_, anyhow::Error>(())
    };
    let (result, target) = tokio::join!(fixture.handle.collect_data(&items, context), target);
    target?;
    let outcome = result?;
    assert!(!outcome.fully_observed());
    let values = outcome
        .data()
        .iter()
        .filter_map(|data| match data {
            ng_gateway_sdk::northward::NorthwardData::Telemetry(data) => Some(&data.values),
            _ => None,
        })
        .flatten()
        .collect::<Vec<_>>();
    assert_eq!(values.len(), 1);
    assert_eq!(values[0].point_id, 2);
    assert_eq!(values[0].value, Some(NGValue::String(Arc::from("tag"))));
    assert!(fixture.pool.clients[0].client.lock().await.is_some());
    Ok(())
}
