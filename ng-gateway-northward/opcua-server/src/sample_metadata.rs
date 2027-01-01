//! Atomic native value and read-only source metadata projection.

use crate::codec::sample_to_data_value;
use chrono::{DateTime, Utc};
use ng_gateway_models::{
    sample::{
        time::{DataTimestamp, ProtocolTimestamp, SourceTimeStatus},
        Freshness, SampleUpdateKind,
    },
    value::data_type::DataType,
};
use ng_gateway_runtime::admission::ByteBudget;
use ng_gateway_sdk::delivery_view::{
    BorrowedPointSample, BorrowedSampleOrigin, BorrowedSourceQuality, BorrowedTimeQuality,
};
use opcua_nodes::{
    address_space::AddressSpace, import::ImportedItem, AccessLevel, Base, NodeType,
    ReferenceDirection, VariableBuilder,
};
use opcua_types::{
    admission::{buffer::ByteBuffer, DecodeScope, Decoded},
    DataTypeId, DataValue, DateTime as OpcuaTypesDateTime, EncodingResult, Error, Identifier,
    LocalizedText, NodeClass, NodeId, QualifiedName, ReferenceTypeId, StatusCode, UAString,
    VariableTypeId, Variant,
};
use serde::Serialize;
use std::io::Write;

/// Metadata exposed through the point's read-only `SampleMetadata` property.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct SampleMetadata<'a> {
    value_type: Option<DataType>,
    source_quality: BorrowedSourceQuality<'a>,
    freshness: Freshness,
    source_time: Option<DateTime<Utc>>,
    source_time_status: SourceTimeStatus,
    data_time: Option<DataTimestamp>,
    time_quality: Option<BorrowedTimeQuality<'a>>,
    protocol_time: Option<ProtocolTimestamp>,
    received_time: Option<DateTime<Utc>>,
    state_changed_at: DateTime<Utc>,
    origin: BorrowedSampleOrigin<'a>,
    update_kind: SampleUpdateKind,
}

/// Actual value and metadata owners retained until the explicit notification commit.
pub(crate) struct AppliedSample {
    pub value: Decoded<DataValue>,
    pub metadata: Decoded<DataValue>,
}

/// Produce actual admitted common properties inside the concrete node allocation factory.
pub(crate) fn node_properties(
    budget: &ByteBudget,
    id: &NodeId,
    class: NodeClass,
    browse: &str,
    display: &str,
) -> EncodingResult<Base> {
    Base::new_full(
        Decoded::cloned(id, DecodeScope::new(budget))?,
        class,
        Decoded::<QualifiedName>::try_from((id.namespace, browse, DecodeScope::new(budget)))?,
        Decoded::<LocalizedText>::try_from(("", display, DecodeScope::new(budget)))?,
        None,
        None,
        None,
    )
}

/// Derive the property identity while retaining actual formatted backing in the original domain.
pub(crate) fn metadata_node_id(
    point: &NodeId,
    budget: &ByteBudget,
) -> EncodingResult<Decoded<NodeId>> {
    let scope = DecodeScope::new(budget);
    let mut output = ByteBuffer::new(&scope, budget.limit())?;
    let result = match &point.identifier {
        Identifier::String(value) => write!(&mut output, "{value}/SampleMetadata"),
        identifier => write!(&mut output, "{identifier}/SampleMetadata"),
    };
    if result.is_err() {
        return Err(Error::new(
            output.failure().unwrap_or(StatusCode::BadEncodingError),
            "Cannot format admitted metadata identity",
        ));
    }
    output
        .finish()?
        .try_map(|bytes| {
            String::from_utf8(bytes)
                .map(|name| NodeId::new(point.namespace, name))
                .map_err(|_| StatusCode::BadEncodingError)
        })
        .map_err(|status| Error::new(status, "Metadata identity is not UTF-8"))
}

/// Stage a complete read-only property without mutating the resident graph.
pub(crate) fn metadata_node(
    point: &NodeId,
    id: &NodeId,
    budget: &ByteBudget,
) -> EncodingResult<ImportedItem> {
    node_properties(
        budget,
        id,
        NodeClass::Variable,
        "SampleMetadata",
        "SampleMetadata",
    )
    .and_then(|properties| VariableBuilder::new(properties, 2))?
    .data_type(DecodeScope::new(budget).finish(DataTypeId::String.into()))?
    .data_value(DecodeScope::new(budget).finish(DataValue {
        value: Some(Variant::Empty),
        status: Some(StatusCode::BadWaitingForInitialData),
        ..Default::default()
    }))?
    .access_level(AccessLevel::CURRENT_READ)
    .user_access_level(AccessLevel::CURRENT_READ)
    .property_of(point)?
    .reference(
        &VariableTypeId::PropertyType.into(),
        ReferenceTypeId::HasTypeDefinition,
        ReferenceDirection::Forward,
    )?
    .try_into()
}

