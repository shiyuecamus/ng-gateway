//! Isolated native transport tests. No field-device addresses are used.

use anyhow::{Error as AnyhowError, Result as AnyhowResult};
use control_context::{Input, JournalProbe};
use ng_gateway_test_support::control_context::{self, Input as ControlContextInput};
use rust_ethernet_ip_protocol::values::{TextEncoding, ValueCodec};
use tokio_util::sync::CancellationToken;
#[path = "authority.rs"]
mod authority;
use super::EthernetIpHandle;
use crate::{
    control::{binding as control_binding, prepare as prepare_control, PreparedTagWrite},
    test_support::{
        fixture::{self as test_support_fixture, connected, ManagedFixture},
        native::{self, execute_native_control, read_physical},
        wire::{self as test_support_wire, data_request, handshake, reply, write_reply},
    },
    types::{EthernetIpChannel, EthernetIpDevice, EthernetIpPoint, TagAddressKind, TagTarget},
};
use ng_gateway_models::{
    collection::{CollectionPlanCacheKey, SessionCapabilities},
    control::phase::ControlSendPhase,
    generation::{ActivationGeneration, ConfigEpoch, SessionEpoch, SessionGeneration},
    value::{data_type::DataType, NGValue},
};
use ng_gateway_sdk::{
    admission::ByteBudget,
    collection::{
        plan::CollectionPlan, CollectionContext, CollectionIdentity, CollectionOutcome,
        PointCollectionStatus,
    },
    control::{ControlBindingRequest, ControlOutcome},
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

use chrono::{DateTime, Utc};
use rust_ethernet_ip::{
    client::{
        controller::SymbolicModel,
        operation::Operation,
        schema::SchemaLimits,
        selection::{AddressKind, TagSelection},
        ConnectionPolicy as ClientConnectionPolicy, MessagingMode, ReadTarget,
    },
    error::EtherNetIpError,
    BatchError, EipClient, PlcValue, Result as RustEthernetIpResult, RoutePath, TagPath,
};
use serde::Deserialize;
use std::{
    future::Future,
    io::Result as StdResult,
    pin::Pin,
    str::from_utf8,
    sync::{
        atomic::{AtomicBool, AtomicUsize, Ordering},
        Arc,
    },
    task::{Context, Poll, Waker},
    time::{Duration, Instant, SystemTime},
};
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufStream, ReadBuf},
    net::{TcpListener, TcpStream},
    sync::oneshot,
    time,
};

fn options(_mode: MessagingMode, deadline: Instant) -> RustEthernetIpResult<Operation> {
    native::operation(
        deadline,
        CancellationToken::new(),
        CancellationToken::new(),
        65535,
    )
}
fn staging() -> ByteBudget {
    {
        let root = ByteBudget::control_bytes().expect("test root layout");
        ByteBudget::try_new(root.checked_add(8 * 1024 * 1024).expect("test quota total"))
            .expect("test budget admission")
    }
}

async fn collect_compiled(
    handle: &EthernetIpHandle,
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
    let compiled = handle.compile_collection_plan(items, context.plan(), key, &handle.staging)?;
    handle.execute_compiled_plan(&compiled, context).await
}

