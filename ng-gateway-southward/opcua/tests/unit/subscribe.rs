//! Subscription projection admission, physical backing and destruction regressions.

use super::*;
use crate::types::{DeviceMeta, OpcUaPoint};
use bytes::Bytes;
use ng_gateway_models::{
    sample::{Freshness, QualityValidity},
    value::{binary::BinaryValue, data_type::DataType},
};
use ng_gateway_sdk::{southward::types::AccessMode, transform::Transform};
use opcua_types::{ByteString, StatusCode, Variant};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

/// Three aliases include both envelope kinds and two independent business devices.
pub(super) fn aliases(data_type: DataType) -> DriverResult<(PointSnapshot, Vec<PointMeta>)> {
    let mut metas = Vec::new();
    for (id, device_id, kind) in [
        (1, 7, DataPointType::Telemetry),
        (2, 7, DataPointType::Attribute),
        (3, 8, DataPointType::Telemetry),
    ] {
        metas.push(PointMeta {
            device_id,
            point: Arc::new(OpcUaPoint {
                id,
                device_id,
                name: format!("alias-{id}"),
                key: format!("alias-{id}"),
                r#type: kind,
                data_type,
                access_mode: AccessMode::ReadWrite,
                unit: None,
                min_value: None,
                max_value: None,
                transform: Transform::default(),
                node_id: "nsu=urn:test;s=Shared".parse()?,
            }),
        });
    }
    let snapshot = PointSnapshot {
        node_to_meta: [(NodeId::new(2, "Shared"), metas.clone())].into(),
        devices: [
            (
                7,
                DeviceMeta {
                    name: "first device".into(),
                    status: Status::Enabled,
                },
            ),
            (
                8,
                DeviceMeta {
                    name: "second device".into(),
                    status: Status::Enabled,
                },
            ),
        ]
        .into(),
    };
    Ok((snapshot, metas))
}

fn first_value(batch: &CallbackBatch) -> Option<&NGValue> {
    let NorthwardData::Telemetry(first) = batch.data.first()? else {
        return None;
    };
    first.values.first()?.value.as_ref()
}

fn one_notification(
    snapshot: &PointSnapshot,
    aliases: &[PointMeta],
    budget: &ByteBudget,
    value: &DataValue,
    received: DateTime<Utc>,
) -> DriverResult<CallbackBatch> {
    let row = Reading::new(snapshot, 11, aliases, value)?;
    CallbackBatch::new(snapshot, &[row], budget, received)
}

#[test]
fn callback_preserves_native_order_quality_and_scope_across_one_commit() -> DriverResult<()> {
    let (snapshot, metas) = aliases(DataType::Int32)?;
    let received = Utc::now();
    let good = DataValue::value_only(Variant::Int32(17));
    let questionable = DataValue {
        status: Some(StatusCode::Uncertain),
        ..DataValue::value_only(Variant::Int32(19))
    };
    let input = [
        Reading::new(&snapshot, 9, &metas[2..], &good)?,
        Reading::new(&snapshot, 1, &metas[1..2], &questionable)?,
        Reading::new(&snapshot, 4, &metas[..1], &good)?,
    ];
    let budget = ByteBudget::try_new(65536).expect("test admission");
    let before = budget.used_bytes();
    let batch = CallbackBatch::new(&snapshot, &input, &budget, received)?;
    let [NorthwardData::Telemetry(first), NorthwardData::Attributes(second), NorthwardData::Telemetry(last)] =
        batch.data.as_slice()
    else {
        return Err(DriverError::ExecutionError(
            "lost or reordered envelopes".into(),
        ));
    };
    for (value, id, reading, quality) in [
        (&first.values[0], 3, 17, QualityValidity::Good),
        (
            &second.client_attributes[0],
            2,
            19,
            QualityValidity::Questionable,
        ),
        (&last.values[0], 1, 17, QualityValidity::Good),
    ] {
        assert_eq!(value.point_id, id);
        assert_eq!(value.value, Some(NGValue::Int32(reading)));
        assert_eq!(value.source_quality.validity, quality);
        assert_eq!(value.received_time, Some(received));
    }
    let used = budget.used_bytes();
    assert_eq!(
        used - before,
        input.iter().map(|reading| reading.bytes).sum::<usize>()
    );
    drop(batch);
    assert_eq!(budget.used_bytes(), before);
    let short = ByteBudget::try_new(used - 1).expect("test admission");
    assert!(matches!(
        CallbackBatch::new(&snapshot, &input, &short, received),
        Err(DriverError::ResourceExhausted { .. })
    ));
    assert_eq!(short.used_bytes(), before);
    Ok(())
}

