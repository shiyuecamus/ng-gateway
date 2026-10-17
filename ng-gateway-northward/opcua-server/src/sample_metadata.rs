//! Atomic native value and read-only source metadata projection.

use crate::codec::sample_to_data_value;
use chrono::{DateTime, Utc};
use ng_gateway_sdk::{
    sample::{
        time::{DataTimestamp, ProtocolTimestamp, SourceTimeStatus},
        Freshness, PointSample, SampleOrigin, SampleUpdateKind, SourceQuality, TimeQuality,
    },
    southward::types::DataType,
};
use opcua::{
    nodes::{NodeType, ReferenceDirection},
    server::address_space::{AccessLevel, AddressSpace, VariableBuilder},
    types::{
        DataTypeId, DataValue, Identifier, NodeId, ReferenceTypeId, StatusCode, UAString,
        VariableTypeId, Variant,
    },
};
use serde::Serialize;

/// Metadata exposed through the point's read-only `SampleMetadata` property.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct SampleMetadata<'a> {
    value_type: Option<DataType>,
    source_quality: &'a SourceQuality,
    freshness: Freshness,
    source_time: Option<DateTime<Utc>>,
    source_time_status: SourceTimeStatus,
    data_time: Option<DataTimestamp>,
    time_quality: &'a Option<TimeQuality>,
    protocol_time: Option<ProtocolTimestamp>,
    received_time: Option<DateTime<Utc>>,
    state_changed_at: DateTime<Utc>,
    origin: &'a SampleOrigin,
    update_kind: SampleUpdateKind,
}

/// Values committed together and subsequently sent to OPC UA subscriptions.
pub(crate) struct AppliedSample {
    pub value: DataValue,
    pub metadata_id: NodeId,
    pub metadata: DataValue,
}

/// Derive the property identity without colliding with escaped three-part point paths.
pub(crate) fn metadata_node_id(point: &NodeId) -> NodeId {
    let identifier = match &point.identifier {
        Identifier::String(value) => value.to_string(),
        identifier => identifier.to_string(),
    };
    NodeId::new(point.namespace, format!("{identifier}/SampleMetadata"))
}

/// Create a read-only property while the caller owns the address-space write lock.
pub(crate) fn ensure_metadata_node(
    space: &mut AddressSpace,
    point: &NodeId,
) -> Result<(), StatusCode> {
    let id = metadata_node_id(point);
    if space.node_exists(&id) {
        return Ok(());
    }
    if !VariableBuilder::new(&id, "SampleMetadata", "SampleMetadata")
        .data_type(DataTypeId::String)
        .access_level(AccessLevel::CURRENT_READ)
        .user_access_level(AccessLevel::CURRENT_READ)
        .property_of(point.clone())
        .reference(
            VariableTypeId::PropertyType,
            ReferenceTypeId::HasTypeDefinition,
            ReferenceDirection::Forward,
        )
        .insert(space)
    {
        return Err(StatusCode::BadInternalError);
    }
    let Some(NodeType::Variable(variable)) = space.find_mut(&id) else {
        return Err(StatusCode::BadNodeIdUnknown);
    };
    variable.set_data_value(DataValue {
        value: Some(Variant::Empty),
        status: Some(StatusCode::BadWaitingForInitialData),
        ..Default::default()
    });
    Ok(())
}