async fn dropped_native_request_retires_epoch(control: bool) -> AnyhowResult<()> {
    let (client, mut peer) = connected(MessagingMode::UnconnectedSend).await?;
    let fixture = ManagedFixture::new(client)?;
    let device: Arc<dyn RuntimeDevice> = Arc::clone(&fixture.device) as Arc<dyn RuntimeDevice>;
    let point: Arc<dyn RuntimePoint> = Arc::clone(&fixture.point) as Arc<dyn RuntimePoint>;
    let points: Arc<[Arc<dyn RuntimePoint>]> = Arc::from([point]);
    let items = [(device, points)];
    let collection = CollectionContext::new(
        CollectionIdentity {
            generation: IngressGeneration {
                config_epoch: ConfigEpoch::initial(),
                session_epoch: SessionEpoch::initial(),
            },
            attempt: 1,
        },
        CollectionPlan::from_items(&items, staging())?,
        Instant::now() + Duration::from_secs(2),
        CancellationToken::new(),
    )?;
    let writes = vec![PreparedTagWrite {
        address: TagSelection::try_from((&TagPath::parse("Counter")?, AddressKind::Atomic))?,
        value: PlcValue::Dint(17),
    }];
    let context = Input::new()
        .expect("standalone original control input")
        .context(
            fixture.device.as_ref(),
            control_binding(control_context::authority_id(), &writes),
            Duration::from_secs(2),
            Some(Arc::new(JournalProbe::new(Some(16 * 1024)))),
        );
    let (observed, sent) = oneshot::channel();
    let operation = async {
        let request = async {
            if control {
                fixture
                    .handle
                    .dispatch_writes(writes, context, ControlSendPhase::ParameterWrite)
                    .await
                    .map(|_| ())
            } else {
                collect_compiled(&fixture.handle, &items, collection)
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
        Ok::<_, AnyhowError>(())
    };
    let target = async {
        let request = time::timeout(Duration::from_secs(1), data_request(&mut peer)).await??;
        assert_eq!(request[50], if control { 0x4D } else { 0x4C });
        observed
            .send(())
            .map_err(|_| anyhow::anyhow!("observation receiver retired prematurely"))?;
        let mut byte = [0];
        assert_eq!(
            time::timeout(Duration::from_secs(1), peer.read(&mut byte)).await??,
            0
        );
        Ok::<_, AnyhowError>(())
    };
    let (operation, target) = tokio::join!(operation, target);
    operation?;
    target?;
    Ok(())
}

#[tokio::test]
async fn dropping_pending_collection_retires_its_pool_epoch() -> AnyhowResult<()> {
    dropped_native_request_retires_epoch(false).await
}

#[tokio::test]
async fn dropping_pending_control_retires_its_pool_epoch() -> AnyhowResult<()> {
    dropped_native_request_retires_epoch(true).await
}

#[tokio::test]
async fn audit_capacity_refusal_precedes_profile_reads_and_preserves_the_idle_pool(
) -> AnyhowResult<()> {
    let (client, mut peer) = connected(MessagingMode::UnconnectedSend).await?;
    let fixture = ManagedFixture::new(client)?;
    let writes = vec![PreparedTagWrite {
        address: TagSelection::try_from((&TagPath::parse("Text")?, AddressKind::Atomic))?,
        value: PlcValue::String("value".into()),
    }];
    let journal = Arc::new(JournalProbe::new(Some(64)));
    let context = Input::new()
        .expect("standalone original control input")
        .context(
            fixture.device.as_ref(),
            control_binding(control_context::authority_id(), &writes),
            Duration::from_secs(1),
            Some(Arc::clone(&journal)),
        );
    let result = fixture
        .handle
        .dispatch_writes(writes, context, ControlSendPhase::ParameterWrite)
        .await;
    assert!(matches!(result, Err(DriverError::ResourceExhausted { .. })));
    assert_eq!(journal.preflights.load(Ordering::Acquire), 1);
    assert_eq!(journal.dispatches.load(Ordering::Acquire), 0);
    assert!(fixture.pool.check().is_ok());
    assert!(fixture.pool.clients[0].client.lock().await.is_some());
    let mut byte = [0];
    assert!(
        time::timeout(Duration::from_millis(20), peer.read(&mut byte))
            .await
            .is_err()
    );
    Ok(())
}

#[tokio::test]
async fn complete_native_status_and_unsent_tail_fit_the_admitted_audit_envelope() -> AnyhowResult<()>
{
    let (client, mut peer) = connected(MessagingMode::UnconnectedSend).await?;
    let fixture = ManagedFixture::new(client)?;
    let writes = (0..3)
        .map(|index| {
            Ok(PreparedTagWrite {
                address: TagSelection::try_from((
                    &TagPath::parse(&format!("Counter{index}"))?,
                    AddressKind::Atomic,
                ))?,
                value: PlcValue::Dint(17),
            })
        })
        .collect::<RustEthernetIpResult<Vec<_>>>()?;
    let journal = Arc::new(JournalProbe::new(Some(16 * 1024)));
    let context = Input::new()
        .expect("standalone original control input")
        .context(
            fixture.device.as_ref(),
            control_binding(control_context::authority_id(), &writes),
            Duration::from_secs(1),
            Some(Arc::clone(&journal)),
        );
    let words = vec![u16::MAX; usize::from(u8::MAX)];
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
        Ok::<_, AnyhowError>(())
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
        time::timeout(Duration::from_millis(20), peer.read(&mut byte))
            .await
            .is_err()
    );
    Ok(())
}

#[tokio::test]
async fn rejected_string_profile_is_known_unsent_without_a_dispatch_grant() -> AnyhowResult<()> {
    let (client, mut peer) = connected(MessagingMode::UnconnectedSend).await?;
    let fixture = ManagedFixture::new(client)?;
    let writes = vec![PreparedTagWrite {
        address: TagSelection::try_from((&TagPath::parse("Text")?, AddressKind::Atomic))?,
        value: PlcValue::String("value".into()),
    }];
    let journal = Arc::new(JournalProbe::new(Some(16 * 1024)));
    let context = Input::new()
        .expect("standalone original control input")
        .context(
            fixture.device.as_ref(),
            control_binding(control_context::authority_id(), &writes),
            Duration::from_secs(1),
            Some(Arc::clone(&journal)),
        );
    let target = async {
        let read = data_request(&mut peer).await?;
        assert_eq!(read[50], 0x4C);
        assert_eq!(journal.dispatches.load(Ordering::Acquire), 0);
        reply(&mut peer, &read, Some(&[0xCC, 0, 5, 1, 0x34, 0x12])).await?;
        Ok::<_, AnyhowError>(())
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
        time::timeout(Duration::from_millis(20), peer.read(&mut byte))
            .await
            .is_err()
    );
    Ok(())
}

#[tokio::test]
async fn known_unsent_tail_after_an_accepted_write_is_exact_partial_acceptance() -> AnyhowResult<()>
{
    let (client, mut peer) = connected(MessagingMode::UnconnectedSend).await?;
    let fixture = ManagedFixture::new(client)?;
    let writes = vec![
        PreparedTagWrite {
            address: TagSelection::try_from((&TagPath::parse("Counter")?, AddressKind::Atomic))?,
            value: PlcValue::Dint(17),
        },
        PreparedTagWrite {
            address: TagSelection::try_from((&TagPath::parse("Text")?, AddressKind::Atomic))?,
            value: PlcValue::String("a".repeat(83)),
        },
    ];
    let journal = Arc::new(JournalProbe::new(Some(16 * 1024)));
    let context = Input::new()
        .expect("standalone original control input")
        .context(
            fixture.device.as_ref(),
            control_binding(control_context::authority_id(), &writes),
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
        // Return the requested attributes in the same order as the native request.
        let attributes = vec![
            0x83, 0, 0, 0, 4, 0, 1, 0, 0, 0, 0xCE, 0x0F, 2, 0, 0, 0, 2, 0, 4, 0, 0, 0, 15, 0, 0, 0,
            5, 0, 0, 0, 88, 0, 0, 0,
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

        // DATA[82] refuses the 83-byte value during preparation, before a final guard.
        Ok::<_, AnyhowError>(())
    };
    let operation = async {
        let outcome = fixture
            .handle
            .dispatch_writes(writes, context, ControlSendPhase::Action)
            .await?;
        let ControlOutcome::PartialServiceAcceptance { evidence } = outcome else {
            return Err(anyhow::anyhow!(
                "expected one accepted write and one known-unsent write, got {outcome:?}"
            ));
        };
        assert_eq!(evidence["acceptedRequests"], 1);
        assert_eq!(evidence["unsentRequests"], 1);
        assert_eq!(evidence["writerBoundaryEntered"], false);
        assert_eq!(
            evidence["reason"],
            "String too long: max length is 82, but got 83"
        );
        Ok::<_, AnyhowError>(())
    };
    time::timeout(Duration::from_secs(2), async {
        tokio::try_join!(operation, target)
    })
    .await??;
    assert_eq!(journal.dispatches.load(Ordering::Acquire), 1);
    assert!(fixture.pool.check().is_ok());
    let mut byte = [0];
    assert!(
        time::timeout(Duration::from_millis(20), peer.read(&mut byte))
            .await
            .is_err()
    );
    Ok(())
}

#[tokio::test]
async fn local_string_limit_rejects_only_its_leaf_and_preserves_numeric_collection(
) -> AnyhowResult<()> {
    let (client, mut peer) = test_support_fixture::connected_with_codec(
        MessagingMode::UnconnectedSend,
        ValueCodec::new(TextEncoding::Latin1, 3)?,
    )
    .await?;
    let mut fixture = ManagedFixture::new(client)?;
    Arc::get_mut(&mut fixture.handle.inner)
        .ok_or_else(|| anyhow::anyhow!("shared test configuration"))?
        .config
        .max_string_bytes = 3;
    let mut text = fixture.point.as_ref().clone();
    text.id = 2;
    text.key = "text".into();
    text.target = TagTarget::try_from((serde_json::json!({"tagName":"Text"}), DataType::String))?;
    text.data_type = DataType::String;
    let device: Arc<dyn RuntimeDevice> = Arc::clone(&fixture.device) as Arc<dyn RuntimeDevice>;
    let numeric: Arc<dyn RuntimePoint> = Arc::clone(&fixture.point) as Arc<dyn RuntimePoint>;
    let points: Arc<[Arc<dyn RuntimePoint>]> =
        Arc::from([Arc::new(text) as Arc<dyn RuntimePoint>, numeric]);
    let items = [(device, points)];
    let context = CollectionContext::new(
        CollectionIdentity {
            generation: IngressGeneration {
                config_epoch: ConfigEpoch::initial(),
                session_epoch: SessionEpoch::initial(),
            },
            attempt: 1,
        },
        CollectionPlan::from_items(&items, staging())?,
        Instant::now() + Duration::from_secs(1),
        CancellationToken::new(),
    )?;
    let target = async {
        // One metadata probe precedes the original two bare application reads.
        let probe = data_request(&mut peer).await?;
        let at = if probe[40] == 0x52 { 50 } else { 40 };
        assert_eq!(probe[at], 0x4C);
        assert!(probe[at..].windows(4).any(|bytes| bytes == b"Text"));
        reply(
            &mut peer,
            &probe,
            Some(&[0xCC, 0, 0, 0, 0xD0, 0, 4, 0, b't', b'e', b's', b't']),
        )
        .await?;
        for (name, value) in [
            (
                "Text",
                &[0xCC, 0, 0, 0, 0xD0, 0, 4, 0, b't', b'e', b's', b't'][..],
            ),
            ("Counter", &[0xCC, 0, 0, 0, 0xC4, 0, 17, 0, 0, 0][..]),
        ] {
            let read = data_request(&mut peer).await?;
            let at = if read[40] == 0x52 { 50 } else { 40 };
            assert_eq!(read[at], 0x4C);
            assert!(read[at..]
                .windows(name.len())
                .any(|bytes| bytes == name.as_bytes()));
            reply(&mut peer, &read, Some(value)).await?;
        }
        Ok::<_, AnyhowError>(())
    };
    let (result, target) = tokio::join!(collect_compiled(&fixture.handle, &items, context), target);
    target?;
    let result = result?;
    assert!(!result.fully_observed());
    let values = result
        .data()
        .iter()
        .filter_map(|data| match data {
            NorthwardData::Telemetry(data) => Some(&data.values),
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

#[derive(Deserialize)]
struct PackedVector {
    logical_index: u32,
    native_write_target: String,
    native_bit: u8,
    native_request_path: String,
}

#[derive(Deserialize)]
struct WriteVector {
    tag: String,
    bit: u8,
    width: usize,
    request: String,
    set: bool,
}

#[derive(Deserialize)]
struct ReferenceVectors<T> {
    vectors: Vec<T>,
}

fn reference_octets(text: &str) -> AnyhowResult<Vec<u8>> {
    let (pairs, remainder) = text.as_bytes().as_chunks::<2>();
    anyhow::ensure!(
        remainder.is_empty() && !pairs.is_empty(),
        "Incomplete reference octet"
    );
    pairs
        .iter()
        .map(|pair| Ok(u8::from_str_radix(from_utf8(pair)?, 16)?))
        .collect()
}

#[test]
fn packed_boolean_paths_match_independent_producer() -> AnyhowResult<()> {
    let fixture: ReferenceVectors<PackedVector> = serde_json::from_str(include_str!(
        "../../fixtures/native-vectors/pycomm3-packed-bools.json"
    ))?;
    assert_eq!(fixture.vectors.len(), 8);
    for vector in fixture.vectors {
        let logical = TagPath::parse(&format!("Flags[{}]", vector.logical_index))?;
        let address = TagSelection::try_from((&logical, AddressKind::PackedBoolean))?;
        assert_eq!(address.name(), vector.native_write_target);
        assert_eq!(address.bit(), Some(vector.native_bit));
        let request = reference_octets(&vector.native_request_path)?;
        assert_eq!(usize::from(request[0]) * 2, address.path().len());
        assert_eq!(&request[1..], address.path());
    }
    Ok(())
}

#[tokio::test]
async fn atomic_updates_match_independent_storage_masks() -> AnyhowResult<()> {
    let fixture: ReferenceVectors<WriteVector> = serde_json::from_str(include_str!(
        "../../fixtures/native-vectors/libplctag-rmw.json"
    ))?;
    assert_eq!(fixture.vectors.len(), 8);
    for vector in fixture.vectors {
        let (client, mut peer) = connected(MessagingMode::DirectCip).await?;
        let selector = format!("{}.{}", vector.tag, vector.bit);
        let expected = reference_octets(&vector.request)?;
        let target = async {
            let read = data_request(&mut peer).await?;
            assert_eq!(read[40], 0x4c);
            let code = match vector.width {
                1 => 0xc2,
                2 => 0xc3,
                4 => 0xc4,
                8 => 0xc5,
                _ => anyhow::bail!("Unknown integer width"),
            };
            let mut profile = vec![0xcc, 0, 0, 0, code, 0];
            profile.resize(6 + vector.width, 0);
            reply(&mut peer, &read, Some(&profile)).await?;
            let request = data_request(&mut peer).await?;
            assert_eq!(&request[40..], expected.as_slice(), "{selector}");
            write_reply(&mut peer, &request, &[0xce, 0, 0, 0]).await?;
            Ok::<_, AnyhowError>(())
        };
        let write = async {
            let completion = execute_native_control(
                client,
                &selector,
                PlcValue::Bool(vector.set),
                options(
                    MessagingMode::DirectCip,
                    Instant::now() + Duration::from_secs(3),
                )?,
            )
            .await?;
            assert_eq!(
                (completion.status.service, completion.status.status),
                (0xce, 0)
            );
            Ok::<_, AnyhowError>(())
        };
        time::timeout(Duration::from_secs(5), async {
            tokio::try_join!(target, write)
        })
        .await??;
    }
    Ok(())
}

#[tokio::test]
async fn integer_bit_control_is_atomic_and_alias_reads_share_one_native_service() -> AnyhowResult<()>
{
    let (client, mut peer) = connected(MessagingMode::DirectCip).await?;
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
        assert_eq!(&reads[40..], b"\x4c\x07\x91\x0bControlWord\x00\x01\x00");
        let mut response = vec![0xCC, 0, 0, 0, 0xC4, 0];
        response.extend_from_slice(&actual.to_le_bytes());
        reply(&mut peer, &reads, Some(&response)).await?;
        let mut byte = [0];
        assert_eq!(
            time::timeout(Duration::from_secs(1), peer.read(&mut byte)).await??,
            0
        );
        Ok::<_, AnyhowError>(())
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
        assert_eq!(completed.status.status, 0);
        let read = read_physical(
            completed.client,
            &["ControlWord"],
            &[0xC4],
            options(
                MessagingMode::DirectCip,
                Instant::now() + Duration::from_secs(1),
            )?,
        )
        .await?;
        let received = read.1[0].received_at;
        assert!(read.1.iter().all(|value| value.received_at == received));
        assert_eq!(read.1.len(), 1);
        let raw = read.1[0]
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
            let logical = TagPath::parse(name)?;
            let address = TagSelection::try_from((&logical, AddressKind::Atomic))?;
            Ok(address.project(raw, read.1[0].wire_type)?.into_owned())
        })
        .collect::<RustEthernetIpResult<Vec<_>>>()?;
        assert_eq!(
            values,
            [
                PlcValue::Dint((1 << 17) | 4),
                PlcValue::Bool(true),
                PlcValue::Bool(true),
                PlcValue::Bool(false)
            ]
        );
        drop(read.0);
        Ok::<_, AnyhowError>(())
    };
    let (control, target) = tokio::join!(control, target);
    control?;
    target?;
    Ok(())
}

#[tokio::test]
async fn more_poll_batches_than_pool_slots_start_native_io_without_admission_deadlock(
) -> AnyhowResult<()> {
    let (client, mut peer) = connected(MessagingMode::UnconnectedSend).await?;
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
    handle.attach_pool(Arc::new(test_support_fixture::pool(
        vec![client],
        CancellationToken::new(),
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
                target: TagTarget::try_from((serde_json::json!({"tagName":format!("Counter{id}"),"addressKind":TagAddressKind::Scalar}),DataType::Int32))?,
            }) as Arc<dyn RuntimePoint>)
        })
        .collect::<AnyhowResult<Vec<_>>>()?
        .into();
    let items = [(device, points)];
    let context = CollectionContext::new(
        CollectionIdentity {
            generation: IngressGeneration {
                config_epoch: ConfigEpoch::initial(),
                session_epoch: SessionEpoch::initial(),
            },
            attempt: 1,
        },
        CollectionPlan::from_items(&items, {
            let root = ByteBudget::control_bytes().expect("test root layout");
            ByteBudget::try_new(root.checked_add(2 * 1024 * 1024).expect("test quota total"))
                .expect("test budget admission")
        })?,
        Instant::now() + Duration::from_secs(1),
        CancellationToken::new(),
    )?;
    let observe = async move {
        let request = time::timeout(Duration::from_millis(250), data_request(&mut peer)).await??;
        assert!(!request.is_empty());
        drop(peer);
        Ok::<_, AnyhowError>(())
    };
    let (_, evidence) = tokio::join!(collect_compiled(&handle, &items, context), observe);
    evidence?;
    Ok(())
}