/// Prepare both complete native fields before either correlated resident target changes.
pub(crate) fn apply_sample(
    space: &mut AddressSpace,
    point: &NodeId,
    metadata_id: &NodeId,
    sample: &BorrowedPointSample<'_>,
) -> EncodingResult<AppliedSample> {
    let budget = space.allocation_budget().clone();
    for id in [point, metadata_id] {
        if !matches!(space.find_node(id), Some(NodeType::Variable(_))) {
            return Err(Error::new(
                StatusCode::BadNodeIdUnknown,
                "Native sample target is missing",
            ));
        }
    }
    let metadata = SampleMetadata {
        value_type: sample.value_type,
        source_quality: sample.source_quality,
        freshness: sample.freshness,
        source_time: sample.source_time,
        source_time_status: sample.source_time_status,
        data_time: sample.data_time(),
        time_quality: sample.time_quality,
        protocol_time: sample.protocol_time,
        received_time: sample.received_time,
        state_changed_at: sample.state_changed_at,
        origin: sample.origin,
        update_kind: sample.update_kind,
    };
    let scope = DecodeScope::new(&budget);
    let mut output = ByteBuffer::new(&scope, budget.limit())?;
    if serde_json::to_writer(&mut output, &metadata).is_err() {
        return Err(Error::new(
            output.failure().unwrap_or(StatusCode::BadEncodingError),
            "Native sample metadata serialization refused",
        ));
    }
    let metadata = output
        .finish()?
        .try_map(|bytes| {
            String::from_utf8(bytes)
                .map(UAString::from)
                .map_err(|_| StatusCode::BadEncodingError)
        })
        .map_err(|status| Error::new(status, "Native sample metadata is not UTF-8"))?
        .map(|text| DataValue {
            value: Some(Variant::String(text)),
            server_timestamp: sample.gateway_time().map(OpcuaTypesDateTime::from),
            status: Some(StatusCode::Good),
            ..Default::default()
        });
    let value = sample_to_data_value(sample, &budget)?;
    let stored_value = Decoded::cloned(value.as_ref(), DecodeScope::new(&budget))?;
    let stored_metadata = Decoded::cloned(metadata.as_ref(), DecodeScope::new(&budget))?;
    let [value_target, metadata_target] = space.variables_mut(point, metadata_id)?;
    let value_prepared = value_target.prepare_data_value(stored_value)?;
    let metadata_prepared = metadata_target.prepare_data_value(stored_metadata)?;
    value_prepared.commit();
    metadata_prepared.commit();
    Ok(AppliedSample { value, metadata })
}

#[cfg(test)]
mod tests {
    use super::{apply_sample, metadata_node, metadata_node_id, node_properties};
    use chrono::{Duration, Utc};
    use ng_gateway_models::{
        sample::{
            time::{ProtocolTimeKind, ProtocolTimestamp, SourceTimeStatus},
            PointSample, QualityValidity, RawQuality, SourceQuality, TimeQuality,
        },
        value::NGValue,
    };
    use ng_gateway_runtime::admission::ByteBudget;
    use ng_gateway_sdk::delivery_view::BorrowedPointSample;
    use opcua_nodes::{address_space::AddressSpace, NodeInsertTarget, NodeType, VariableBuilder};
    use opcua_types::{
        admission::{DecodeScope, Decoded},
        numeric_range::NumericRange,
        DataEncoding, DataTypeId, DataValue, NodeClass, NodeId, StatusCode, TimestampsToReturn,
        Variant,
    };
    use serde_json::Value;
    use std::{error::Error, sync::Arc};

    fn read(space: &AddressSpace, id: &NodeId) -> Result<Decoded<DataValue>, Box<dyn Error>> {
        let Some(NodeType::Variable(variable)) = space.find_node(id) else {
            return Err("missing variable".into());
        };
        Ok(variable.value(
            TimestampsToReturn::Both,
            &NumericRange::default(),
            &DataEncoding::Binary,
            0.0,
        )?)
    }

