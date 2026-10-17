//! Exact native scalar projection; inverse transforms remain owned by Core.
use ng_gateway_sdk::{
    error::{DriverError, DriverResult},
    southward::{codec::ValueCodec, types::DataType},
    transform::Transform,
    value::NGValue,
};
use rust_ethernet_ip::PlcValue;
use std::{cell::OnceCell, sync::Arc};

/// One validated observation borrows text until a matching wire type needs ownership.
pub(crate) struct NativeValue<'native>(NativeStorage<'native>);

enum NativeStorage<'native> {
    Inline(NGValue),
    Text {
        text: &'native str,
        owned: OnceCell<NGValue>,
    },
}

impl<'native> TryFrom<&'native PlcValue> for NativeValue<'native> {
    type Error = DriverError;
    fn try_from(value: &'native PlcValue) -> DriverResult<Self> {
        let raw = match value {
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
            PlcValue::String(value) => {
                return Ok(Self(NativeStorage::Text {
                    text: value.as_str(),
                    owned: OnceCell::new(),
                }))
            }
            _ => return Err(invalid("unsupported native container or nonfinite scalar")),
        };
        Ok(Self(NativeStorage::Inline(raw)))
    }
}

impl NativeValue<'_> {
    /// Admit the actual wire type before applying the one configured logical transform.
    pub(crate) fn project(
        &self,
        wire: DataType,
        logical: DataType,
        transform: &Transform,
    ) -> DriverResult<NGValue> {
        let raw = match &self.0 {
            NativeStorage::Inline(raw) => raw,
            NativeStorage::Text { text, owned } => {
                if wire != DataType::String {
                    return Err(invalid("configured wire type differs from native scalar type; use an explicit logical transform"));
                }
                // Every admitted identity alias clones this single shared owner.
                owned.get_or_init(|| NGValue::String(Arc::from(*text)))
            }
        };
        let timestamp;
        let wire_value = if wire == DataType::Timestamp {
            let NGValue::Int64(value) = raw else {
                return Err(invalid(
                    "timestamp wire payload requires native LINT milliseconds",
                ));
            };
            timestamp = NGValue::Timestamp(*value);
            &timestamp
        } else {
            if raw.data_type() != wire {
                return Err(invalid("configured wire type differs from native scalar type; use an explicit logical transform"));
            }
            raw
        };
        ValueCodec::wire_to_logical_value(wire_value, wire, logical, transform)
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
    use crate::test_support::{
        fixture::{connected, ManagedFixture},
        native::read_physical,
        wire::{data_request, reply},
    };
    use ng_gateway_sdk::{
        collection::{CollectionContext, CollectionIdentity, CollectionPoint},
        ingress::{IngressGeneration, PendingIngressBudget},
        southward::{supervised::SouthwardHandle, RuntimeDevice, RuntimePoint},
    };
    use rust_ethernet_ip::request::{MessagingMode, RequestOptions};
    use std::{
        sync::atomic::{AtomicUsize, Ordering},
        time::{Duration, Instant},
    };
    use tokio_util::sync::CancellationToken;

    #[tokio::test]
    async fn numeric_wire_mismatch_cannot_exceed_real_collection_text_credit() -> anyhow::Result<()>
    {
        for (wire, pending) in [(DataType::String, 512_000), (DataType::Int32, 240_000)] {
            let (client, mut peer) =
                connected(rust_ethernet_ip::request::MessagingMode::UnconnectedSend).await?;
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
            point.target = crate::types::ScalarTarget::try_from((
                serde_json::json!({"tagName":"Counter"}),
                wire,
            ))?;
            let budget = Arc::new(PendingIngressBudget::new(2 * 1024 * 1024));
            fixture.handle.staging = Arc::clone(&budget);
            let device: Arc<dyn RuntimeDevice> =
                Arc::clone(&fixture.device) as Arc<dyn RuntimeDevice>;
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
                Instant::now() + Duration::from_secs(3),
                CancellationToken::new(),
                Arc::clone(&budget),
            )?;
            let admitted = AtomicUsize::new(0);
            let mut leaf = vec![0xCC, 0, 0, 0, 0xD0, 0];
            leaf.extend_from_slice(&64_000u16.to_le_bytes());
            leaf.resize(leaf.len() + 64_000, 0xFF);
            let receiver = async {
                for index in 0..if wire == DataType::String { 3 } else { 2 } {
                    let request = data_request(&mut peer).await?;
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
                Ok::<_, anyhow::Error>(())
            };
            let collect_and_inspect = async {
                let outcome = fixture.handle.collect_data(&items, context).await?;
                assert_eq!(outcome.fully_observed(), wire == DataType::String);
                drop(outcome);
                let client = fixture.pool.clients[0]
                    .client
                    .lock()
                    .await
                    .take()
                    .ok_or_else(|| anyhow::anyhow!("native client was not returned quiescent"))?;
                let options = RequestOptions::new(
                    Instant::now() + Duration::from_secs(2),
                    CancellationToken::new(),
                    CancellationToken::new(),
                    MessagingMode::UnconnectedSend,
                    usize::from(u16::MAX),
                    fixture.handle.inner.config.scalar_profile()?,
                    rust_ethernet_ip::logix::MetadataLimits::default(),
                )?;
                // Repeat the same wire value under the original physical type mask.
                // Numeric storage must be refused before any owned text decoding.
                let completion = read_physical(
                    client,
                    &["Counter"],
                    fixture.point.target.read_types,
                    options,
                )
                .await?;
                *fixture.pool.clients[0].client.lock().await = Some(completion.client);
                let mut values = completion.values;
                assert_eq!(values.len(), 1);
                let result = values
                    .pop()
                    .ok_or_else(|| anyhow::anyhow!("missing scalar"))?
                    .value;
                let native = if wire == DataType::Int32 {
                    assert!(matches!(
                        result,
                        Err(rust_ethernet_ip::request::ScalarReadError::TypeMismatch {
                            actual: rust_ethernet_ip::scalar::ScalarType::String,
                            ..
                        })
                    ));
                    return Ok((0, 0));
                } else {
                    result.map_err(|error| anyhow::anyhow!(error.to_string()))?
                };
                let PlcValue::String(text) = &native else {
                    return Err(anyhow::anyhow!("nonstring native fixture"));
                };
                assert_eq!(text.len(), 128_000);
                let projected = NativeValue::try_from(&native)?;
                let result = projected.project(wire, wire, &Transform::default());
                assert_eq!(result.is_ok(), wire == DataType::String);
                let host_owned = match &projected.0 {
                    NativeStorage::Text { owned, .. } => match owned.get() {
                        Some(NGValue::String(text)) => text.len(),
                        _ => 0,
                    },
                    NativeStorage::Inline(_) => 0,
                };
                Ok::<_, anyhow::Error>((text.capacity(), host_owned))
            };
            let (owned, receiver) = tokio::join!(collect_and_inspect, receiver);
            receiver?;
            let (native, host) = owned?;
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

    #[test]
    fn actual_wire_kind_is_preserved_before_the_one_logical_transform() -> DriverResult<()> {
        let value = NativeValue::try_from(&PlcValue::Dint(5))?;
        assert!(value
            .project(DataType::Float64, DataType::Float64, &Transform::default())
            .is_err());
        let transform = Transform {
            transform_data_type: Some(DataType::Float64),
            transform_scale: Some(2.5),
            transform_offset: Some(1.0),
            transform_negate: false,
        };
        assert_eq!(
            value.project(DataType::Int32, DataType::Float64, &transform)?,
            NGValue::Float64(13.5)
        );
        let exact = NativeValue::try_from(&PlcValue::Ulint(u64::MAX))?;
        assert_eq!(
            exact.project(DataType::UInt64, DataType::UInt64, &Transform::default())?,
            NGValue::UInt64(u64::MAX)
        );
        assert!(NativeValue::try_from(&PlcValue::Real(f32::NAN)).is_err());
        Ok(())
    }

    #[test]
    fn payload_timestamp_is_an_explicit_lint_mapping_without_width_coercion() -> DriverResult<()> {
        let value = NativeValue::try_from(&PlcValue::Lint(1_800_000_000_123))?;
        assert_eq!(
            value.project(
                DataType::Timestamp,
                DataType::Timestamp,
                &Transform::default()
            )?,
            NGValue::Timestamp(1_800_000_000_123)
        );
        assert!(NativeValue::try_from(&PlcValue::Dint(123))?
            .project(
                DataType::Timestamp,
                DataType::Timestamp,
                &Transform::default()
            )
            .is_err());
        Ok(())
    }

    #[test]
    fn identity_string_aliases_share_the_validated_native_allocation() -> DriverResult<()> {
        let native = PlcValue::String("native text".into());
        let value = NativeValue::try_from(&native)?;
        let left = value.project(DataType::String, DataType::String, &Transform::default())?;
        let right = value.project(DataType::String, DataType::String, &Transform::default())?;
        let (NGValue::String(left), NGValue::String(right)) = (left, right) else {
            return Err(invalid("unexpected native text projection"));
        };
        assert!(Arc::ptr_eq(&left, &right));
        Ok(())
    }
}