/// Validate both nodes before changing either and commit them under one write lock.
pub(crate) fn apply_sample(
    space: &mut AddressSpace,
    point: &NodeId,
    sample: &PointSample,
) -> Result<AppliedSample, StatusCode> {
    let metadata_id = metadata_node_id(point);
    for id in [point, &metadata_id] {
        if !matches!(space.find(id), Some(NodeType::Variable(_))) {
            return Err(StatusCode::BadNodeIdUnknown);
        }
    }
    let metadata = SampleMetadata {
        value_type: sample.value_type,
        source_quality: &sample.source_quality,
        freshness: sample.freshness,
        source_time: sample.source_time,
        source_time_status: sample.source_time_status,
        data_time: sample.data_time(),
        time_quality: &sample.time_quality,
        protocol_time: sample.protocol_time,
        received_time: sample.received_time,
        state_changed_at: sample.state_changed_at,
        origin: &sample.origin,
        update_kind: sample.update_kind,
    };
    let json = serde_json::to_string(&metadata).map_err(|_| StatusCode::BadEncodingError)?;
    let metadata = DataValue {
        value: Some(Variant::String(UAString::from(json))),
        server_timestamp: sample.gateway_time().map(opcua::types::DateTime::from),
        status: Some(StatusCode::Good),
        ..Default::default()
    };
    let value = sample_to_data_value(sample);
    let Some(NodeType::Variable(variable)) = space.find_mut(point) else {
        return Err(StatusCode::BadNodeIdUnknown);
    };
    variable.set_data_value(value.clone());
    let Some(NodeType::Variable(variable)) = space.find_mut(&metadata_id) else {
        return Err(StatusCode::BadNodeIdUnknown);
    };
    variable.set_data_value(metadata.clone());
    Ok(AppliedSample {
        value,
        metadata_id,
        metadata,
    })
}

#[cfg(test)]
mod tests {
    use super::{apply_sample, ensure_metadata_node, metadata_node_id};
    use chrono::{Duration, Utc};
    use ng_gateway_sdk::sample::time::{ProtocolTimeKind, ProtocolTimestamp, SourceTimeStatus};
    use ng_gateway_sdk::{
        sample::{PointSample, QualityValidity, RawQuality, SourceQuality, TimeQuality},
        value::NGValue,
    };
    use opcua::types::numeric_range::NumericRange;
    use opcua::{
        nodes::NodeType,
        server::address_space::{AddressSpace, VariableBuilder},
        types::{
            DataEncoding, DataTypeId, DataValue, NodeId, StatusCode, TimestampsToReturn, Variant,
        },
    };
    use std::{error::Error, sync::Arc};

    fn read(space: &AddressSpace, id: &NodeId) -> Result<DataValue, Box<dyn Error>> {
        let Some(NodeType::Variable(variable)) = space.find(id) else {
            return Err("missing variable".into());
        };
        Ok(variable.value(
            TimestampsToReturn::Both,
            &NumericRange::default(),
            &DataEncoding::Binary,
            0.0,
        ))
    }

    #[test]
    fn property_round_trip_preserves_raw_bit_length_clock_quality_and_times(
    ) -> Result<(), Box<dyn Error>> {
        for bit_len in [13, 14] {
            let mut space = AddressSpace::new();
            space.add_namespace("urn:sample-metadata-test", 2);
            let id = NodeId::new(2, "channel/device/value");
            assert!(VariableBuilder::new(&id, "value", "value")
                .data_type(DataTypeId::Boolean)
                .value(false)
                .insert(&mut space));
            ensure_metadata_node(&mut space, &id)?;
            assert_eq!(
                read(&space, &metadata_node_id(&id))?.status,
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
            apply_sample(&mut space, &id, &sample)?;
            let metadata = read(&space, &metadata_node_id(&id))?;
            let Some(Variant::String(json)) = metadata.value else {
                return Err("metadata must be JSON string".into());
            };
            let decoded: serde_json::Value = serde_json::from_str(json.as_ref())?;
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
        let mut space = AddressSpace::new();
        space.add_namespace("urn:sample-metadata-test", 2);
        let id = NodeId::new(2, "channel/device/value");
        assert!(VariableBuilder::new(&id, "value", "value")
            .data_type(DataTypeId::Boolean)
            .value(false)
            .insert(&mut space));
        let sample =
            PointSample::observed(1, Arc::from("value"), NGValue::Boolean(true), Utc::now());
        assert!(matches!(
            apply_sample(&mut space, &id, &sample),
            Err(StatusCode::BadNodeIdUnknown)
        ));
        assert_eq!(read(&space, &id)?.value, Some(Variant::Boolean(false)));
        Ok(())
    }
}
