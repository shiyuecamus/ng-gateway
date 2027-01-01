//! Exact native scalar projection; inverse transforms remain owned by Core.
use ng_gateway_models::value::{binary::BinaryValue, data_type::DataType, NGValue};
use ng_gateway_sdk::{
    error::{DriverError, DriverResult},
    southward::codec::ValueCodec,
    transform::Transform,
};
use rust_ethernet_ip::PlcValue;
use std::{alloc::Layout, sync::Arc};

/// Allocation-free physical observation before host admission.
pub(crate) enum NativeValue<'native> {
    /// Exact fixed-size SDK scalar.
    Inline(NGValue),
    /// Native text remains borrowed until a shared output owner admits it.
    Text(&'native str),
    /// Native structure payload remains borrowed until host byte admission.
    Binary(&'native [u8]),
}

impl<'native> TryFrom<&'native PlcValue> for NativeValue<'native> {
    type Error = DriverError;
    fn try_from(value: &'native PlcValue) -> DriverResult<Self> {
        let value = match value {
            PlcValue::Bool(value) => NGValue::Boolean(*value),
            PlcValue::Sint(value) => NGValue::Int8(*value),
            PlcValue::Int(value) => NGValue::Int16(*value),
            PlcValue::Dint(value) => NGValue::Int32(*value),
            PlcValue::Lint(value) => NGValue::Int64(*value),
            PlcValue::Usint(value) => NGValue::UInt8(*value),
            PlcValue::Uint(value) => NGValue::UInt16(*value),
            PlcValue::Udint(value) => NGValue::UInt32(*value),
            PlcValue::Ulint(value) => NGValue::UInt64(*value),
            PlcValue::Real(value) if value.is_finite() => NGValue::Float32(*value),
            PlcValue::Lreal(value) if value.is_finite() => NGValue::Float64(*value),
            PlcValue::String(value) => return Ok(Self::Text(value.as_str())),
            PlcValue::Udt(value) => return Ok(Self::Binary(value.data.as_slice())),
            _ => return Err(invalid("unsupported native container or nonfinite scalar")),
        };
        Ok(Self::Inline(value))
    }
}

impl NativeValue<'_> {
    /// Complete host backing requested before materialization.
    pub(crate) fn heap_bytes(&self) -> DriverResult<usize> {
        match self {
            Self::Inline(_) => Ok(0),
            Self::Text(value) => shared_bytes(value.len()),
            Self::Binary(value) => BinaryValue::heap_bytes_for_len(value.len())
                .ok_or_else(|| invalid("native binary backing overflow")),
        }
    }
}

fn shared_bytes(length: usize) -> DriverResult<usize> {
    Layout::new::<[usize; 2]>()
        .extend(Layout::array::<u8>(length).map_err(|_| invalid("native backing layout overflow"))?)
        .map(|(layout, _)| layout.pad_to_align().size())
        .map_err(|_| invalid("native backing Arc layout overflow"))
}

impl From<NativeValue<'_>> for NGValue {
    fn from(value: NativeValue<'_>) -> Self {
        match value {
            NativeValue::Inline(value) => value,
            NativeValue::Text(value) => Self::String(Arc::from(value)),
            NativeValue::Binary(value) => Self::Binary(BinaryValue::from(value)),
        }
    }
}

/// Exact declared wire/logical context for one alias of an admitted physical value.
pub(crate) struct ScalarProjection<'a> {
    /// Already admitted physical host material.
    pub value: &'a NGValue,
    /// Configured wire identity, including the explicit LINT timestamp profile.
    pub wire: DataType,
    /// Configured logical target.
    pub logical: DataType,
    /// The single uplink transform.
    pub transform: &'a Transform,
}

impl TryFrom<ScalarProjection<'_>> for NGValue {
    type Error = DriverError;
    fn try_from(projection: ScalarProjection<'_>) -> DriverResult<Self> {
        let timestamp;
        let value = if projection.wire == DataType::Timestamp {
            let NGValue::Int64(value) = projection.value else {
                return Err(invalid(
                    "timestamp wire payload requires native LINT milliseconds",
                ));
            };
            timestamp = NGValue::Timestamp(*value);
            &timestamp
        } else {
            if projection.value.data_type() != projection.wire {
                return Err(invalid("configured wire type differs from native scalar type; use an explicit logical transform"));
            }
            projection.value
        };
        ValueCodec::wire_to_logical_value(
            value,
            projection.wire,
            projection.logical,
            projection.transform,
        )
    }
}