/// Measure an actual owned Arc's dynamic layout, independently of the producer's
/// declared lengths and pre-allocation cost model.
fn observed_arc_bytes<T: ?Sized>(value: &Arc<T>) -> DriverResult<usize> {
    Layout::new::<[AtomicUsize; 2]>()
        .extend(Layout::for_value(value.as_ref()))
        .map(|(layout, _)| layout.pad_to_align().size())
        .map_err(|_| DriverError::ResourceExhausted {
            resource: "observed Arc layout".into(),
        })
}

#[test]
fn callback_complete_alias_batch_fits_its_exact_admission_and_shares_one_string() -> DriverResult<()>
{
    let (snapshot, metas) = aliases(DataType::String)?;
    let data = DataValue::value_only(Variant::String("shared physical value".into()));
    let received = Utc::now();
    let measured = ByteBudget::try_new(usize::MAX).expect("test budget admission");
    let first = one_notification(&snapshot, &metas, &measured, &data, received)?;
    let bytes = measured.used_bytes() - ByteBudget::control_bytes().expect("root layout");
    assert!(bytes > 0);
    drop(first);
    assert_eq!(
        measured.used_bytes(),
        ByteBudget::control_bytes().expect("root layout")
    );
    let root76 = ByteBudget::control_bytes().expect("test root layout");
    let budget = ByteBudget::try_new(root76.checked_add(bytes).expect("test quota total"))
        .expect("test budget admission");
    let batch = one_notification(&snapshot, &metas, &budget, &data, received)?;
    assert_eq!(
        budget.used_bytes(),
        bytes + ByteBudget::control_bytes().expect("root layout")
    );
    assert_eq!(batch.data.len(), 3);
    assert_eq!(batch.data.capacity(), 3);
    let Some(NGValue::String(backing)) = first_value(&batch) else {
        return Err(DriverError::ValidationError(
            "missing admitted string".into(),
        ));
    };
    let weak = Arc::downgrade(backing);
    let mut observed_bytes = Layout::array::<NorthwardData>(batch.data.capacity())
        .map_err(|_| DriverError::ResourceExhausted {
            resource: "observed envelopes".into(),
        })?
        .size()
        + observed_arc_bytes(backing)?;
    for envelope in &batch.data {
        let samples = match envelope {
            NorthwardData::Telemetry(data) => {
                assert_eq!(data.metadata.capacity(), 0);
                observed_bytes += data.device_name.capacity();
                &data.values
            }
            NorthwardData::Attributes(data) => {
                observed_bytes += data.device_name.capacity();
                &data.client_attributes
            }
            _ => {
                return Err(DriverError::ValidationError(
                    "unexpected report envelope".into(),
                ))
            }
        };
        assert_eq!(samples.capacity(), 1);
        observed_bytes += Layout::array::<PointSample>(samples.capacity())
            .map_err(|_| DriverError::ResourceExhausted {
                resource: "observed samples".into(),
            })?
            .size();
        let sample = &samples[0];
        observed_bytes += observed_arc_bytes(&sample.point_key)?;
        let raw = sample.source_quality.raw.as_ref().ok_or_else(|| {
            DriverError::ValidationError("missing actual source quality backing".into())
        })?;
        observed_bytes += observed_arc_bytes(&raw.protocol)? + observed_arc_bytes(&raw.bytes)?;
        let Some(NGValue::String(value)) = &sample.value else {
            return Err(DriverError::ValidationError("missing alias string".into()));
        };
        assert!(Arc::ptr_eq(backing, value));
        assert_eq!(sample.received_time, Some(received));
        assert_eq!(sample.source_time, None);
        assert_eq!(sample.source_quality.validity, QualityValidity::Good);
    }
    assert_eq!(
        observed_bytes, bytes,
        "actual owned layouts must equal their retained credit"
    );
    drop(batch);
    assert_eq!(
        budget.used_bytes(),
        ByteBudget::control_bytes().expect("root layout")
    );
    assert!(weak.upgrade().is_none());
    let root77 = ByteBudget::control_bytes().expect("test root layout");
    let denied = ByteBudget::try_new(root77.checked_add(bytes - 1).expect("test quota total"))
        .expect("test budget admission");
    assert!(matches!(
        one_notification(&snapshot, &metas, &denied, &data, received),
        Err(DriverError::ResourceExhausted { .. })
    ));
    assert_eq!(
        denied.used_bytes(),
        ByteBudget::control_bytes().expect("root layout")
    );
    let recovered = one_notification(&snapshot, &metas, &budget, &data, received)?;
    assert_eq!(recovered.data.len(), 3);
    Ok(())
}

/// Real Bytes owner records whether staging credit outlives its final reference.
struct BinaryOwner {
    bytes: [u8; 2],
    budget: ByteBudget,
    retired: Arc<AtomicBool>,
}

impl AsRef<[u8]> for BinaryOwner {
    fn as_ref(&self) -> &[u8] {
        &self.bytes
    }
}

