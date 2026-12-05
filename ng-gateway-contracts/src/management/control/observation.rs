//! The management representation of a current field observation.

#[cfg(test)]
use crate::management::schema;
use chrono::{DateTime, Utc};
use ng_gateway_models::{
    sample::{
        time::{DataTimestamp, ProtocolTimestamp, SourceTimeStatus},
        Freshness, PointSample, QualityValidity, RawQuality, SampleOrigin, SampleUpdateKind,
        SourceQuality, TimeQuality,
    },
    value::{data_type::DataType, NGValue},
};
#[cfg(test)]
use schemars::{JsonSchema, Schema, SchemaGenerator};
use serde::{ser::Error, Serialize, Serializer};
use serde_with::{serde_as, DisplayFromStr};
#[cfg(test)]
use std::borrow::Cow;
use std::fmt::{Display, Formatter, Result as FmtResult};

#[derive(Serialize)]
#[cfg_attr(test, derive(schemars::JsonSchema), schemars(deny_unknown_fields))]
pub(super) struct ObservationView<'a> {
    point_id: i32,
    point_key: &'a str,
    #[serde(serialize_with = "serialize_value")]
    #[cfg_attr(test, schemars(with = "super::super::schema::JsonValue"))]
    value: Option<&'a NGValue>,
    #[cfg_attr(test, schemars(with = "Option<super::super::schema::DataTypeCode>"))]
    value_type: Option<DataType>,
    source_quality: SourceQualityView<'a>,
    #[cfg_attr(test, schemars(with = "String"))]
    freshness: Freshness,
    #[cfg_attr(test, schemars(with = "Option<String>"))]
    source_time: Option<DateTime<Utc>>,
    #[cfg_attr(test, schemars(with = "String"))]
    source_time_status: SourceTimeStatus,
    time_quality: Option<TimeQualityView<'a>>,
    #[cfg_attr(test, schemars(with = "Option<ProtocolTimeSchema>"))]
    protocol_time: Option<ProtocolTimestamp>,
    #[cfg_attr(test, schemars(with = "Option<String>"))]
    received_time: Option<DateTime<Utc>>,
    #[cfg_attr(test, schemars(with = "String"))]
    state_changed_at: DateTime<Utc>,
    #[cfg_attr(test, schemars(with = "Option<DataTimeSchema>"))]
    data_time: Option<DataTimestamp>,
    origin: OriginView<'a>,
    #[cfg_attr(test, schemars(with = "String"))]
    update_kind: SampleUpdateKind,
}

impl<'a> From<&'a PointSample> for ObservationView<'a> {
    fn from(sample: &'a PointSample) -> Self {
        Self {
            point_id: sample.point_id,
            point_key: &sample.point_key,
            value: sample.value.as_ref(),
            value_type: sample.value_type,
            source_quality: SourceQualityView::from(&sample.source_quality),
            freshness: sample.freshness,
            source_time: sample.source_time,
            source_time_status: sample.source_time_status,
            time_quality: sample.time_quality.as_ref().map(TimeQualityView::from),
            protocol_time: sample.protocol_time,
            received_time: sample.received_time,
            state_changed_at: sample.state_changed_at,
            data_time: sample.data_time(),
            origin: OriginView::from(&sample.origin),
            update_kind: sample.update_kind,
        }
    }
}

pub(super) fn serialize_current<S: Serializer>(
    sample: &Option<&PointSample>,
    serializer: S,
) -> Result<S::Ok, S::Error> {
    match sample {
        Some(sample) => {
            sample.validate_time().map_err(S::Error::custom)?;
            serializer.serialize_some(&ObservationView::from(*sample))
        }
        None => serializer.serialize_none(),
    }
}

#[derive(Serialize)]
#[cfg_attr(test, derive(schemars::JsonSchema), schemars(deny_unknown_fields))]
struct RawQualityView<'a> {
    protocol: &'a str,
    bytes: &'a [u8],
    bit_len: u16,
}

impl<'a> From<&'a RawQuality> for RawQualityView<'a> {
    fn from(quality: &'a RawQuality) -> Self {
        Self {
            protocol: &quality.protocol,
            bytes: &quality.bytes,
            bit_len: quality.bit_len,
        }
    }
}

#[derive(Serialize)]
#[cfg_attr(test, derive(schemars::JsonSchema), schemars(deny_unknown_fields))]
struct SourceQualityView<'a> {
    #[cfg_attr(test, schemars(with = "String"))]
    validity: QualityValidity,
    raw: Option<RawQualityView<'a>>,
    test: Option<bool>,
}

impl<'a> From<&'a SourceQuality> for SourceQualityView<'a> {
    fn from(quality: &'a SourceQuality) -> Self {
        Self {
            validity: quality.validity,
            raw: quality.raw.as_ref().map(RawQualityView::from),
            test: quality.test,
        }
    }
}