pub(crate) fn control_value(value: &NGValue, wire: DataType) -> DriverResult<PlcValue> {
    if matches!(value,NGValue::Float32(value) if !value.is_finite())
        || matches!(value,NGValue::Float64(value) if !value.is_finite())
    {
        return Err(invalid("nonfinite control scalar"));
    }
    let exact =
        ValueCodec::logical_to_wire_value(value, value.data_type(), wire, &Transform::default())?;
    Ok(match exact {
        NGValue::Boolean(value) => PlcValue::Bool(value),
        NGValue::Int8(value) => PlcValue::Sint(value),
        NGValue::Int16(value) => PlcValue::Int(value),
        NGValue::Int32(value) => PlcValue::Dint(value),
        NGValue::Int64(value) | NGValue::Timestamp(value) => PlcValue::Lint(value),
        NGValue::UInt8(value) => PlcValue::Usint(value),
        NGValue::UInt16(value) => PlcValue::Uint(value),
        NGValue::UInt32(value) => PlcValue::Udint(value),
        NGValue::UInt64(value) => PlcValue::Ulint(value),
        NGValue::Float32(value) => PlcValue::Real(value),
        NGValue::Float64(value) => PlcValue::Lreal(value),
        NGValue::String(value) => PlcValue::String(value.to_string()),
        _ => return Err(invalid("no supported scalar wire representation")),
    })
}
fn invalid(reason: &str) -> DriverError {
    DriverError::CodecError(format!("CIP value: {reason}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        handle::EthernetIpHandle,
        test_support::{
            fixture::{self as test_support_fixture, ManagedFixture},
            native::{self as test_support_native, read_physical},
            wire::{self as test_support_wire, data_request, reply},
        },
        types::TagTarget,
    };
    use ::anyhow::{Error as AnyhowError, Result as AnyhowResult};
    use ::rust_ethernet_ip::{
        batch::BatchError, client::MessagingMode, udt::UdtManager, EipClient,
    };
    use ng_gateway_models::{
        collection::{CollectionPlanCacheKey, SessionCapabilities},
        generation::{ActivationGeneration, ConfigEpoch, SessionEpoch, SessionGeneration},
    };
    use ng_gateway_sdk::{
        admission::ByteBudget,
        collection::{
            plan::CollectionPlan, CollectionContext, CollectionIdentity, CollectionOutcome,
        },
        error::DriverResult,
        ingress::IngressGeneration,
        northward::NorthwardData,
        southward::{supervised::SouthwardHandle, CollectItem, RuntimeDevice, RuntimePoint},
    };
    use rust_ethernet_ip_protocol::values::{TextEncoding, ValueCodec};
    use serde_json::Value;
    use tokio::time;

    use chrono::{DateTime, Utc};
    use std::{
        str as std_str,
        sync::atomic::{AtomicUsize, Ordering},
        time::{Duration, Instant, SystemTime},
    };
    use tokio_util::sync::CancellationToken;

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
        let compiled =
            handle.compile_collection_plan(items, context.plan(), key, &handle.staging)?;
        handle.execute_compiled_plan(&compiled, context).await
    }

    #[tokio::test]
    async fn numeric_wire_mismatch_cannot_exceed_real_collection_text_credit() -> AnyhowResult<()> {
        for (wire, pending) in [(DataType::String, 512_000), (DataType::Int32, 240_000)] {
            let (client, mut peer) = test_support_fixture::connected_with_codec(
                MessagingMode::UnconnectedSend,
                ValueCodec::new(TextEncoding::Latin1, usize::from(u16::MAX))?,
            )
            .await?;
            let mut fixture = ManagedFixture::new(client)?;
            let config = &mut Arc::get_mut(&mut fixture.handle.inner)
                .ok_or_else(|| anyhow::anyhow!("shared fixture channel"))?
                .config;
            config.max_string_bytes = usize::from(u16::MAX);
            config.max_response_bytes = usize::from(u16::MAX);
            config.max_pending_bytes = pending;
            let point = Arc::get_mut(&mut fixture.point)
                .ok_or_else(|| anyhow::anyhow!("shared fixture point"))?;
            point.data_type = wire;
            point.target = TagTarget::try_from((serde_json::json!({"tagName":"Counter"}), wire))?;
            let budget = {
                let root = ByteBudget::control_bytes().expect("test root layout");
                ByteBudget::try_new(root.checked_add(2 * 1024 * 1024).expect("test quota total"))
                    .expect("test budget admission")
            };
            fixture.handle.staging = budget.clone();
            let device: Arc<dyn RuntimeDevice> =
                Arc::clone(&fixture.device) as Arc<dyn RuntimeDevice>;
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
                Instant::now() + Duration::from_secs(3),
                CancellationToken::new(),
            )?;
            let admitted = AtomicUsize::new(0);
            let mut leaf = vec![0xCC, 0, 0, 0, 0xD0, 0];
            leaf.extend_from_slice(&64_000u16.to_le_bytes());
            leaf.resize(leaf.len() + 64_000, 0xFF);
            let receiver = async {
                for index in 0..if wire == DataType::String { 3 } else { 2 } {
                    let request =
                        time::timeout(Duration::from_secs(5), data_request(&mut peer)).await??;
                    if index == 0 {
                        admitted.store(budget.used_bytes(), Ordering::Release);
                    }
                    let service = request[if request[40] == 0x52 { 50 } else { 40 }];
                    let mut payload = if service == 0x0A {
                        vec![0x8A, 0, 0, 0, 1, 0, 4, 0]
                    } else {
                        assert_eq!(service, 0x4C);
                        Vec::new()
                    };
                    payload.extend_from_slice(&leaf);
                    reply(&mut peer, &request, Some(&payload)).await?;
                }

                Ok::<_, AnyhowError>(())
            };
            let collect_and_inspect = async {
                let outcome = collect_compiled(&fixture.handle, &items, context).await?;
                assert_eq!(outcome.fully_observed(), wire == DataType::String);
                let host_owned = outcome
                    .data()
                    .iter()
                    .filter_map(|data| match data {
                        NorthwardData::Telemetry(data) => Some(data.values.as_slice()),
                        _ => None,
                    })
                    .flatten()
                    .filter_map(|sample| match &sample.value {
                        Some(NGValue::String(value)) => Some(value.len()),
                        _ => None,
                    })
                    .sum::<usize>();
                drop(outcome);
                let client = fixture.pool.clients[0]
                    .client
                    .lock()
                    .await
                    .take()
                    .ok_or_else(|| anyhow::anyhow!("native client was not returned quiescent"))?;
                let options = test_support_native::operation(
                    Instant::now() + Duration::from_secs(2),
                    CancellationToken::new(),
                    CancellationToken::new(),
                    usize::from(u16::MAX),
                )?;
                // Repeat the same wire value under the original physical type mask.
                // Numeric storage must be refused before any owned text decoding.
                let completion = read_physical(
                    client,
                    &["Counter"],
                    &fixture.point.target.read_types,
                    options,
                )
                .await?;
                *fixture.pool.clients[0].client.lock().await = Some(completion.0);
                let mut values = completion.1;
                assert_eq!(values.len(), 1);
                let result = values
                    .pop()
                    .ok_or_else(|| anyhow::anyhow!("missing scalar"))?
                    .value;
                let native = if wire == DataType::Int32 {
                    assert!(matches!(result, Err(BatchError::DataTypeMismatch { .. })));
                    return Ok((0, 0));
                } else {
                    result.map_err(|error| anyhow::anyhow!(error.to_string()))?
                };
                let PlcValue::String(text) = &native else {
                    return Err(anyhow::anyhow!("nonstring native fixture"));
                };
                assert_eq!(text.len(), 128_000);
                let prepared = NativeValue::try_from(&native)?;
                assert!(matches!(prepared, NativeValue::Text(_)));
                Ok::<_, AnyhowError>((text.capacity(), host_owned))
            };
            let (owned, receiver) = tokio::join!(collect_and_inspect, receiver);
            let (native, host) = owned?;
            receiver?;
            let charged = admitted.load(Ordering::Acquire);
            eprintln!("wire={wire:?} actual_staging_credit={charged} native_text={native} host_owned_text={host} declared_staging_limit={pending}");
            assert!(
                charged >= native + host,
                "actual collection credit {charged} cannot cover native/host text owners {}",
                native + host
            );
            assert!(
                pending >= native + host,
                "configured staging limit cannot cover live text owners"
            );
        }
        Ok(())
    }

    #[tokio::test]
    async fn large_fragmented_text_aliases_keep_original_credit_final_time_and_release(
    ) -> AnyhowResult<()> {
        let (client, mut peer) = test_support_fixture::connected_with_codec(
            MessagingMode::DirectCip,
            ValueCodec::new(TextEncoding::Latin1, usize::from(u16::MAX))?,
        )
        .await?;
        let mut fixture = ManagedFixture::new(client)?;
        let config = &mut Arc::get_mut(&mut fixture.handle.inner)
            .ok_or_else(|| anyhow::anyhow!("shared fixture channel"))?
            .config;
        config.max_string_bytes = usize::from(u16::MAX);
        config.max_response_bytes = 4096;
        config.max_pending_bytes = 512_000;
        let point = Arc::get_mut(&mut fixture.point)
            .ok_or_else(|| anyhow::anyhow!("shared fixture point"))?;
        point.data_type = DataType::String;
        point.target =
            TagTarget::try_from((serde_json::json!({"tagName":"Counter"}), DataType::String))?;
        let mut alias = point.clone();
        alias.id = 2;
        alias.key = "text-alias".into();
        let items = [(
            Arc::clone(&fixture.device) as Arc<dyn RuntimeDevice>,
            Arc::<[Arc<dyn RuntimePoint>]>::from([
                Arc::clone(&fixture.point) as Arc<dyn RuntimePoint>,
                Arc::new(alias) as Arc<dyn RuntimePoint>,
            ]),
        )];
        let root = ByteBudget::control_bytes()?;
        let budget = ByteBudget::try_new(root + 2 * 1024 * 1024)?;
        fixture.handle.staging = budget.clone();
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
        let peak = AtomicUsize::new(0);
        let serve = async {
            let mut raw = 64_000u16.to_le_bytes().to_vec();
            raw.resize(64_002, 0xFF);
            let probe = data_request(&mut peer).await?;
            assert_eq!(probe[40], 0x4C);
            reply(
                &mut peer,
                &probe,
                Some(&[0xCC, 0, 6, 0, 0xD0, 0, 0, 0xFA, 0xFF]),
            )
            .await?;
            // The probe is metadata only. The original 17 application fragments,
            // final receive time and exact 512000-byte staging assertions remain.
            let mut offset = 0usize;
            let mut exchanges = 0;
            let mut final_send = None;
            while offset < raw.len() {
                let request = data_request(&mut peer).await?;
                if offset == 0 {
                    assert_eq!(request[40], 0x4C);
                } else {
                    assert_eq!(request[40], 0x52);
                    assert!(request.ends_with(&(offset as u32).to_le_bytes()));
                }
                peak.fetch_max(budget.used_bytes(), Ordering::AcqRel);
                let end = (offset + 4000).min(raw.len());
                let status = if end == raw.len() { 0 } else { 6 };
                let mut response =
                    vec![if offset == 0 { 0xCC } else { 0xD2 }, 0, status, 0, 0xD0, 0];
                response.extend_from_slice(&raw[offset..end]);
                if status == 0 {
                    final_send = Some(SystemTime::now());
                }
                reply(&mut peer, &request, Some(&response)).await?;
                exchanges += 1;
                offset = end;
            }
            Ok::<_, AnyhowError>((
                exchanges,
                final_send.ok_or_else(|| anyhow::anyhow!("final fragment absent"))?,
            ))
        };
        let (outcome, served) = time::timeout(Duration::from_secs(4), async {
            tokio::join!(collect_compiled(&fixture.handle, &items, context), serve)
        })
        .await?;
        let (exchanges, final_send) = served?;
        let outcome = outcome?;
        assert_eq!(exchanges, 17);
        assert!(outcome.fully_observed());
        let [NorthwardData::Telemetry(data)] = outcome.data() else {
            return Err(anyhow::anyhow!("fragmented text lost its device envelope"));
        };
        assert_eq!(data.values.len(), 2);
        let texts = data
            .values
            .iter()
            .map(|sample| match &sample.value {
                Some(NGValue::String(text)) => Ok(text),
                _ => Err(anyhow::anyhow!("fragmented text changed representation")),
            })
            .collect::<AnyhowResult<Vec<_>>>()?;
        assert_eq!(texts[0].len(), 128_000);
        assert!(texts[0].chars().all(|character| character == 'ÿ'));
        assert!(Arc::ptr_eq(texts[0], texts[1]));
        let received = data.values[0]
            .received_time
            .ok_or_else(|| anyhow::anyhow!("fragmented text receive time absent"))?;
        assert!(received >= DateTime::<Utc>::from(final_send));
        assert_eq!(data.values[1].received_time, Some(received));
        assert!(outcome.retained_bytes() >= 128_000);
        assert!(budget.used_bytes() >= root + outcome.retained_bytes());
        let charged = peak.load(Ordering::Acquire);
        assert!(charged >= 128_000 + 64_004);
        assert!(
            charged <= 512_000,
            "fragment work exceeded original 512000-byte channel limit"
        );
        assert!(fixture.pool.check().is_ok());
        let slot = fixture.pool.clients[0].client.lock().await;
        assert!(slot.as_ref().is_some_and(EipClient::is_quiescent));
        drop(slot);
        drop(texts);
        drop(outcome);
        assert_eq!(
            budget.used_bytes(),
            root,
            "fragment/result owner outlived collection"
        );
        Ok(())
    }

    #[tokio::test]
    async fn independent_pycomm3_text_vectors_keep_native_bytes_through_actual_collection(
    ) -> AnyhowResult<()> {
        let vectors: Value = serde_json::from_str(include_str!(
            "../tests/fixtures/native-vectors/pycomm3-strings.json"
        ))?;
        let vectors = vectors["vectors"]
            .as_array()
            .ok_or_else(|| anyhow::anyhow!("independent text vector list absent"))?;
        let (client, mut peer) = test_support_fixture::connected_with_codec(
            MessagingMode::DirectCip,
            ValueCodec::new(TextEncoding::Latin1, 255)?,
        )
        .await?;
        let mut fixture = ManagedFixture::new(client)?;
        let config = &mut Arc::get_mut(&mut fixture.handle.inner)
            .ok_or_else(|| anyhow::anyhow!("shared fixture channel"))?
            .config;
        config.max_response_bytes = 4096;
        config.max_variable_bytes = 512;
        config.max_pending_bytes = 65536;
        let point = Arc::get_mut(&mut fixture.point)
            .ok_or_else(|| anyhow::anyhow!("shared fixture point"))?;
        point.data_type = DataType::String;
        point.target =
            TagTarget::try_from((serde_json::json!({"tagName":"Counter"}), DataType::String))?;
        let items = [(
            Arc::clone(&fixture.device) as Arc<dyn RuntimeDevice>,
            Arc::<[Arc<dyn RuntimePoint>]>::from([
                Arc::clone(&fixture.point) as Arc<dyn RuntimePoint>
            ]),
        )];
        let root = ByteBudget::control_bytes()?;
        let budget = ByteBudget::try_new(root + 1024 * 1024)?;
        fixture.handle.staging = budget.clone();
        for (index, vector) in vectors.iter().enumerate() {
            // Independent vectors may change the remote native storage kind.
            // Retire the prior model explicitly instead of inheriting its wire hint.
            {
                let slot = fixture.pool.clients[0].client.lock().await;
                slot.as_ref()
                    .ok_or_else(|| anyhow::anyhow!("vector native slot absent"))?
                    .refresh_schema()
                    .await;
            }
            let kind = u16::try_from(
                vector["type"]
                    .as_u64()
                    .ok_or_else(|| anyhow::anyhow!("independent wire kind absent"))?,
            )?;
            let hex = vector["payload"]
                .as_str()
                .ok_or_else(|| anyhow::anyhow!("independent payload absent"))?;
            anyhow::ensure!(
                hex.len().is_multiple_of(2),
                "invalid independent payload hex"
            );
            let raw = hex
                .as_bytes()
                .as_chunks::<2>()
                .0
                .iter()
                .map(|pair| Ok(u8::from_str_radix(std_str::from_utf8(pair)?, 16)?))
                .collect::<AnyhowResult<Vec<_>>>()?;
            let expected = vector["text"]
                .as_str()
                .ok_or_else(|| anyhow::anyhow!("independent text absent"))?;
            let context = CollectionContext::new(
                CollectionIdentity {
                    generation: IngressGeneration {
                        config_epoch: ConfigEpoch::initial(),
                        session_epoch: SessionEpoch::initial(),
                    },
                    attempt: u64::try_from(index + 1)?,
                },
                CollectionPlan::from_items(&items, budget.clone())?,
                Instant::now() + Duration::from_secs(3),
                CancellationToken::new(),
            )?;
            let serve = async {
                let request = data_request(&mut peer).await?;
                assert_eq!(request[40], 0x4C);
                let mut response = vec![0xCC, 0, 0, 0];
                response.extend_from_slice(&kind.to_le_bytes());
                response.extend_from_slice(&raw);
                reply(&mut peer, &request, Some(&response)).await?;
                let application = data_request(&mut peer).await?;
                assert_eq!(application[40], 0x4C);
                assert_eq!(&application[42..], &request[42..]);
                reply(&mut peer, &application, Some(&response)).await?;
                Ok::<_, AnyhowError>(())
            };
            let (outcome, served) = time::timeout(Duration::from_secs(4), async {
                tokio::join!(collect_compiled(&fixture.handle, &items, context), serve)
            })
            .await?;
            served?;
            let outcome = outcome?;
            assert!(outcome.fully_observed());
            let [NorthwardData::Telemetry(data)] = outcome.data() else {
                return Err(anyhow::anyhow!("independent text lost device envelope"));
            };
            assert_eq!(data.values.len(), 1);
            assert_eq!(
                data.values[0].value,
                Some(NGValue::String(Arc::from(expected)))
            );
            assert!(fixture.pool.check().is_ok());
            assert!(fixture.pool.clients[0]
                .client
                .lock()
                .await
                .as_ref()
                .is_some_and(EipClient::is_quiescent));
            drop(outcome);
            assert_eq!(
                budget.used_bytes(),
                root,
                "independent vector retained retired work"
            );
        }
        Ok(())
    }

    #[tokio::test]
    async fn published_struct_b_template_rejects_text_without_losing_actual_binary_collection(
    ) -> AnyhowResult<()> {
        let vector: Value = serde_json::from_str(include_str!(
            "../tests/fixtures/native-vectors/rockwell-template.json"
        ))?;
        let octets = |field: &str| -> AnyhowResult<Vec<u8>> {
            let hex = vector[field]
                .as_str()
                .ok_or_else(|| anyhow::anyhow!("published {field} absent"))?;
            anyhow::ensure!(
                hex.len().is_multiple_of(2),
                "published {field} has odd hex length"
            );
            hex.as_bytes()
                .as_chunks::<2>()
                .0
                .iter()
                .map(|pair| Ok(u8::from_str_radix(std_str::from_utf8(pair)?, 16)?))
                .collect()
        };
        let definition = octets("definition")?;
        let attributes = octets("get_attributes_reply")?;
        let attribute_request = octets("get_attributes_request")?;
        let definition_request = octets("read_template_request")?;
        let instance = u16::try_from(
            vector["instance"]
                .as_u64()
                .ok_or_else(|| anyhow::anyhow!("published Template instance absent"))?,
        )?;
        let handle = u16::try_from(
            vector["template"]["structure_handle"]
                .as_u64()
                .ok_or_else(|| anyhow::anyhow!("published Template handle absent"))?,
        )?;
        let parsed =
            UdtManager::new().parse_udt_template(u32::from(instance), 4, 32, &definition)?;
        assert_eq!(parsed.name, "STRUCT_B");
        assert_eq!(parsed.members.len(), 3);
        for (member, (name, kind, offset, size)) in parsed.members.iter().zip([
            ("pilot_on", 0xC1, 0, 1),
            ("hourlyCount", 0xC3, 4, 24),
            ("rate", 0xCA, 28, 4),
        ]) {
            assert_eq!(
                (
                    member.name.as_str(),
                    member.data_type,
                    member.offset,
                    member.size
                ),
                (name, kind, offset, size)
            );
        }
        let (client, mut peer) = test_support_fixture::connected(MessagingMode::DirectCip).await?;
        let mut fixture = ManagedFixture::new(client)?;
        let config = &mut Arc::get_mut(&mut fixture.handle.inner)
            .ok_or_else(|| anyhow::anyhow!("shared fixture channel"))?
            .config;
        config.max_response_bytes = 4096;
        config.max_variable_bytes = 64;
        config.max_pending_bytes = 65536;
        let text = Arc::get_mut(&mut fixture.point)
            .ok_or_else(|| anyhow::anyhow!("shared fixture point"))?;
        text.data_type = DataType::String;
        text.target =
            TagTarget::try_from((serde_json::json!({"tagName":"StructB"}), DataType::String))?;
        let mut binary = text.clone();
        binary.id = 2;
        binary.key = "binary".into();
        binary.data_type = DataType::Binary;
        binary.target =
            TagTarget::try_from((serde_json::json!({"tagName":"StructB"}), DataType::Binary))?;
        let items = [(
            Arc::clone(&fixture.device) as Arc<dyn RuntimeDevice>,
            Arc::<[Arc<dyn RuntimePoint>]>::from([
                Arc::clone(&fixture.point) as Arc<dyn RuntimePoint>,
                Arc::new(binary) as Arc<dyn RuntimePoint>,
            ]),
        )];
        let root = ByteBudget::control_bytes()?;
        let budget = ByteBudget::try_new(root + 1024 * 1024)?;
        fixture.handle.staging = budget.clone();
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
        let mut value = handle.to_le_bytes().to_vec();
        value.extend_from_slice(&[0; 32]);
        value[2] = 1;
        for index in 0..12 {
            value[6 + index * 2..8 + index * 2].copy_from_slice(&(index as i16).to_le_bytes());
        }
        value[30..34].copy_from_slice(&12.5f32.to_le_bytes());
        let serve = async {
            let request = data_request(&mut peer).await?;
            assert_eq!(request[40], 0x4C);
            let mut response = vec![0xCC, 0, 0, 0, 0xA0, 2];
            response.extend_from_slice(&value);
            reply(&mut peer, &request, Some(&response)).await?;
            let request = data_request(&mut peer).await?;
            assert_eq!(request[40], 0x55);
            let mut response = vec![0xD5, 0, 0, 0, 1, 0, 0, 0, 7, 0];
            response.extend_from_slice(b"StructB");
            response.extend_from_slice(&(0x8000 | instance).to_le_bytes());
            reply(&mut peer, &request, Some(&response)).await?;
            let request = data_request(&mut peer).await?;
            assert_eq!(&request[40..50], &attribute_request[..10]);
            assert_eq!(&request[50..], &[1, 0, 2, 0, 4, 0, 5, 0]);
            assert_eq!(attributes.len(), 34);
            // The published request orders attributes4/5/2/1. Keep each exact record
            // and its values, but correlate the reply with this client's1/2/4/5 request.
            let mut response = attributes[..6].to_vec();
            for record in [
                &attributes[28..34],
                &attributes[22..28],
                &attributes[6..14],
                &attributes[14..22],
            ] {
                response.extend_from_slice(record);
            }
            reply(&mut peer, &request, Some(&response)).await?;
            let request = data_request(&mut peer).await?;
            assert_eq!(&request[40..], &definition_request);
            let mut response = vec![0xCC, 0, 0, 0];
            response.extend_from_slice(&definition);
            reply(&mut peer, &request, Some(&response)).await?;
            test_support_wire::controller_guard(&mut peer).await?;
            Ok::<_, AnyhowError>(())
        };
        let (outcome, served) = time::timeout(Duration::from_secs(4), async {
            tokio::join!(collect_compiled(&fixture.handle, &items, context), serve)
        })
        .await?;
        served?;
        let outcome = outcome?;
        assert!(!outcome.fully_observed());
        let [NorthwardData::Telemetry(data)] = outcome.data() else {
            return Err(anyhow::anyhow!("published UDT lost its envelope"));
        };
        assert_eq!(data.values.len(), 1);
        assert_eq!(data.values[0].point_id, 2);
        let Some(NGValue::Binary(binary)) = &data.values[0].value else {
            return Err(anyhow::anyhow!(
                "valid UDT binary was hidden by text refusal"
            ));
        };
        assert_eq!(&binary[..], &value);
        assert!(fixture.pool.check().is_ok());
        assert!(fixture.pool.clients[0]
            .client
            .lock()
            .await
            .as_ref()
            .is_some_and(EipClient::is_quiescent));
        assert!(budget.used_bytes() >= root + outcome.retained_bytes());
        drop(outcome);
        assert_eq!(budget.used_bytes(), root);
        Ok(())
    }

    #[tokio::test]
    async fn cached_structured_collection_uses_fresh_operation_and_retires_work_credit(
    ) -> AnyhowResult<()> {
        for large in [false, true] {
            let (client, mut peer) =
                test_support_fixture::connected(MessagingMode::DirectCip).await?;
            let mut fixture = ManagedFixture::new(client)?;
            let config = &mut Arc::get_mut(&mut fixture.handle.inner)
                .ok_or_else(|| anyhow::anyhow!("shared fixture channel"))?
                .config;
            config.max_response_bytes = 512;
            config.max_variable_bytes = if large { 1024 } else { 64 };
            config.max_pending_bytes = 65536;
            let text = Arc::get_mut(&mut fixture.point)
                .ok_or_else(|| anyhow::anyhow!("shared fixture point"))?;
            text.data_type = DataType::String;
            text.target =
                TagTarget::try_from((serde_json::json!({"tagName":"Text"}), DataType::String))?;
            let mut binary = text.clone();
            binary.id = 2;
            binary.key = "binary".into();
            binary.data_type = DataType::Binary;
            binary.target =
                TagTarget::try_from((serde_json::json!({"tagName":"Text"}), DataType::Binary))?;
            let items = [(
                Arc::clone(&fixture.device) as Arc<dyn RuntimeDevice>,
                Arc::<[Arc<dyn RuntimePoint>]>::from([
                    Arc::clone(&fixture.point) as Arc<dyn RuntimePoint>,
                    Arc::new(binary) as Arc<dyn RuntimePoint>,
                ]),
            )];
            let root = ByteBudget::control_bytes()?;
            let budget = ByteBudget::try_new(root + 1024 * 1024)?;
            fixture.handle.staging = budget.clone();
            for attempt in 1..=2 {
                let cancel = CancellationToken::new();
                let context = CollectionContext::new(
                    CollectionIdentity {
                        generation: IngressGeneration {
                            config_epoch: ConfigEpoch::initial(),
                            session_epoch: SessionEpoch::initial(),
                        },
                        attempt,
                    },
                    CollectionPlan::from_items(&items, budget.clone())?,
                    Instant::now() + Duration::from_secs(3),
                    cancel.clone(),
                )?;
                let serve = async {
                    let request = data_request(&mut peer).await?;
                    assert_eq!(request[40], 0x4C);
                    let text: &[u8] = if large { b"old" } else { &[0xE9] };
                    let structure = if large { 604 } else { 12 };
                    let mut value = vec![0xCC, 0, 0, 0, 0xA0, 2, 0x34, 0x12];
                    value.extend_from_slice(&(text.len() as u32).to_le_bytes());
                    value.extend_from_slice(text);
                    value.resize(8 + structure, 0);
                    let mut final_sent = SystemTime::now();
                    if large {
                        let mut partial = value[..108].to_vec();
                        partial[2] = 6;
                        reply(&mut peer, &request, Some(&partial)).await?;
                        let mut offset = 100usize;
                        while offset < structure {
                            let request = data_request(&mut peer).await?;
                            assert_eq!(request[40], 0x52);
                            assert!(request.ends_with(&(offset as u32).to_le_bytes()));
                            let end = (offset + 200).min(structure);
                            let status = if end == structure { 0 } else { 6 };
                            let mut fragment = vec![0xD2, 0, status, 0];
                            fragment.extend_from_slice(&value[4..8]);
                            fragment.extend_from_slice(&value[8 + offset..8 + end]);
                            if status == 0 {
                                final_sent = SystemTime::now();
                            }
                            assert!(16 + fragment.len() <= 512);
                            reply(&mut peer, &request, Some(&fragment)).await?;
                            offset = end;
                        }
                    } else {
                        reply(&mut peer, &request, Some(&value)).await?;
                    }
                    if attempt == 1 {
                        let request = data_request(&mut peer).await?;
                        assert_eq!(request[40], 0x55);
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
                            (0u16, 0xC4u16, 0u32),
                            (if large { 600 } else { 8 }, 0x20C2, 4),
                        ] {
                            definition.extend_from_slice(&info.to_le_bytes());
                            definition.extend_from_slice(&kind.to_le_bytes());
                            definition.extend_from_slice(&offset.to_le_bytes());
                        }
                        definition.extend_from_slice(b"STRING;fresh-operation\0LEN\0DATA\0");
                        while !(definition.len() + 23).is_multiple_of(4) {
                            definition.push(0);
                        }
                        let mut attrs = vec![0x83, 0, 0, 0, 4, 0];
                        for (id, value) in [(1u16, 0x1234u16), (2, 2)] {
                            attrs.extend_from_slice(&id.to_le_bytes());
                            attrs.extend_from_slice(&[0, 0]);
                            attrs.extend_from_slice(&value.to_le_bytes());
                        }
                        for (id, value) in [
                            (4u16, ((definition.len() + 23) / 4) as u32),
                            (5, if large { 604 } else { 12 }),
                        ] {
                            attrs.extend_from_slice(&id.to_le_bytes());
                            attrs.extend_from_slice(&[0, 0]);
                            attrs.extend_from_slice(&value.to_le_bytes());
                        }
                        let request = data_request(&mut peer).await?;
                        assert_eq!(request[40], 3);
                        reply(&mut peer, &request, Some(&attrs)).await?;
                        let request = data_request(&mut peer).await?;
                        assert_eq!(request[40], 0x4C);
                        let mut response = vec![0xCC, 0, 0, 0];
                        response.extend_from_slice(&definition);
                        reply(&mut peer, &request, Some(&response)).await?;
                    }
                    if !large || attempt == 1 {
                        test_support_wire::controller_guard(&mut peer).await?;
                    }
                    Ok::<_, AnyhowError>(final_sent)
                };
                let (outcome, served) = time::timeout(Duration::from_secs(4), async {
                    tokio::join!(collect_compiled(&fixture.handle, &items, context), serve)
                })
                .await?;
                let final_sent = served?;
                let outcome = outcome?;
                assert_eq!(outcome.fully_observed(), !large);
                let [NorthwardData::Telemetry(data)] = outcome.data() else {
                    return Err(anyhow::anyhow!("cached collection lost envelope"));
                };
                if large {
                    assert_eq!(data.values.len(), 1);
                    assert_eq!(data.values[0].point_id, 2);
                    let Some(NGValue::Binary(bytes)) = &data.values[0].value else {
                        return Err(anyhow::anyhow!(
                            "layout refusal hid actual binary collection"
                        ));
                    };
                    assert_eq!(bytes.len(), 606);
                    assert_eq!(&bytes[..9], &[0x34, 0x12, 3, 0, 0, 0, b'o', b'l', b'd']);
                    assert!(
                        data.values[0]
                            .received_time
                            .ok_or_else(|| anyhow::anyhow!("binary final time absent"))?
                            >= DateTime::<Utc>::from(final_sent)
                    );
                    assert!(outcome.retained_bytes() >= 606);
                    assert!(budget.used_bytes() >= root + outcome.retained_bytes());
                } else {
                    assert_eq!(data.values.len(), 2);
                    assert!(data.values.iter().any(|sample| sample.point_id == 1
                        && sample.value == Some(NGValue::String(Arc::from("é")))));
                    assert!(data.values.iter().any(|sample| matches!(&sample.value,Some(NGValue::Binary(bytes)) if sample.point_id==2 && bytes.len()==14)));
                }
                drop(outcome);
                cancel.cancel();
                assert_eq!(
                    budget.used_bytes(),
                    root,
                    "idle cached layout retained old collection capability/work"
                );
                assert!(fixture.pool.check().is_ok());
                assert!(fixture.pool.clients[0]
                    .client
                    .lock()
                    .await
                    .as_ref()
                    .is_some_and(EipClient::is_quiescent));
            }
        }
        Ok(())
    }

    #[test]
    fn actual_wire_kind_is_preserved_before_the_one_logical_transform() -> DriverResult<()> {
        let value = NGValue::from(NativeValue::try_from(&PlcValue::Dint(5))?);
        assert!(NGValue::try_from(ScalarProjection {
            value: &value,
            wire: DataType::Float64,
            logical: DataType::Float64,
            transform: &Transform::default(),
        })
        .is_err());
        let transform = Transform {
            transform_data_type: Some(DataType::Float64),
            transform_scale: Some(2.5),
            transform_offset: Some(1.0),
            transform_negate: false,
        };
        assert_eq!(
            NGValue::try_from(ScalarProjection {
                value: &value,
                wire: DataType::Int32,
                logical: DataType::Float64,
                transform: &transform
            })?,
            NGValue::Float64(13.5)
        );
        let exact = NGValue::from(NativeValue::try_from(&PlcValue::Ulint(u64::MAX))?);
        assert_eq!(
            NGValue::try_from(ScalarProjection {
                value: &exact,
                wire: DataType::UInt64,
                logical: DataType::UInt64,
                transform: &Transform::default()
            })?,
            NGValue::UInt64(u64::MAX)
        );
        assert!(NativeValue::try_from(&PlcValue::Real(f32::NAN)).is_err());
        Ok(())
    }

    #[test]
    fn payload_timestamp_is_an_explicit_lint_mapping_without_width_coercion() -> DriverResult<()> {
        let value = NGValue::from(NativeValue::try_from(&PlcValue::Lint(1_800_000_000_123))?);
        assert_eq!(
            NGValue::try_from(ScalarProjection {
                value: &value,
                wire: DataType::Timestamp,
                logical: DataType::Timestamp,
                transform: &Transform::default()
            })?,
            NGValue::Timestamp(1_800_000_000_123)
        );
        let value = NGValue::from(NativeValue::try_from(&PlcValue::Dint(123))?);
        assert!(NGValue::try_from(ScalarProjection {
            value: &value,
            wire: DataType::Timestamp,
            logical: DataType::Timestamp,
            transform: &Transform::default()
        })
        .is_err());
        Ok(())
    }

    #[test]
    fn identity_string_aliases_share_the_validated_native_allocation() -> DriverResult<()> {
        let native = PlcValue::String("native text".into());
        let value = NGValue::from(NativeValue::try_from(&native)?);
        let left = NGValue::try_from(ScalarProjection {
            value: &value,
            wire: DataType::String,
            logical: DataType::String,
            transform: &Transform::default(),
        })?;
        let right = NGValue::try_from(ScalarProjection {
            value: &value,
            wire: DataType::String,
            logical: DataType::String,
            transform: &Transform::default(),
        })?;
        let (NGValue::String(left), NGValue::String(right)) = (left, right) else {
            return Err(invalid("unexpected native text projection"));
        };
        assert!(Arc::ptr_eq(&left, &right));
        Ok(())
    }
}