#[tokio::test]
async fn rejection_never_replays_with_direct_cip() -> AnyhowResult<()> {
    let (client, mut peer) = connected(MessagingMode::UnconnectedSend).await?;
    let response = async {
        let request = data_request(&mut peer).await?;
        assert_eq!(request[40], 0x52);
        assert_eq!(request[50], 0x4D);
        reply(&mut peer, &request, Some(&[0xD2, 0, 8, 0])).await?;
        let mut byte = [0];
        assert_eq!(
            time::timeout(Duration::from_millis(100), peer.read(&mut byte)).await??,
            0,
            "an unconfirmed inner write must close without a direct replay"
        );
        Ok::<_, AnyhowError>(())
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
        Err(failure) if failure.writer_entered
            && failure.client.is_none()
            && matches!(&failure.error,EtherNetIpError::RemoteReply(reply) if reply.service==0xD2 && reply.status==8 && reply.additional_status.is_empty())
    ));
    Ok(())
}

#[tokio::test]
async fn router_timeout_after_forwarding_preserves_uncertainty_status_and_unsent_tail(
) -> AnyhowResult<()> {
    for (accepted_prefix, word_count) in [(0, 1), (1, usize::from(u8::MAX))] {
        let (client, mut peer) = connected(MessagingMode::UnconnectedSend).await?;
        let fixture = ManagedFixture::new(client)?;
        let total = accepted_prefix + 2;
        let writes = (0..total)
            .map(|index| {
                Ok(PreparedTagWrite {
                    address: TagSelection::try_from((
                        &TagPath::parse(&format!("Counter{index}"))?,
                        AddressKind::Atomic,
                    ))?,
                    value: PlcValue::Dint(7),
                })
            })
            .collect::<RustEthernetIpResult<Vec<_>>>()?;
        let journal = Arc::new(JournalProbe::new(Some(16 * 1024)));
        let context = Input::new()
            .expect("standalone original control input")
            .context(
                fixture.device.as_ref(),
                control_binding(control_context::authority_id(), &writes),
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
                time::timeout(Duration::from_secs(1), peer.read(&mut byte)).await??,
                0,
                "router timeout replayed a write or retained the old native transport"
            );
            Ok::<_, AnyhowError>(())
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
        // Additional words are preserved separately from the bounded display reason.
        assert_eq!(evidence["reasonTruncated"], false);
        assert_eq!(
            evidence["reason"],
            "Remote CIP service 0xD2 refused with status 0x01"
        );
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
async fn explicit_direct_mode_checks_matching_service() -> AnyhowResult<()> {
    for (service, accepted) in [(0xCD, true), (0xCC, false)] {
        let (client, mut peer) = connected(MessagingMode::DirectCip).await?;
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
async fn route_shared_owner_and_expired_deadline_reject_without_bytes() -> AnyhowResult<()> {
    for case in 0..3 {
        let (mut client, mut peer) = connected(MessagingMode::DirectCip).await?;
        let clone = if case == 1 {
            Some(client.clone())
        } else {
            None
        };
        if case == 0 {
            client.set_route_path(RoutePath::new().add_slot(1));
        }
        let deadline = Instant::now()
            + if case == 2 {
                Duration::from_millis(50)
            } else {
                Duration::from_secs(1)
            };
        let operation = options(MessagingMode::DirectCip, deadline)?;
        if case == 2 {
            time::sleep_until(deadline.into()).await;
        }
        let result = execute_native_control(client, "Counter", PlcValue::Dint(7), operation).await;
        let Err(failure) = result else {
            return Err(anyhow::anyhow!(
                "preparation unexpectedly accepted case {case}"
            ));
        };
        assert!(!failure.writer_entered);
        if case == 2 {
            assert!(matches!(failure.error, EtherNetIpError::Timeout(_)));
        }
        let mut byte = [0];
        if case == 1 {
            assert!(matches!(
                &failure.error,
                EtherNetIpError::Protocol(reason)
                    if reason == "Prepared native write requires sole transport ownership"
            ));
            assert!(failure.client.is_none());
            assert!(
                time::timeout(Duration::from_millis(30), peer.read(&mut byte))
                    .await
                    .is_err()
            );
            drop(failure);
        } else {
            drop(failure);
            assert_eq!(
                time::timeout(Duration::from_millis(100), peer.read(&mut byte)).await??,
                0
            );
        }
        drop(clone);
    }
    Ok(())
}

#[tokio::test]
async fn dropping_owned_control_closes_native_stream() -> AnyhowResult<()> {
    let (client, mut peer) = connected(MessagingMode::DirectCip).await?;
    let operation = async {
        let result = time::timeout(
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
        Ok::<_, AnyhowError>(())
    };
    let observe = async {
        let request = data_request(&mut peer).await?;
        assert_eq!(request[40], 0x4D);
        let mut byte = [0];
        let count = time::timeout(Duration::from_secs(1), peer.read(&mut byte)).await??;
        assert_eq!(count, 0, "cancelled client must close the native stream");
        Ok::<_, AnyhowError>(())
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
    ) -> Poll<StdResult<()>> {
        Pin::new(&mut self.inner).poll_read(cx, out)
    }
}
impl AsyncWrite for GatedStream {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bytes: &[u8],
    ) -> Poll<StdResult<usize>> {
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
    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<StdResult<()>> {
        Pin::new(&mut self.inner).poll_flush(cx)
    }
    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<StdResult<()>> {
        Pin::new(&mut self.inner).poll_shutdown(cx)
    }
}

#[tokio::test]
async fn partial_write_deadline_destroys_pool_lease_before_next_operation() -> AnyhowResult<()> {
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let stream = TcpStream::connect(listener.local_addr()?).await?;
    let (mut peer, _) = listener.accept().await?;
    let probe = Arc::new(WriteProbe::default());
    let (client, handshake_result) = tokio::join!(
        native::connected_stream(
            GatedStream {
                inner: stream,
                probe: Arc::clone(&probe)
            },
            None,
            MessagingMode::DirectCip,
            SymbolicModel::Logix,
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
    let pool = Arc::new(test_support_fixture::pool(
        vec![client?],
        CancellationToken::new(),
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
        target: TagTarget::try_from((
            serde_json::json!({"tagName":"Counter","addressKind":TagAddressKind::Scalar}),
            DataType::Int32,
        ))?,
    };
    let value = NGValue::Int32(17);
    let prepare = || {
        prepare_control(
            ControlBindingRequest::Point {
                device: &device,
                point: &point,
                value: &value,
            },
            handle.inner.config.value_codec()?,
        )
    };
    let writes = prepare()?;
    let binding = control_binding(control_context::authority_id(), &writes);
    let journal = Arc::new(JournalProbe::new(Some(16 * 1024)));
    probe.stall.store(true, Ordering::Release);
    let operation = handle.dispatch_writes(
        writes,
        Input::new()
            .expect("standalone original control input")
            .context(
                &device,
                binding.clone(),
                Duration::from_millis(100),
                Some(Arc::clone(&journal)),
            ),
        ControlSendPhase::ParameterWrite,
    );
    let observer = async {
        // Preparation checks twice and dispatch revalidates once before writing.
        for _ in 0..3 {
            test_support_wire::controller_guard(&mut peer).await?;
        }
        let mut byte = [0];
        assert_eq!(peer.read(&mut byte).await?, 1);
        assert_eq!(byte[0], 0x6F);
        assert_eq!(probe.bytes.load(Ordering::Acquire), 1);
        assert_eq!(peer.read(&mut byte).await?, 0);
        Ok::<_, AnyhowError>(vec![0x6F])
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
            ControlContextInput::new()
                .expect("standalone original control input")
                .context(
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
    time::timeout(Duration::from_secs(1), peer.read_to_end(&mut bytes)).await??;
    assert_eq!(
        bytes,
        vec![0x6F],
        "destroyed lease cannot flush the remaining native packet"
    );
    Ok(())
}

#[tokio::test]
async fn only_complete_matching_negative_replies_are_definite_rejections() -> AnyhowResult<()> {
    for (wire, definite) in [
        (vec![0xCD, 0, 5, 1, 0x34, 0x12], true),
        (vec![0xCD, 1, 5, 1, 0x34, 0x12], false),
        (vec![0xCC, 0, 5, 1, 0x34, 0x12], false),
        (vec![0xCD, 0, 5, 2, 0x34, 0x12], false),
    ] {
        let (client, mut peer) = connected(MessagingMode::DirectCip).await?;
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
            matches!(outcome, Ok(completion) if completion.status.service==0xCD && completion.status.status==5 && completion.status.additional_status==[0x1234]),
            definite
        );
    }
    Ok(())
}

#[tokio::test]
async fn malformed_cpf_cannot_be_a_definite_control_result() -> AnyhowResult<()> {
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
        let (client, mut peer) = connected(MessagingMode::DirectCip).await?;
        let target = async {
            let request = data_request(&mut peer).await?;
            let mut response = request[..24].to_vec();
            response[2..4].copy_from_slice(&(body.len() as u16).to_le_bytes());
            response.extend_from_slice(&body);
            peer.write_all(&response).await?;
            Ok::<_, AnyhowError>(())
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
async fn direct_mode_cannot_accept_an_unconnected_send_envelope() -> AnyhowResult<()> {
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
            assert_eq!(completion.status.status, 0);
        }
    }
    Ok(())
}

#[tokio::test]
async fn buffered_stream_flushes_registration_and_control_under_the_original_capability(
) -> AnyhowResult<()> {
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let stream = TcpStream::connect(listener.local_addr()?).await?;
    let (mut peer, _) = listener.accept().await?;
    let (client, registered) = tokio::join!(
        native::connected_stream(
            BufStream::new(stream),
            None,
            MessagingMode::DirectCip,
            SymbolicModel::Logix,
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
    assert_eq!(completion?.status.status, 0);
    Ok(())
}

#[tokio::test]
async fn bit_aliases_share_one_physical_read_across_batch_and_pool_partitioning() -> AnyhowResult<()>
{
    let (first, mut peer1) = connected(MessagingMode::UnconnectedSend).await?;
    let (second, mut peer2) = connected(MessagingMode::UnconnectedSend).await?;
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
    fixture.pool = Arc::new(test_support_fixture::pool(
        vec![first, second],
        CancellationToken::new(),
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
    bit2.target = TagTarget::try_from((
        serde_json::json!({"tagName":"Counter.2"}),
        DataType::Boolean,
    ))?;
    bit2.data_type = DataType::Boolean;
    let mut bit17 = bit2.clone();
    bit17.id = 3;
    bit17.key = "counter-bit17".into();
    bit17.target = TagTarget::try_from((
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
                config_epoch: ConfigEpoch::initial(),
                session_epoch: SessionEpoch::initial(),
            },
            attempt: 1,
        },
        CollectionPlan::from_items(&items, staging())?,
        Instant::now() + Duration::from_secs(2),
        CancellationToken::new(),
    )?;
    let count = Arc::new(AtomicUsize::new(0));
    let stop = CancellationToken::new();
    let collect = async {
        let result = collect_compiled(&fixture.handle, &items, context).await;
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
            NorthwardData::Telemetry(data) => Some(&data.values),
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
    stop: &CancellationToken,
) -> AnyhowResult<()> {
    loop {
        let request = tokio::select! {biased;_=stop.cancelled()=>return Ok(()),request=data_request(peer)=>request?};
        assert_eq!(request[50], 0x4C);
        let ordinal = count.fetch_add(1, Ordering::AcqRel);
        let value = if ordinal == 0 { (1i32 << 17) | 4 } else { 0 };
        let mut response = vec![0xCC, 0, 0, 0, 0xC4, 0];
        response.extend_from_slice(&value.to_le_bytes());
        reply(peer, &request, Some(&response)).await?;
    }
}

#[tokio::test]
async fn device_metadata_is_charged_before_plan_allocation_or_native_io() -> AnyhowResult<()> {
    let (client, mut peer) = connected(MessagingMode::UnconnectedSend).await?;
    let mut fixture = ManagedFixture::new(client)?;
    Arc::get_mut(&mut fixture.device)
        .ok_or_else(|| anyhow::anyhow!("shared fixture device"))?
        .device_name = "n".repeat(100_000);
    Arc::get_mut(&mut fixture.handle.inner)
        .ok_or_else(|| anyhow::anyhow!("shared fixture channel"))?
        .config
        .max_pending_bytes = 250_000;
    // Output metadata belongs to the real shared gateway domain, not a
    // multiplication of borrowed names in the native working-memory policy.
    let budget = {
        let root = ByteBudget::control_bytes().expect("test root layout");
        ByteBudget::try_new(root.checked_add(100_000).expect("test quota total"))
            .expect("test budget admission")
    };
    fixture.handle.staging = budget.clone();
    let device: Arc<dyn RuntimeDevice> = Arc::clone(&fixture.device) as Arc<dyn RuntimeDevice>;
    let point: Arc<dyn RuntimePoint> = Arc::clone(&fixture.point) as Arc<dyn RuntimePoint>;
    let points: Arc<[Arc<dyn RuntimePoint>]> = Arc::from([point]);
    let items = [(device, points)];
    let context = CollectionContext::new(
        CollectionIdentity {
            generation: IngressGeneration {
                config_epoch: ConfigEpoch::initial(),
                session_epoch: SessionEpoch::initial(),
            },
            attempt: 1,
        },
        CollectionPlan::from_items(&items, budget.clone())?,
        Instant::now() + Duration::from_secs(1),
        CancellationToken::new(),
    )?;
    assert!(matches!(
        collect_compiled(&fixture.handle, &items, context).await,
        Err(DriverError::ResourceExhausted { .. })
    ));
    assert_eq!(
        budget.used_bytes(),
        ByteBudget::control_bytes().expect("root layout")
    );
    assert!(fixture.pool.check().is_ok());
    assert!(fixture.pool.clients[0].client.lock().await.is_some());
    let mut byte = [0];
    assert!(
        time::timeout(Duration::from_millis(20), peer.read(&mut byte))
            .await
            .is_err()
    );
    Ok(())
}

#[tokio::test]
async fn control_binding_rejects_work_beyond_the_channel_limit() -> AnyhowResult<()> {
    let (client, _peer) = connected(MessagingMode::UnconnectedSend).await?;
    let mut fixture = ManagedFixture::new(client)?;
    let value = NGValue::Int32(17);
    let request = || ControlBindingRequest::Point {
        device: fixture.device.as_ref(),
        point: fixture.point.as_ref(),
        value: &value,
    };
    let authority = control_context::authority_id();
    fixture
        .handle
        .resolve_control_binding(authority, request())?;
    let config = &mut Arc::get_mut(&mut fixture.handle.inner)
        .ok_or_else(|| anyhow::anyhow!("shared fixture channel"))?
        .config;
    config.max_variable_bytes = 4096;
    config.max_response_bytes = 4096;
    config.max_pending_bytes = 4096;
    assert!(matches!(
        fixture.handle.resolve_control_binding(authority, request()),
        Err(DriverError::ResourceExhausted { resource }) if resource == "CIP control working capacity"
    ));
    Ok(())
}

#[tokio::test]
async fn packed_boolean_32_uses_second_dword_and_rejects_a_different_storage_type(
) -> AnyhowResult<()> {
    for code in [0xD3, 0xC8] {
        let (client, mut peer) = connected(MessagingMode::UnconnectedSend).await?;
        let fixture = ManagedFixture::new(client)?;
        let mut point = fixture.point.as_ref().clone();
        point.target = TagTarget::try_from((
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
        let journal = Arc::new(JournalProbe::new(Some(16 * 1024)));
        let context = Input::new()
            .expect("standalone original control input")
            .context(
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
            Ok::<_, AnyhowError>(())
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
                time::timeout(Duration::from_millis(20), peer.read(&mut byte))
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
) -> AnyhowResult<()> {
    for wrong_second_type in [false, true] {
        let (client, mut peer) = connected(MessagingMode::UnconnectedSend).await?;
        let mut fixture = ManagedFixture::new(client)?;
        Arc::get_mut(&mut fixture.handle.inner)
            .ok_or_else(|| anyhow::anyhow!("shared fixture channel"))?
            .config
            .batch_size = 1;
        let mut points: Vec<Arc<dyn RuntimePoint>> = Vec::new();
        for (id, tag, kind, data_type) in [
            (1, "Flags[0]", TagAddressKind::Scalar, DataType::UInt32),
            (
                2,
                "Flags[31]",
                TagAddressKind::PackedBooleanElement,
                DataType::Boolean,
            ),
            (3, "Flags[1]", TagAddressKind::Scalar, DataType::UInt32),
            (
                4,
                "Flags[32]",
                TagAddressKind::PackedBooleanElement,
                DataType::Boolean,
            ),
        ] {
            let mut point = fixture.point.as_ref().clone();
            point.id = id;
            point.key = format!("point-{id}");
            point.target = TagTarget::try_from((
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
                    config_epoch: ConfigEpoch::initial(),
                    session_epoch: SessionEpoch::initial(),
                },
                attempt: 1,
            },
            CollectionPlan::from_items(&items, staging())?,
            Instant::now() + Duration::from_secs(1),
            CancellationToken::new(),
        )?;
        let target = async {
            for (index, value) in [(0, 0x8000_0000u32), (1, 1)] {
                let request = data_request(&mut peer).await?;
                let mut expected = b"\x4c\x05\x91\x05Flags\x00\x28\x00".to_vec();
                expected[11] = index;
                assert_eq!(&request[50..62], expected);
                let code = if index == 1 && wrong_second_type {
                    0xC8
                } else {
                    0xD3
                };
                let mut response = vec![0xCC, 0, 0, 0, code, 0];
                response.extend_from_slice(&value.to_le_bytes());
                reply(&mut peer, &request, Some(&response)).await?;
            }

            Ok::<_, AnyhowError>(())
        };
        let (result, target) =
            tokio::join!(collect_compiled(&fixture.handle, &items, context), target);
        target?;
        let result = result?;
        assert_eq!(result.fully_observed(), !wrong_second_type);
        let samples = result
            .data()
            .iter()
            .filter_map(|data| match data {
                NorthwardData::Telemetry(data) => Some(&data.values),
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
) -> AnyhowResult<()> {
    let (client, mut peer) = connected(MessagingMode::UnconnectedSend).await?;
    let fixture = ManagedFixture::new(client)?;
    let mut text = fixture.point.as_ref().clone();
    text.id = 2;
    text.key = "text-alias".into();
    text.data_type = DataType::String;
    text.target =
        TagTarget::try_from((serde_json::json!({"tagName":"Counter"}), DataType::String))?;
    let numeric: Arc<dyn RuntimePoint> = Arc::clone(&fixture.point) as Arc<dyn RuntimePoint>;
    let device: Arc<dyn RuntimeDevice> = Arc::clone(&fixture.device) as Arc<dyn RuntimeDevice>;
    let points: Arc<[Arc<dyn RuntimePoint>]> = Arc::from([numeric, Arc::new(text)]);
    let items = [(device, points)];
    let context = CollectionContext::new(
        CollectionIdentity {
            generation: IngressGeneration {
                config_epoch: ConfigEpoch::initial(),
                session_epoch: SessionEpoch::initial(),
            },
            attempt: 1,
        },
        CollectionPlan::from_items(&items, staging())?,
        Instant::now() + Duration::from_secs(2),
        CancellationToken::new(),
    )?;
    let target = async {
        let read = data_request(&mut peer).await?;
        let at = if read[40] == 0x52 { 50 } else { 40 };
        assert_eq!(read[at], 0x4C);
        reply(
            &mut peer,
            &read,
            Some(&[0xCC, 0, 0, 0, 0xD0, 0, 3, 0, b't', b'a', b'g']),
        )
        .await?;
        let application = data_request(&mut peer).await?;
        let at = if application[40] == 0x52 { 50 } else { 40 };
        assert_eq!(application[at], 0x4C);
        assert_eq!(&application[at..], &read[at..]);
        reply(
            &mut peer,
            &application,
            Some(&[0xCC, 0, 0, 0, 0xD0, 0, 3, 0, b't', b'a', b'g']),
        )
        .await?;
        Ok::<_, AnyhowError>(())
    };
    let (result, target) = tokio::join!(collect_compiled(&fixture.handle, &items, context), target);
    target?;
    let outcome = result?;
    assert!(!outcome.fully_observed());
    let values = outcome
        .data()
        .iter()
        .filter_map(|data| match data {
            NorthwardData::Telemetry(data) => Some(&data.values),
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

#[tokio::test]
async fn batch_status_capacity_is_checked_before_any_read() -> AnyhowResult<()> {
    let (client, peer) = connected(MessagingMode::DirectCip).await?;
    let mut fixture = ManagedFixture::new(client)?;
    let config = &mut Arc::get_mut(&mut fixture.handle.inner)
        .ok_or_else(|| anyhow::anyhow!("shared fixture channel"))?
        .config;
    config.batch_size = 32;
    config.max_response_bytes = 4096;
    config.max_variable_bytes = 64;
    // One original and one subsequent failure status can exceed this together.
    config.max_pending_bytes = 28 * 1024;
    let mut points: Vec<Arc<dyn RuntimePoint>> = Vec::new();
    for id in 1..=32 {
        let mut point = fixture.point.as_ref().clone();
        point.id = id;
        point.key = format!("Counter{id}");
        point.target =
            TagTarget::try_from((serde_json::json!({"tagName": point.key}), DataType::Int32))?;
        points.push(Arc::new(point));
    }
    let items = [(
        Arc::clone(&fixture.device) as Arc<dyn RuntimeDevice>,
        Arc::<[Arc<dyn RuntimePoint>]>::from(points),
    )];
    let context = CollectionContext::new(
        CollectionIdentity {
            generation: IngressGeneration {
                config_epoch: ConfigEpoch::initial(),
                session_epoch: SessionEpoch::initial(),
            },
            attempt: 1,
        },
        CollectionPlan::from_items(&items, staging())?,
        Instant::now() + Duration::from_secs(1),
        CancellationToken::new(),
    )?;
    assert!(matches!(
        collect_compiled(&fixture.handle, &items, context).await,
        Err(DriverError::ResourceExhausted { resource }) if resource == "CIP physical native work"
    ));
    assert_eq!(
        peer.try_read(&mut [0]).err().map(|error| error.kind()),
        Some(std::io::ErrorKind::WouldBlock)
    );
    fixture.pool.check()?;
    Ok(())
}

#[tokio::test]
async fn typed_read_preserves_both_status_vectors_after_fragment_refusal() -> AnyhowResult<()> {
    let (client, mut peer) = connected(MessagingMode::DirectCip).await?;
    let target = async {
        let first = data_request(&mut peer).await?;
        assert_eq!(first[40], 0x4C);
        let mut partial = vec![0xCC, 0, 6, 255];
        partial.resize(4 + 510, 0x11);
        partial.extend_from_slice(&[0xC4, 0, 1, 2]);
        reply(&mut peer, &first, Some(&partial)).await?;
        let fragment = data_request(&mut peer).await?;
        assert_eq!(fragment[40], 0x52);
        let mut refused = vec![0xD2, 0, 5, 255];
        refused.resize(4 + 510, 0x22);
        reply(&mut peer, &fragment, Some(&refused)).await?;
        Ok::<_, AnyhowError>(())
    };
    let read = read_physical(client, &["Counter"], &[0xC4], native::setup_operation()?);
    let (read, served) =
        time::timeout(Duration::from_secs(3), async { tokio::join!(read, target) }).await?;
    served?;
    let (_, observations) = read?;
    let observation = &observations[0];
    assert!(matches!(
        observation.value,
        Err(BatchError::CipError { status: 5, .. })
    ));
    assert_eq!(
        observation
            .response
            .as_ref()
            .map(|r| r.additional_status.as_slice()),
        Some([0x1111; 255].as_slice())
    );
    assert_eq!(
        observation
            .failure_response
            .as_ref()
            .map(|r| r.additional_status.as_slice()),
        Some([0x2222; 255].as_slice())
    );
    Ok(())
}

#[tokio::test]
async fn opaque_udt_keeps_one_binary_projection_when_text_is_requested() -> AnyhowResult<()> {
    let (mut client, mut peer) = connected(MessagingMode::DirectCip).await?;
    client.set_operation(native::setup_operation()?)?;
    let targets = [ReadTarget {
        tag_name: "Opaque",
        accepted_types: &[0xA0, 0xD0],
        value_bytes: 4096,
        binary: true,
        text: true,
    }];
    let serve = async {
        let request = data_request(&mut peer).await?;
        assert_eq!(request[40], 0x4C);
        reply(
            &mut peer,
            &request,
            Some(&[0xCC, 0, 0, 0, 0xA0, 0, 0x34, 0x12, 0xFF]),
        )
        .await
    };
    let (read, served) = time::timeout(Duration::from_secs(3), async {
        tokio::join!(client.read_typed_batch(&targets), serve)
    })
    .await?;
    served?;
    let observations = read?;
    let observation = &observations[0];
    assert!(matches!(
        observation.value,
        Err(BatchError::DataTypeMismatch { .. })
    ));
    assert!(
        matches!(&observation.binary, Some(PlcValue::Udt(data)) if data.data == [0x34, 0x12, 0xFF])
    );
    Ok(())
}

/// Logical aliases share one physical read and cannot multiply native decode work.
#[tokio::test]
async fn physical_aliases_fit_a_bounded_native_work_scope() -> AnyhowResult<()> {
    let (client, mut peer) = connected(MessagingMode::UnconnectedSend).await?;
    let mut fixture = ManagedFixture::new(client)?;
    let config = &mut Arc::get_mut(&mut fixture.handle.inner)
        .ok_or_else(|| anyhow::anyhow!("fixture channel unexpectedly shared"))?
        .config;
    config.max_response_bytes = 4096;
    config.max_pending_bytes = 65536;
    let budget = {
        let root = ByteBudget::control_bytes().expect("test root layout");
        ByteBudget::try_new(root.checked_add(2 * 1024 * 1024).expect("test quota total"))
            .expect("test budget admission")
    };
    fixture.handle.staging = budget.clone();
    let points = (1..=64)
        .map(|id| {
            let mut point = (*fixture.point).clone();
            point.id = id;
            point.key = format!("counter-alias-{id}");
            Arc::new(point) as Arc<dyn RuntimePoint>
        })
        .collect::<Vec<_>>();
    let items = [(
        Arc::clone(&fixture.device) as Arc<dyn RuntimeDevice>,
        Arc::<[Arc<dyn RuntimePoint>]>::from(points),
    )];
    let context = CollectionContext::new(
        CollectionIdentity {
            generation: IngressGeneration {
                config_epoch: ConfigEpoch::initial(),
                session_epoch: SessionEpoch::initial(),
            },
            attempt: 1,
        },
        CollectionPlan::from_items(&items, budget.clone())?,
        Instant::now() + Duration::from_secs(3),
        CancellationToken::new(),
    )?;
    let done = CancellationToken::new();
    let stop = done.clone();
    let server = tokio::spawn(async move {
        let mut reads = 0usize;
        loop {
            let request = tokio::select! {
                biased;
                _=stop.cancelled()=>break,
                request=data_request(&mut peer)=>request?,
            };
            reads += 1;
            let service = request[if request[40] == 0x52 { 50 } else { 40 }];
            let mut response = if service == 0x0A {
                vec![0x8A, 0, 0, 0, 1, 0, 4, 0]
            } else {
                assert_eq!(service, 0x4C);
                Vec::new()
            };
            response.extend_from_slice(&[0xCC, 0, 0, 0, 0xC4, 0, 42, 0, 0, 0]);
            reply(&mut peer, &request, Some(&response)).await?;
        }
        Ok::<usize, AnyhowError>(reads)
    });
    let result = collect_compiled(&fixture.handle, &items, context).await;
    done.cancel();
    let reads = server.await??;
    assert!(
        result.is_ok(),
        "64 aliases of one physical scalar exceeded a64KiB native work scope: {result:?}"
    );
    let result = result?;
    assert!(result.fully_observed());
    assert_eq!(result.coverage().len(), 64);
    assert_eq!(reads, 1, "aliases duplicated physical scalar exchanges");
    let [NorthwardData::Telemetry(data)] = result.data() else {
        return Err(anyhow::anyhow!("alias read lost its device envelope"));
    };
    assert_eq!(data.values.len(), 64);
    for value in &data.values {
        assert_eq!(value.value, Some(NGValue::Int32(42)));
    }
    drop(result);
    assert_eq!(
        budget.used_bytes(),
        ByteBudget::control_bytes().expect("root layout")
    );
    Ok(())
}

/// Collection aliases retain independent declared text/binary interpretations of one read.
#[tokio::test]
async fn structured_text_and_binary_aliases_use_one_physical_collection_value() -> AnyhowResult<()>
{
    for (valid, fragmented) in [(true, false), (false, false), (true, true), (false, true)] {
        let (client, mut peer) = connected(MessagingMode::DirectCip).await?;
        let mut fixture = ManagedFixture::new(client)?;
        let config = &mut Arc::get_mut(&mut fixture.handle.inner)
            .ok_or_else(|| anyhow::anyhow!("fixture channel unexpectedly shared"))?
            .config;
        config.max_response_bytes = 4096;
        config.max_variable_bytes = 64;
        config.max_pending_bytes = 65536;
        let root = ByteBudget::control_bytes()?;
        let budget = ByteBudget::try_new(root + 1024 * 1024)?;
        fixture.handle.staging = budget.clone();
        let mut text = fixture.point.as_ref().clone();
        text.id = 1;
        text.key = "text".into();
        text.data_type = DataType::String;
        text.target =
            TagTarget::try_from((serde_json::json!({"tagName":"Text"}), DataType::String))?;
        let mut binary = text.clone();
        binary.id = 2;
        binary.key = "binary".into();
        binary.data_type = DataType::Binary;
        binary.target =
            TagTarget::try_from((serde_json::json!({"tagName":"Text"}), DataType::Binary))?;
        let mut text_alias = text.clone();
        text_alias.id = 3;
        text_alias.key = "text-alias".into();
        let mut binary_alias = binary.clone();
        binary_alias.id = 4;
        binary_alias.key = "binary-alias".into();
        let items = [(
            Arc::clone(&fixture.device) as Arc<dyn RuntimeDevice>,
            Arc::from([
                Arc::new(text) as Arc<dyn RuntimePoint>,
                Arc::new(binary) as Arc<dyn RuntimePoint>,
                Arc::new(text_alias) as Arc<dyn RuntimePoint>,
                Arc::new(binary_alias) as Arc<dyn RuntimePoint>,
            ]),
        )];
        let context = CollectionContext::new(
            CollectionIdentity {
                generation: IngressGeneration {
                    config_epoch: ConfigEpoch::initial(),
                    session_epoch: SessionEpoch::initial(),
                },
                attempt: 1,
            },
            CollectionPlan::from_items(&items, budget.clone())?,
            Instant::now() + Duration::from_secs(3),
            CancellationToken::new(),
        )?;
        let target = async {
            let request = data_request(&mut peer).await?;
            assert_eq!(request[40], 0x4C);
            let mut value = vec![0xCC, 0, 0, 0, 0xA0, 2, 0x34, 0x12, 1, 0, 0, 0, 0xE9];
            value.resize(20, 0);
            let staged = budget.used_bytes();
            let received_after;
            if fragmented {
                let mut partial = vec![0xCC, 0, 6, 0];
                partial.extend_from_slice(&value[4..12]);
                reply(&mut peer, &request, Some(&partial)).await?;
                let request = data_request(&mut peer).await?;
                assert_eq!(request[40], 0x52);
                assert!(request.ends_with(&4u32.to_le_bytes()));
                let mut final_fragment = vec![0xD2, 0, 0, 0];
                final_fragment.extend_from_slice(&value[4..8]);
                final_fragment.extend_from_slice(&value[12..]);
                received_after = SystemTime::now();
                reply(&mut peer, &request, Some(&final_fragment)).await?;
            } else {
                received_after = SystemTime::now();
                reply(&mut peer, &request, Some(&value)).await?;
            }
            let request = data_request(&mut peer).await?;
            assert_eq!(request[40], 0x55);
            let metadata_started = SystemTime::now();
            reply(
                &mut peer,
                &request,
                Some(&[
                    0xD5, 0, 0, 0, 1, 0, 0, 0, 4, 0, b'T', b'e', b'x', b't', 0x23, 0x81,
                ]),
            )
            .await?;
            let mut definition = Vec::new();
            for (info, kind, offset) in [
                (0u16, if valid { 0xC4u16 } else { 0xC3 }, 0u32),
                (8, 0x20C2, 4),
            ] {
                definition.extend_from_slice(&info.to_le_bytes());
                definition.extend_from_slice(&kind.to_le_bytes());
                definition.extend_from_slice(&offset.to_le_bytes());
            }
            definition.extend_from_slice(b"STRING;X\0LEN\0DATA\0");
            while !(definition.len() + 23).is_multiple_of(4) {
                definition.push(0);
            }
            let mut attrs = vec![0x83, 0, 0, 0, 4, 0];
            for (id, value) in [(1u16, 0x1234u16), (2, 2)] {
                attrs.extend_from_slice(&id.to_le_bytes());
                attrs.extend_from_slice(&0u16.to_le_bytes());
                attrs.extend_from_slice(&value.to_le_bytes());
            }
            for (id, value) in [(4u16, ((definition.len() + 23) / 4) as u32), (5, 12)] {
                attrs.extend_from_slice(&id.to_le_bytes());
                attrs.extend_from_slice(&0u16.to_le_bytes());
                attrs.extend_from_slice(&value.to_le_bytes());
            }
            let request = data_request(&mut peer).await?;
            assert_eq!(request[40], 3);
            reply(&mut peer, &request, Some(&attrs)).await?;
            let request = data_request(&mut peer).await?;
            assert_eq!(request[40], 0x4C);
            let mut body = vec![0xCC, 0, 0, 0];
            body.extend_from_slice(&definition);
            reply(&mut peer, &request, Some(&body)).await?;
            test_support_wire::controller_guard(&mut peer).await?;
            Ok::<_, AnyhowError>((received_after, metadata_started, staged))
        };
        let (outcome, served) =
            tokio::join!(collect_compiled(&fixture.handle, &items, context), target);
        let (received_after, metadata_started, staged) = served?;
        let outcome = outcome?;
        assert_eq!(outcome.fully_observed(), valid);
        let values = outcome
            .data()
            .iter()
            .filter_map(|data| match data {
                NorthwardData::Telemetry(data) => Some(&data.values),
                _ => None,
            })
            .flatten()
            .collect::<Vec<_>>();
        assert_eq!(values.len(), if valid { 4 } else { 2 });
        if valid {
            assert!(values.iter().any(|sample| sample.point_id == 1
                && sample.value == Some(NGValue::String(Arc::from("é")))));
        }
        let binary = values
            .iter()
            .find(|sample| sample.point_id == 2)
            .ok_or_else(|| anyhow::anyhow!("binary alias was lost"))?;
        let Some(NGValue::Binary(bytes)) = &binary.value else {
            return Err(anyhow::anyhow!("binary alias changed representation"));
        };
        assert_eq!(bytes.len(), 14);
        assert_eq!(&bytes[..2], &0x1234u16.to_le_bytes());
        let other_binary = values
            .iter()
            .find(|sample| sample.point_id == 4)
            .ok_or_else(|| anyhow::anyhow!("second binary alias was lost"))?;
        let Some(NGValue::Binary(other_bytes)) = &other_binary.value else {
            return Err(anyhow::anyhow!(
                "second binary alias changed representation"
            ));
        };
        assert!(bytes.shares_backing(other_bytes));
        if valid {
            let texts = values
                .iter()
                .filter_map(|sample| match &sample.value {
                    Some(NGValue::String(text)) => Some(text),
                    _ => None,
                })
                .collect::<Vec<_>>();
            assert_eq!(texts.len(), 2);
            assert!(Arc::ptr_eq(texts[0], texts[1]));
        }
        let first_time = values[0]
            .received_time
            .ok_or_else(|| anyhow::anyhow!("native receive time was lost"))?;
        assert!(first_time >= DateTime::<Utc>::from(received_after));
        assert!(first_time <= DateTime::<Utc>::from(metadata_started));
        assert!(values
            .iter()
            .all(|sample| sample.received_time == Some(first_time)));
        let binary_bytes = bytes
            .retained_heap_bytes()
            .ok_or_else(|| anyhow::anyhow!("binary backing bound overflow"))?;
        assert!(outcome.retained_bytes() >= binary_bytes);
        assert!(budget.used_bytes() >= root + outcome.retained_bytes());
        assert!(staged >= root + binary_bytes + 16);
        assert!(
            staged <= 65536,
            "native working credit exceeded original channel limit"
        );
        assert!(fixture.pool.check().is_ok());
        let slot = fixture.pool.clients[0].client.lock().await;
        assert!(slot.as_ref().is_some_and(EipClient::is_quiescent));
        drop(slot);
        drop(values);
        drop(outcome);
        assert_eq!(
            budget.used_bytes(),
            root,
            "structured collection retained dead native/result work"
        );
    }
    Ok(())
}

#[tokio::test]
async fn local_native_metadata_quota_returns_quiescent_slot_without_retiring_pool(
) -> AnyhowResult<()> {
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let address = listener.local_addr()?;
    let connect = async {
        let stream = TcpStream::connect(address).await?;
        let mut client = EipClient::connect_with_stream_policy(
            stream,
            ClientConnectionPolicy {
                route: None,
                messaging_mode: MessagingMode::DirectCip,
                value_codec: ValueCodec::new(TextEncoding::Latin1, 255)?,
                schema_limits: SchemaLimits {
                    max_exchanges: 1,
                    ..Default::default()
                },
            },
            native::setup_operation()?,
        )
        .await?;
        client.set_operation(native::setup_operation()?)?;
        client
            .admit_controller(native::controller_policy(SymbolicModel::Logix))
            .await?;
        client.finish_operation()?;
        Ok::<_, AnyhowError>(client)
    };
    let accept = async {
        let (mut stream, _) = listener.accept().await?;
        handshake(&mut stream).await?;
        Ok::<_, AnyhowError>(stream)
    };
    let (client, mut peer) = tokio::try_join!(connect, accept)?;
    let mut fixture = ManagedFixture::new(client)?;
    let point =
        Arc::get_mut(&mut fixture.point).ok_or_else(|| anyhow::anyhow!("shared quota point"))?;
    point.data_type = DataType::String;
    point.target =
        TagTarget::try_from((serde_json::json!({"tagName":"Counter"}), DataType::String))?;
    let points: Arc<[Arc<dyn RuntimePoint>]> =
        Arc::from([Arc::clone(&fixture.point) as Arc<dyn RuntimePoint>]);
    let items = [(
        Arc::clone(&fixture.device) as Arc<dyn RuntimeDevice>,
        points,
    )];
    let context = CollectionContext::new(
        CollectionIdentity {
            generation: IngressGeneration {
                config_epoch: ConfigEpoch::initial(),
                session_epoch: SessionEpoch::initial(),
            },
            attempt: 1,
        },
        CollectionPlan::from_items(&items, staging())?,
        Instant::now() + Duration::from_secs(2),
        CancellationToken::new(),
    )?;
    let serve = async {
        // The real dtype probe consumes the original metadata exchange. Its
        // required model guard is refused locally before any application value.
        let request = data_request(&mut peer).await?;
        assert_eq!(request[40], 0x4C);
        reply(
            &mut peer,
            &request,
            Some(&[0xCC, 0, 6, 0, 0xA0, 2, 0x34, 0x12]),
        )
        .await?;
        let request = data_request(&mut peer).await?;
        assert_eq!(request[40], 0x4C);
        reply(
            &mut peer,
            &request,
            Some(&[0xCC, 0, 0, 0, 0xC4, 0, 9, 0, 0, 0]),
        )
        .await?;
        Ok::<_, AnyhowError>(())
    };
    let exercise = async {
        assert!(matches!(
            collect_compiled(&fixture.handle, &items, context).await,
            Err(DriverError::ResourceExhausted { .. })
        ));
        assert!(fixture.pool.check().is_ok());
        let mut slot = fixture.pool.clients[0].client.lock().await;
        let mut client = slot
            .take()
            .ok_or_else(|| anyhow::anyhow!("localquotaretiredhealthyslot"))?;
        assert!(client.is_quiescent());
        client.set_operation(native::setup_operation()?)?;
        assert!(matches!(
            client.read_tag("Counter").await?,
            PlcValue::Dint(9)
        ));
        client.finish_operation()?;
        *slot = Some(client);
        Ok::<_, AnyhowError>(())
    };
    time::timeout(Duration::from_secs(3), async {
        tokio::try_join!(exercise, serve)
    })
    .await??;
    Ok(())
}

/// A queued collection owns its cancellation and credit, not the active native slot.
#[tokio::test]
async fn queued_collection_cancel_or_deadline_preserves_active_slot_and_releases_work(
) -> AnyhowResult<()> {
    for expire in [false, true] {
        let (client, mut peer) = connected(MessagingMode::DirectCip).await?;
        let mut fixture = ManagedFixture::new(client)?;
        let config = &mut Arc::get_mut(&mut fixture.handle.inner)
            .ok_or_else(|| anyhow::anyhow!("shared fixture channel"))?
            .config;
        config.max_response_bytes = 4096;
        config.max_pending_bytes = 65536;
        let root = ByteBudget::control_bytes()?;
        let budget = ByteBudget::try_new(root + 1024 * 1024)?;
        fixture.handle.staging = budget.clone();
        let items = [(
            Arc::clone(&fixture.device) as Arc<dyn RuntimeDevice>,
            Arc::<[Arc<dyn RuntimePoint>]>::from([
                Arc::clone(&fixture.point) as Arc<dyn RuntimePoint>
            ]),
        )];
        let context_for = |attempt, deadline, cancel| -> DriverResult<CollectionContext> {
            CollectionContext::new(
                CollectionIdentity {
                    generation: IngressGeneration {
                        config_epoch: ConfigEpoch::initial(),
                        session_epoch: SessionEpoch::initial(),
                    },
                    attempt,
                },
                CollectionPlan::from_items(&items, budget.clone())?,
                deadline,
                cancel,
            )
        };
        let original = context_for(
            1,
            Instant::now() + Duration::from_secs(3),
            CancellationToken::new(),
        )?;
        let (entered, active) = oneshot::channel();
        let (release, resume) = oneshot::channel();
        let primary = async {
            for (attempt, context, wanted) in [(1u64, Some(original), 42), (3u64, None, 43)] {
                let context = match context {
                    Some(context) => context,
                    None => context_for(
                        attempt,
                        Instant::now() + Duration::from_secs(3),
                        CancellationToken::new(),
                    )?,
                };
                let outcome = collect_compiled(&fixture.handle, &items, context).await?;
                assert!(outcome.fully_observed());
                let [NorthwardData::Telemetry(data)] = outcome.data() else {
                    return Err(anyhow::anyhow!("active collection lost envelope"));
                };
                assert_eq!(data.values.len(), 1);
                assert_eq!(data.values[0].value, Some(NGValue::Int32(wanted)));
                assert!(fixture.pool.check().is_ok());
                drop(outcome);
            }
            Ok::<_, AnyhowError>(())
        };
        let queued = async {
            active.await?;
            assert!(fixture.pool.clients[0].client.try_lock().is_err());
            let before = budget.used_bytes();
            let cancel = CancellationToken::new();
            let waiting_context = context_for(
                2,
                Instant::now()
                    + if expire {
                        Duration::from_millis(50)
                    } else {
                        Duration::from_secs(3)
                    },
                cancel.clone(),
            )?;
            let mut waiting = Box::pin(collect_compiled(&fixture.handle, &items, waiting_context));
            let poll = Future::poll(waiting.as_mut(), &mut Context::from_waker(Waker::noop()));
            assert!(
                poll.is_pending(),
                "queued collection did not actually wait for its native slot"
            );
            assert!(
                budget.used_bytes() > before,
                "waiting collection admitted no working credit"
            );
            if !expire {
                cancel.cancel();
            }
            let result = waiting.await;
            if expire {
                assert!(matches!(result, Err(DriverError::Timeout(_))));
            } else {
                assert!(matches!(result, Err(DriverError::ServiceUnavailable)));
            }
            assert!(
                fixture.pool.check().is_ok(),
                "queued cancellation retired unrelated active native work"
            );
            assert!(fixture.pool.clients[0].client.try_lock().is_err());
            assert_eq!(
                budget.used_bytes(),
                before,
                "queued native work retained credit after cancellation"
            );
            release
                .send(())
                .map_err(|_| anyhow::anyhow!("active native receiver retired"))?;
            Ok::<_, AnyhowError>(())
        };
        let serve = async {
            let request = data_request(&mut peer).await?;
            assert_eq!(request[40], 0x4C);
            entered
                .send(())
                .map_err(|_| anyhow::anyhow!("queued collection retired"))?;
            resume.await?;
            reply(
                &mut peer,
                &request,
                Some(&[0xCC, 0, 0, 0, 0xC4, 0, 42, 0, 0, 0]),
            )
            .await?;

            let request = data_request(&mut peer).await?;
            assert_eq!(request[40], 0x4C);
            reply(
                &mut peer,
                &request,
                Some(&[0xCC, 0, 0, 0, 0xC4, 0, 43, 0, 0, 0]),
            )
            .await?;

            Ok::<_, AnyhowError>(())
        };
        time::timeout(Duration::from_secs(4), async {
            tokio::try_join!(primary, queued, serve)
        })
        .await??;
        assert!(fixture.pool.check().is_ok());
        assert!(fixture.pool.clients[0]
            .client
            .lock()
            .await
            .as_ref()
            .is_some_and(EipClient::is_quiescent));
        assert_eq!(budget.used_bytes(), root);
    }
    Ok(())
}

#[test]
fn original_high_bit_storage_and_explicit_packed_types_at_actual_driver_admission(
) -> AnyhowResult<()> {
    let high = TagTarget::try_from((serde_json::json!({"tagName":"Word.63"}), DataType::Boolean))?;
    assert_eq!(high.read_types, [0xC5, 0xC9]);
    for kind in [0xD3, 0xCB, 0xD0, 0xCE, 0xDA] {
        assert!(!high.read_types.contains(&kind));
    }
    assert!(
        TagTarget::try_from((serde_json::json!({"tagName":"Word.63"}), DataType::Int32,)).is_err()
    );
    let packed = TagTarget::try_from((
        serde_json::json!({"tagName":"Flags[32]","addressKind":"packedBooleanElement"}),
        DataType::Boolean,
    ))?;
    assert_eq!(packed.read_types, [0xD3]);
    assert!(!packed.read_types.contains(&0xC8));
    assert_eq!(packed.address.name(), "Flags[1]");
    assert_eq!(packed.address.bit(), Some(0));
    Ok(())
}

#[tokio::test]
async fn original_count_and_request_partitioning_keep_actual_collection_point_identity(
) -> AnyhowResult<()> {
    for mode in [MessagingMode::DirectCip, MessagingMode::UnconnectedSend] {
        for batch_size in [1, 50] {
            let (client, mut peer) = connected(mode).await?;
            let mut fixture = ManagedFixture::new(client)?;
            Arc::get_mut(&mut fixture.handle.inner)
                .ok_or_else(|| anyhow::anyhow!("shared fixture channel"))?
                .config
                .batch_size = batch_size;
            let long = format!("{}.{}", "A".repeat(254), "B".repeat(231));
            let mut points: Vec<Arc<dyn RuntimePoint>> = Vec::new();
            for (id, tag) in [(1, long.as_str()), (2, "T")] {
                let mut point = fixture.point.as_ref().clone();
                point.id = id;
                point.key = format!("original-{id}");
                point.target =
                    TagTarget::try_from((serde_json::json!({"tagName":tag}), DataType::Int32))?;
                points.push(Arc::new(point));
            }
            let device: Arc<dyn RuntimeDevice> =
                Arc::clone(&fixture.device) as Arc<dyn RuntimeDevice>;
            let items = [(device, Arc::<[Arc<dyn RuntimePoint>]>::from(points))];
            let context = CollectionContext::new(
                CollectionIdentity {
                    generation: IngressGeneration {
                        config_epoch: ConfigEpoch::initial(),
                        session_epoch: SessionEpoch::initial(),
                    },
                    attempt: 1,
                },
                CollectionPlan::from_items(&items, staging())?,
                Instant::now() + Duration::from_secs(2),
                CancellationToken::new(),
            )?;
            let target = async {
                let mut seen = Vec::new();
                for _ in 0..2 {
                    let request = data_request(&mut peer).await?;
                    let start = if mode == MessagingMode::DirectCip {
                        40
                    } else {
                        50
                    };
                    let data = &request[start..];
                    assert_eq!(data.first(), Some(&0x4C));
                    let (id, value) = if data.get(3) == Some(&1) {
                        assert_eq!(&data[..8], &[0x4C, 2, 0x91, 1, b'T', 0, 1, 0]);
                        (2, 29i32)
                    } else {
                        assert_eq!(data[1], 245);
                        (1, 17i32)
                    };
                    seen.push(id);
                    let mut response = vec![0xCC, 0, 0, 0, 0xC4, 0];
                    response.extend_from_slice(&value.to_le_bytes());
                    // Existing driver wire fixture keeps its registered native envelope form.
                    reply(&mut peer, &request, Some(&response)).await?;
                }
                seen.sort_unstable();
                assert_eq!(seen, [1, 2]);
                Ok::<_, AnyhowError>(())
            };
            let (result, wire) =
                tokio::join!(collect_compiled(&fixture.handle, &items, context), target);
            wire?;
            let result = result?;
            assert!(result.fully_observed());
            let samples = result
                .data()
                .iter()
                .filter_map(|d| match d {
                    NorthwardData::Telemetry(d) => Some(&d.values),
                    _ => None,
                })
                .flatten()
                .collect::<Vec<_>>();
            assert_eq!(samples.len(), 2);
            for (id, value) in [(1, 17), (2, 29)] {
                assert!(samples
                    .iter()
                    .any(|s| s.point_id == id && s.value == Some(NGValue::Int32(value))));
            }
            assert!(fixture.pool.check().is_ok());
        }
    }
    Ok(())
}

#[tokio::test]
async fn sparse_path_order_retains_identity_across_missing_reads() -> AnyhowResult<()> {
    for mode in [MessagingMode::DirectCip, MessagingMode::UnconnectedSend] {
        let (client, mut peer) = connected(mode).await?;
        let mut fixture = ManagedFixture::new(client)?;
        Arc::get_mut(&mut fixture.handle.inner)
            .ok_or_else(|| anyhow::anyhow!("shared fixture channel"))?
            .config
            .batch_size = 1;
        let mut points: Vec<Arc<dyn RuntimePoint>> = Vec::new();
        for (id, tag) in [(3, "C"), (7, "A"), (1, "D"), (5, "B")] {
            let mut point = fixture.point.as_ref().clone();
            point.id = id;
            point.key = format!("original-{id}");
            point.target =
                TagTarget::try_from((serde_json::json!({"tagName":tag}), DataType::Int32))?;
            points.push(Arc::new(point));
        }
        let device: Arc<dyn RuntimeDevice> = Arc::clone(&fixture.device) as Arc<dyn RuntimeDevice>;
        let items = [(device, Arc::<[Arc<dyn RuntimePoint>]>::from(points))];
        let budget = &fixture.handle.staging;
        let baseline = budget.used_bytes();
        let plan = CollectionPlan::from_items(&items, budget.clone())?;
        let key = CollectionPlanCacheKey {
            activation_generation: ActivationGeneration::initial(),
            session_generation: SessionGeneration::initial(),
            capabilities: fixture
                .handle
                .session_capabilities()
                .ok_or_else(|| anyhow::anyhow!("missing session"))?,
            concurrency_profile: 1,
        };
        let compiled = fixture
            .handle
            .compile_collection_plan(&items, &plan, key, budget)?;
        let retained = budget.used_bytes();
        for attempt in 1..=3 {
            let context = CollectionContext::new(
                CollectionIdentity {
                    generation: IngressGeneration {
                        config_epoch: ConfigEpoch::initial(),
                        session_epoch: SessionEpoch::initial(),
                    },
                    attempt,
                },
                Arc::clone(&plan),
                Instant::now() + Duration::from_secs(2),
                CancellationToken::new(),
            )?;
            let target = async {
                for (tag, id) in [(b'A', 7i32), (b'B', 5), (b'C', 3), (b'D', 1)] {
                    let request = data_request(&mut peer).await?;
                    let start = if mode == MessagingMode::DirectCip {
                        40
                    } else {
                        50
                    };
                    assert_eq!(
                        &request[start..start + 8],
                        &[0x4C, 2, 0x91, 1, tag, 0, 1, 0]
                    );
                    if attempt == 2 && tag == b'B' {
                        reply(&mut peer, &request, Some(&[0xCC, 0, 5, 0])).await?;
                    } else {
                        let mut response = vec![0xCC, 0, 0, 0, 0xC4, 0];
                        response.extend_from_slice(&(100 + id).to_le_bytes());
                        reply(&mut peer, &request, Some(&response)).await?;
                    }
                }
                Ok::<_, AnyhowError>(())
            };
            let (result, wire) = tokio::join!(
                fixture.handle.execute_compiled_plan(&compiled, context),
                target
            );
            wire?;
            let outcome = result?;
            assert_eq!(outcome.fully_observed(), attempt != 2);
            let [NorthwardData::Telemetry(data)] = outcome.data() else {
                anyhow::bail!("missing envelope")
            };
            let actual: Vec<_> = data.values.iter().map(|s| s.point_id).collect();
            let expected: &[i32] = if attempt == 2 {
                &[7, 3, 1]
            } else {
                &[7, 5, 3, 1]
            };
            assert_eq!(actual, expected);
            for s in &data.values {
                assert_eq!(s.value, Some(NGValue::Int32(100 + s.point_id)));
                assert_eq!(s.point_key.as_ref(), format!("original-{}", s.point_id));
            }
            assert_eq!(
                outcome
                    .coverage()
                    .iter()
                    .map(|p| p.point_id)
                    .collect::<Vec<_>>(),
                [1, 3, 5, 7]
            );
            assert_eq!(
                outcome.coverage()[2].status == PointCollectionStatus::Missing,
                attempt == 2
            );
            drop(outcome);
            assert_eq!(budget.used_bytes(), retained);
            fixture.pool.check()?;
        }
        drop((compiled, plan));
        assert_eq!(budget.used_bytes(), baseline);
    }
    Ok(())
}