    #[test]
    fn property_round_trip_preserves_raw_bit_length_clock_quality_and_times(
    ) -> Result<(), Box<dyn Error>> {
        for bit_len in [13, 14] {
            let budget = {
                let root = ByteBudget::control_bytes().expect("test root layout");
                ByteBudget::try_new(root.checked_add(1 << 20).expect("test quota total"))
                    .expect("test budget admission")
            };
            let mut space = AddressSpace::new(&budget);
            space.register_namespace("urn:sample-metadata-test", 2)?;
            let id = NodeId::new(2, "channel/device/value");
            let point = node_properties(&budget, &id, NodeClass::Variable, "value", "value")
                .and_then(|properties| VariableBuilder::new(properties, 0))?
                .data_type(DecodeScope::new(&budget).finish(DataTypeId::Boolean.into()))?
                .data_value(
                    DecodeScope::new(&budget)
                        .finish(DataValue::value_only(Variant::Boolean(false))),
                )?;
            assert!(space.insert(point.try_into()?)?);
            let canonical = metadata_node_id(&id, &budget)?;
            assert_eq!(
                canonical.as_ref(),
                &NodeId::new(2, "channel/device/value/SampleMetadata")
            );
            // A second installation assigns a numeric target. Reconstructing a
            // path from the value ID would address a nonexistent property.
            let assigned = NodeId::new(2, 8102u32);
            let metadata_id = if bit_len == 13 {
                canonical.as_ref()
            } else {
                &assigned
            };
            assert!(space.insert(metadata_node(&id, metadata_id, &budget)?)?);
            assert_eq!(
                read(&space, metadata_id)?.status,
                Some(StatusCode::BadWaitingForInitialData)
            );
            let now = Utc::now();
            let mut sample =
                PointSample::observed(1, Arc::from("value"), NGValue::Boolean(true), now);
            sample.source_time = Some(now - Duration::seconds(3));
            sample.source_time_status = SourceTimeStatus::Provided;
            sample.protocol_time = Some(ProtocolTimestamp {
                kind: ProtocolTimeKind::ReportCreated,
                time: now - Duration::seconds(1),
            });
            let last_bit = if bit_len == 13 { 0x08 } else { 0x04 };
            sample.source_quality = SourceQuality {
                test: None,
                validity: QualityValidity::Good,
                raw: Some(RawQuality {
                    protocol: Arc::from("iec61850-quality"),
                    bytes: Arc::from([0x00, last_bit]),
                    bit_len,
                }),
            };
            sample.time_quality = Some(TimeQuality {
                validity: QualityValidity::Unknown,
                summer_time: None,
                substituted: None,
                clock_failure: Some(false),
                clock_not_synchronized: Some(true),
                leap_seconds_known: Some(true),
                accuracy: Some(10),
                raw: None,
            });
            for _ in 0..1000 {
                apply_sample(
                    &mut space,
                    &id,
                    metadata_id,
                    &BorrowedPointSample::from_sample(&sample),
                )?;
            }
            if bit_len == 14 {
                assert!(space.find_node(canonical.as_ref()).is_none());
            }
            let metadata = read(&space, metadata_id)?;
            let Some(Variant::String(json)) = metadata.value.as_ref() else {
                return Err("metadata must be JSON string".into());
            };
            let decoded: Value = serde_json::from_str(json.as_ref())?;
            assert_eq!(decoded["sourceQuality"]["raw"]["bitLen"], bit_len);
            assert!(decoded["sourceQuality"]["test"].is_null());
            assert_eq!(decoded["timeQuality"]["clockFailure"], false);
            assert_eq!(decoded["timeQuality"]["clockNotSynchronized"], true);
            assert!(decoded["timeQuality"]["summerTime"].is_null());
            assert_eq!(
                decoded["sourceQuality"]["raw"]["bytes"],
                serde_json::json!([0x00, last_bit])
            );
            assert_eq!(decoded["timeQuality"]["clockNotSynchronized"], true);
            assert_eq!(
                decoded["sourceTime"],
                serde_json::to_value(sample.source_time)?
            );
            assert_eq!(
                decoded["protocolTime"],
                serde_json::to_value(sample.protocol_time)?
            );
            assert_eq!(
                decoded["receivedTime"],
                serde_json::to_value(sample.received_time)?
            );
            assert!(decoded.get("value").is_none());
        }
        Ok(())
    }