#[derive(Serialize)]
#[cfg_attr(test, derive(schemars::JsonSchema), schemars(deny_unknown_fields))]
struct TimeQualityView<'a> {
    #[cfg_attr(test, schemars(with = "String"))]
    validity: QualityValidity,
    clock_failure: Option<bool>,
    clock_not_synchronized: Option<bool>,
    leap_seconds_known: Option<bool>,
    summer_time: Option<bool>,
    substituted: Option<bool>,
    accuracy: Option<u8>,
    raw: Option<RawQualityView<'a>>,
}

impl<'a> From<&'a TimeQuality> for TimeQualityView<'a> {
    fn from(quality: &'a TimeQuality) -> Self {
        Self {
            validity: quality.validity,
            clock_failure: quality.clock_failure,
            clock_not_synchronized: quality.clock_not_synchronized,
            leap_seconds_known: quality.leap_seconds_known,
            summer_time: quality.summer_time,
            substituted: quality.substituted,
            accuracy: quality.accuracy,
            raw: quality.raw.as_ref().map(RawQualityView::from),
        }
    }
}

#[serde_as]
#[derive(Serialize)]
#[cfg_attr(test, derive(schemars::JsonSchema), schemars(deny_unknown_fields))]
struct OriginView<'a> {
    source_id: Option<&'a str>,
    #[serde_as(as = "Option<DisplayFromStr>")]
    #[cfg_attr(test, schemars(with = "Option<DecimalSchema>"))]
    config_epoch: Option<u64>,
    #[serde_as(as = "Option<DisplayFromStr>")]
    #[cfg_attr(test, schemars(with = "Option<DecimalSchema>"))]
    session_epoch: Option<u64>,
    #[serde_as(as = "Option<DisplayFromStr>")]
    #[cfg_attr(test, schemars(with = "Option<DecimalSchema>"))]
    source_epoch: Option<u64>,
}

impl<'a> From<&'a SampleOrigin> for OriginView<'a> {
    fn from(origin: &'a SampleOrigin) -> Self {
        Self {
            source_id: origin.source_id.as_deref(),
            config_epoch: origin.config_epoch,
            session_epoch: origin.session_epoch,
            source_epoch: origin.source_epoch,
        }
    }
}

enum FloatBits {
    Float32(u32),
    Float64(u64),
}

impl Display for FloatBits {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> FmtResult {
        match self {
            Self::Float32(bits) => write!(formatter, "{bits:08x}"),
            Self::Float64(bits) => write!(formatter, "{bits:016x}"),
        }
    }
}

#[serde_as]
#[derive(Serialize)]
struct ObservedFloat {
    #[serde_as(as = "DisplayFromStr")]
    ieee754_bits: FloatBits,
}

fn serialize_value<S: Serializer>(
    value: &Option<&NGValue>,
    serializer: S,
) -> Result<S::Ok, S::Error> {
    let bits = match value {
        Some(NGValue::Timestamp(timestamp)) => return serializer.collect_str(timestamp),
        Some(NGValue::Float32(value)) if !value.is_finite() => FloatBits::Float32(value.to_bits()),
        Some(NGValue::Float64(value)) if !value.is_finite() => FloatBits::Float64(value.to_bits()),
        _ => return value.serialize(serializer),
    };
    ObservedFloat { ieee754_bits: bits }.serialize(serializer)
}

#[cfg(test)]
struct DecimalSchema;

#[cfg(test)]
impl JsonSchema for DecimalSchema {
    fn schema_name() -> Cow<'static, str> {
        "UnsignedDecimal".into()
    }

    fn json_schema(generator: &mut SchemaGenerator) -> Schema {
        schema::count_schema(generator)
    }
}

#[cfg(test)]
struct ProtocolTimeSchema;

#[cfg(test)]
impl JsonSchema for ProtocolTimeSchema {
    fn schema_name() -> Cow<'static, str> {
        "ProtocolObservationTime".into()
    }

    fn json_schema(_: &mut SchemaGenerator) -> Schema {
        schemars::json_schema!({
            "type": "object", "additionalProperties": false, "required": ["kind", "time"],
            "properties": {"kind": {"type": "string"}, "time": {"type": "string"}},
        })
    }
}

#[cfg(test)]
struct DataTimeSchema;

#[cfg(test)]
impl JsonSchema for DataTimeSchema {
    fn schema_name() -> Cow<'static, str> {
        "ObservationDataTime".into()
    }

    fn json_schema(_: &mut SchemaGenerator) -> Schema {
        schemars::json_schema!({
            "type": "object", "additionalProperties": false,
            "required": ["time", "origin", "fallback"],
            "properties": {
                "time": {"type": "string"}, "origin": {"type": "string"},
                "fallback": {"type": ["object", "null"]},
            },
        })
    }
}