impl Drop for BinaryOwner {
    fn drop(&mut self) {
        assert!(
            self.budget.used_bytes() > ByteBudget::control_bytes().expect("root layout"),
            "callback released credit before actual backing"
        );
        self.retired.store(true, Ordering::Release);
    }
}

#[test]
fn callback_binary_actual_owner_retires_before_its_staging_lease() -> DriverResult<()> {
    let (snapshot, metas) = aliases(DataType::Binary)?;
    let data = DataValue::value_only(Variant::ByteString(ByteString::from(vec![4, 2])));
    let root78 = ByteBudget::control_bytes().expect("test root layout");
    let budget = ByteBudget::try_new(root78.checked_add(16384).expect("test quota total"))
        .expect("test budget admission");
    let mut batch = one_notification(&snapshot, &metas, &budget, &data, Utc::now())?;
    let Some(NGValue::Binary(wire)) = first_value(&batch) else {
        return Err(DriverError::ValidationError(
            "missing admitted binary".into(),
        ));
    };
    for envelope in &batch.data {
        let sample = match envelope {
            NorthwardData::Telemetry(data) => &data.values[0],
            NorthwardData::Attributes(data) => &data.client_attributes[0],
            _ => return Err(DriverError::ValidationError("unexpected envelope".into())),
        };
        let Some(NGValue::Binary(value)) = &sample.value else {
            return Err(DriverError::ValidationError("missing binary alias".into()));
        };
        assert_eq!(wire.as_ptr(), value.as_ptr());
    }
    let retired = Arc::new(AtomicBool::new(false));
    let backing = Bytes::from_owner(BinaryOwner {
        bytes: [4, 2],
        budget: budget.clone(),
        retired: Arc::clone(&retired),
    });
    assert!(!retired.load(Ordering::Acquire));
    let canonical: BinaryValue = backing.as_ref().into();
    drop(backing);
    assert!(retired.load(Ordering::Acquire));
    for envelope in &mut batch.data {
        let samples = match envelope {
            NorthwardData::Telemetry(data) => &mut data.values,
            NorthwardData::Attributes(data) => &mut data.client_attributes,
            _ => return Err(DriverError::ValidationError("unexpected envelope".into())),
        };
        samples[0].value = Some(NGValue::Binary(canonical.clone()));
    }
    drop(canonical);
    drop(batch);
    assert!(retired.load(Ordering::Acquire));
    assert_eq!(budget.used_bytes(), root78);
    Ok(())
}

#[test]
fn callback_disabled_topology_needs_no_credit_and_missing_device_is_rejected() -> DriverResult<()> {
    let (mut snapshot, metas) = aliases(DataType::String)?;
    for device in snapshot.devices.values_mut() {
        device.status = Status::Disabled;
    }
    let data = DataValue::value_only(Variant::String("unused".into()));
    let root79 = ByteBudget::control_bytes().expect("test root layout");
    let budget = ByteBudget::try_new(root79.checked_add(0).expect("test quota total"))
        .expect("test budget admission");
    let batch = one_notification(&snapshot, &metas, &budget, &data, Utc::now())?;
    assert!(batch.data.is_empty());
    assert!(first_value(&batch).is_none());
    assert_eq!(budget.used_bytes(), root79);
    snapshot.devices.remove(&8);
    assert!(matches!(
        one_notification(&snapshot, &metas, &budget, &data, Utc::now()),
        Err(DriverError::ConfigurationError(_))
    ));
    Ok(())
}

#[test]
fn callback_bad_source_status_preserves_quality_and_omits_even_mismatched_value() -> DriverResult<()>
{
    let (snapshot, metas) = aliases(DataType::Int32)?;
    let data = DataValue {
        value: Some(Variant::String("must not be consumed".into())),
        status: Some(StatusCode::BadNoCommunication),
        ..Default::default()
    };
    let root80 = ByteBudget::control_bytes().expect("test root layout");
    let budget = ByteBudget::try_new(root80.checked_add(16384).expect("test quota total"))
        .expect("test budget admission");
    let received = Utc::now();
    let batch = one_notification(&snapshot, &metas, &budget, &data, received)?;
    assert!(first_value(&batch).is_none());
    for envelope in &batch.data {
        let sample = match envelope {
            NorthwardData::Telemetry(data) => &data.values[0],
            NorthwardData::Attributes(data) => &data.client_attributes[0],
            _ => return Err(DriverError::ValidationError("unexpected envelope".into())),
        };
        assert_eq!(sample.value, None);
        assert_eq!(sample.source_quality.validity, QualityValidity::Invalid);
        assert_eq!(sample.freshness, Freshness::Current);
        assert_eq!(sample.received_time, Some(received));
        assert_eq!(
            sample
                .source_quality
                .raw
                .as_ref()
                .map(|raw| raw.bytes.as_ref()),
            Some(
                StatusCode::BadNoCommunication
                    .bits()
                    .to_le_bytes()
                    .as_slice()
            )
        );
    }
    Ok(())
}