    #[test]
    fn missing_metadata_rejects_application_before_value_mutation() -> Result<(), Box<dyn Error>> {
        let budget = {
            let root = ByteBudget::control_bytes().expect("test root layout");
            ByteBudget::try_new(root.checked_add(1 << 20).expect("test quota total"))
                .expect("test budget admission")
        };
        let mut space = AddressSpace::new(&budget);
        space.register_namespace("urn:sample-metadata-test", 2)?;
        let id = NodeId::new(2, "channel/device/value");
        let point = node_properties(&budget, &id, NodeClass::Variable, "value", "value")
            .and_then(|properties| VariableBuilder::new(properties, 0))?
            .data_type(DecodeScope::new(&budget).finish(DataTypeId::Boolean.into()))?
            .data_value(
                DecodeScope::new(&budget).finish(DataValue::value_only(Variant::Boolean(false))),
            )?;
        assert!(space.insert(point.try_into()?)?);
        let metadata_id = metadata_node_id(&id, &budget)?;
        let sample =
            PointSample::observed(1, Arc::from("value"), NGValue::Boolean(true), Utc::now());
        assert!(matches!(
            apply_sample(&mut space,&id,metadata_id.as_ref(), &BorrowedPointSample::from_sample(&sample)),
            Err(error) if error.status() == StatusCode::BadNodeIdUnknown
        ));
        assert_eq!(read(&space, &id)?.value, Some(Variant::Boolean(false)));
        Ok(())
    }
    #[test]
    fn projection_refusal_and_second_target_failure_leave_both_old_fields_and_cleanup_needs_no_quota(
    ) -> Result<(), Box<dyn Error>> {
        let budget = {
            let root = ByteBudget::control_bytes().expect("test root layout");
            ByteBudget::try_new(root.checked_add(1 << 20).expect("test quota total"))
                .expect("test budget admission")
        };
        let mut space = AddressSpace::new(&budget);
        space.register_namespace("urn:atomic-projection", 2)?;
        let id = NodeId::new(2, "value");
        let point = node_properties(&budget, &id, NodeClass::Variable, "value", "value")
            .and_then(|properties| VariableBuilder::new(properties, 0))?
            .data_type(DecodeScope::new(&budget).finish(DataTypeId::Boolean.into()))?
            .data_value(
                DecodeScope::new(&budget).finish(DataValue::value_only(Variant::Boolean(false))),
            )?;
        assert!(space.insert(point.try_into()?)?);
        let metadata_id = metadata_node_id(&id, &budget)?;
        assert!(space.insert(metadata_node(&id, metadata_id.as_ref(), &budget)?)?);
        let sample =
            PointSample::observed(1, Arc::from("value"), NGValue::Boolean(true), Utc::now());
        let pressure = budget
            .reserve(budget.limit() - budget.used_bytes() - 128)
            .ok_or("quota fill failed")?;
        assert!(
            matches!(apply_sample(&mut space,&id,metadata_id.as_ref(), &BorrowedPointSample::from_sample(&sample)), Err(error) if error.status() == StatusCode::BadEncodingLimitsExceeded)
        );
        assert_eq!(read(&space, &id)?.value, Some(Variant::Boolean(false)));
        assert_eq!(
            read(&space, metadata_id.as_ref())?.status,
            Some(StatusCode::BadWaitingForInitialData)
        );
        drop(pressure);
        let Some(NodeType::Variable(variable)) = space.find_node_mut(metadata_id.as_ref()) else {
            return Err("metadata variable missing".into());
        };
        variable.set_value_rank(1)?;
        assert!(
            matches!(apply_sample(&mut space,&id,metadata_id.as_ref(), &BorrowedPointSample::from_sample(&sample)), Err(error) if error.status() == StatusCode::BadTypeMismatch)
        );
        assert_eq!(read(&space, &id)?.value, Some(Variant::Boolean(false)));
        let Some(NodeType::Variable(variable)) = space.find_node_mut(metadata_id.as_ref()) else {
            return Err("metadata variable missing".into());
        };
        variable.set_value_rank(-1)?;
        let applied = apply_sample(
            &mut space,
            &id,
            metadata_id.as_ref(),
            &BorrowedPointSample::from_sample(&sample),
        )?;
        assert_eq!(read(&space, &id)?.value, Some(Variant::Boolean(true)));
        assert!(
            matches!(space.variables_mut(&id, &id), Err(error) if error.status() == StatusCode::BadInvalidArgument)
        );
        drop(applied);
        let pressure = budget
            .reserve(budget.limit() - budget.used_bytes())
            .ok_or("full quota fill failed")?;
        assert!(space
            .delete_property(&id, id.namespace, "SampleMetadata")
            .is_some());
        assert!(space.delete(&id, true).is_some());
        assert!(!space.node_exists(metadata_id.as_ref()));
        assert!(!space.node_exists(&id));
        drop(pressure);
        drop(metadata_id);
        drop(space);
        assert_eq!(
            budget.used_bytes(),
            ByteBudget::control_bytes().expect("root layout")
        );
        Ok(())
    }
}
