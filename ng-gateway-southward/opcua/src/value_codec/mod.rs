//! Exact native scalar projection, logical transforms and source metadata.

use chrono::{DateTime, Utc};
use ng_gateway_models::{
    sample::{
        time::{ProtocolTimeKind, ProtocolTimestamp, SourceTimeStatus},
        Freshness, PointSample, QualityValidity, RawQuality, SampleUpdateKind, SourceQuality,
    },
    value::{data_type::DataType, NGValue},
};
use ng_gateway_sdk::{
    error::{DriverError, DriverResult},
    southward::codec::ValueCodec,
    transform::Transform,
};
use opcua_types::{ByteString, DataValue, StatusCode, UAString, Variant};
use std::{alloc::Layout, mem, sync::Arc};

/// Exact physical material remains borrowed until a declared alias needs ownership.
pub(crate) enum NativeValue<'a> {
    /// Original built-in scalar bits.
    Inline(NGValue),
    /// Native UTF-8, including the distinction from a null UAString.
    Text(&'a str),
    /// Native bytes, including the distinction from a null ByteString.
    Binary(&'a [u8]),
}

impl<'a> TryFrom<&'a Variant> for NativeValue<'a> {
    type Error = DriverError;
    fn try_from(value: &'a Variant) -> DriverResult<Self> {
        let value = match value {
            Variant::Boolean(value) => NGValue::Boolean(*value),
            Variant::SByte(value) => NGValue::Int8(*value),
            Variant::Byte(value) => NGValue::UInt8(*value),
            Variant::Int16(value) => NGValue::Int16(*value),
            Variant::UInt16(value) => NGValue::UInt16(*value),
            Variant::Int32(value) => NGValue::Int32(*value),
            Variant::UInt32(value) => NGValue::UInt32(*value),
            Variant::Int64(value) => NGValue::Int64(*value),
            Variant::UInt64(value) => NGValue::UInt64(*value),
            Variant::Float(value) => NGValue::Float32(*value),
            Variant::Double(value) => NGValue::Float64(*value),
            Variant::DateTime(value) => NGValue::Timestamp(value.as_chrono().timestamp_millis()),
            Variant::String(value) if !value.is_null() => return Ok(Self::Text(value.as_ref())),
            Variant::ByteString(value) if !value.is_null() => {
                return Ok(Self::Binary(value.as_ref()))
            }
            _ => {
                return Err(DriverError::ValidationError(
                    "Unsupported or null native OPC UA scalar".into(),
                ))
            }
        };
        Ok(Self::Inline(value))
    }
}

impl<'a> NativeValue<'a> {
    /// Select a real declared wire representation before allocating host backing.
    /// String aliases take precedence; Int128-only aliases parse borrowed decimal UTF-8.
    pub(crate) fn prepare(self, wires: impl Iterator<Item = DataType>) -> DriverResult<Self> {
        let mut int128 = false;
        for wire in wires {
            match (&self, wire) {
                (Self::Inline(value), wire) if value.data_type() == wire => return Ok(self),
                (Self::Text(_), DataType::String) | (Self::Binary(_), DataType::Binary) => {
                    return Ok(self)
                }
                (Self::Text(_), DataType::Int128) => int128 = true,
                _ => {}
            }
        }
        if int128 {
            if let Self::Text(value) = self {
                return Ok(Self::Inline(NGValue::Int128(value.parse().map_err(
                    |_| {
                        DriverError::ValidationError(
                            "OPC UA Int128 profile requires an exact decimal String".into(),
                        )
                    },
                )?)));
            }
        }
        Err(DriverError::ValidationError(
            "Configured OPC UA wire type differs from the native scalar".into(),
        ))
    }

    /// Simultaneous host backing and binary compaction layouts.
    pub(crate) fn heap_bytes(&self) -> DriverResult<usize> {
        match self {
            Self::Inline(_) => Ok(0),
            Self::Text(value) => arc_bytes(value.len()),
            Self::Binary(value) => value
                .len()
                .checked_mul(2)
                .and_then(|bytes| bytes.checked_add(4 * mem::size_of::<usize>()))
                .ok_or_else(|| DriverError::ResourceExhausted {
                    resource: "OPC UA binary host layout".into(),
                }),
        }
    }
}

impl From<NativeValue<'_>> for NGValue {
    fn from(value: NativeValue<'_>) -> Self {
        match value {
            NativeValue::Inline(value) => value,
            NativeValue::Text(value) => Self::String(Arc::from(value)),
            NativeValue::Binary(value) => {
                Self::Binary(ng_gateway_models::value::binary::BinaryValue::from(value))
            }
        }
    }
}

/// One alias's exact declared context over an already admitted physical value.
pub(crate) struct ScalarProjection<'a> {
    /// Admitted material, never an unowned native receive frame.
    pub value: &'a NGValue,
    /// Exact configured wire representation.
    pub wire: DataType,
    /// Explicit logical target.
    pub logical: DataType,
    /// One configured uplink transform.
    pub transform: &'a Transform,
}

impl TryFrom<ScalarProjection<'_>> for NGValue {
    type Error = DriverError;
    fn try_from(projection: ScalarProjection<'_>) -> DriverResult<Self> {
        let extended;
        let value = match (projection.value, projection.wire) {
            (NGValue::String(value), DataType::Int128) => {
                extended = NGValue::Int128(value.parse().map_err(|_| {
                    DriverError::ValidationError(
                        "OPC UA Int128 profile requires an exact decimal String".into(),
                    )
                })?);
                &extended
            }
            (value, wire) if value.data_type() == wire => value,
            _ => {
                return Err(DriverError::ValidationError(
                    "Configured OPC UA wire type differs from admitted physical material".into(),
                ))
            }
        };
        ValueCodec::wire_to_logical_value(
            value,
            projection.wire,
            projection.logical,
            projection.transform,
        )
    }
}

/// Layout of an owned Arc payload under the declared Rust Global allocator contract.
pub(super) fn arc_bytes(length: usize) -> DriverResult<usize> {
    Layout::new::<[usize; 2]>()
        .extend(
            Layout::array::<u8>(length).map_err(|_| DriverError::ResourceExhausted {
                resource: "OPC UA Arc payload layout".into(),
            })?,
        )
        .map(|(layout, _)| layout.pad_to_align().size())
        .map_err(|_| DriverError::ResourceExhausted {
            resource: "OPC UA Arc aggregate layout".into(),
        })
}

/// OPC UA sample metadata and control-value adaptation. Binary encoding,
/// sessions and security remain owned by the native client library.
pub struct OpcUaCodec;

impl OpcUaCodec {
    /// Effective native status evidence consists of one protocol Arc and four raw bytes.
    pub(super) fn sample_heap_bytes() -> DriverResult<usize> {
        arc_bytes("opcua-status-code".len())?
            .checked_add(arc_bytes(4)?)
            .ok_or_else(|| DriverError::ResourceExhausted {
                resource: "OPC UA status evidence".into(),
            })
    }

    /// Preserve OPC UA source quality and its distinct source/server timestamps.
    pub fn point_sample(
        point_id: i32,
        point_key: Arc<str>,
        value: DriverResult<Option<NGValue>>,
        data: &DataValue,
        received: DateTime<Utc>,
    ) -> PointSample {
        let now = received;
        // Part 4 DataValue requires ignoring the value when source severity is Bad.
        // Keep the real status and timestamps even if a nonconforming server sent
        // a value with an incompatible native representation.
        let value = if data.status.is_some_and(|status| status.is_bad()) {
            Ok(None)
        } else {
            value
        };
        let value = match value {
            Ok(value) => value,
            Err(_) => {
                // The failure is local representation loss, never fabricated
                // device quality. Freshness updates preserve the host baseline.
                tracing::warn!(
                    point_id,
                    "OPC UA scalar violates the declared point representation"
                );
                return PointSample::uninitialized(point_id, point_key, now)
                    .with_freshness(Freshness::Stale, now);
            }
        };
        let mut sample = match value {
            Some(value) => PointSample::observed(point_id, point_key, value, now),
            None => PointSample::uninitialized(point_id, point_key, now),
        };
        sample.freshness = Freshness::Current;
        sample.received_time = Some(now);
        sample.update_kind = SampleUpdateKind::Observation;
        sample.source_time_status = SourceTimeStatus::NotProvided;
        sample.source_time = data
            .source_timestamp
            .as_ref()
            .filter(|time| !time.is_null())
            .map(|time| time.as_chrono());
        if sample.source_time.is_some() {
            sample.source_time_status = SourceTimeStatus::Provided;
        }
        sample.protocol_time = data
            .server_timestamp
            .as_ref()
            .filter(|time| !time.is_null())
            .map(|time| ProtocolTimestamp {
                kind: ProtocolTimeKind::UpstreamServer,
                time: time.as_chrono(),
            });
        // Part 6, 5.2.2.17: an absent StatusCode bit encodes Good; it is
        // an effective protocol code, rather than unknown source quality.
        let status = data.status.unwrap_or(StatusCode::Good);
        sample.source_quality = SourceQuality {
            test: None,
            validity: if status.is_bad() {
                QualityValidity::Invalid
            } else if status.is_uncertain() {
                QualityValidity::Questionable
            } else {
                QualityValidity::Good
            },
            raw: Some(RawQuality {
                protocol: Arc::from("opcua-status-code"),
                bytes: Arc::from(status.bits().to_le_bytes()),
                bit_len: 32,
            }),
        };
        sample
    }

    /// Convert a strongly-typed `NGValue` into an OPC UA `Variant` according to the expected `DataType`.
    ///
    /// # Best practice
    /// `Driver::write_point` should use this typed API to avoid allocating/interpreting
    /// `serde_json::Value` on the hot path. Keep `value_to_variant` for `execute_action`
    /// which supports object parameters.
    pub fn value_to_variant(v: &NGValue, dt: DataType) -> Option<Variant> {
        match dt {
            DataType::Boolean => bool::try_from(v).ok().map(Variant::Boolean),
            DataType::Int8 => i8::try_from(v).ok().map(Variant::SByte),
            DataType::UInt8 => u8::try_from(v).ok().map(Variant::Byte),
            DataType::Int16 => i16::try_from(v).ok().map(Variant::Int16),
            DataType::UInt16 => u16::try_from(v).ok().map(Variant::UInt16),
            DataType::Int32 => i32::try_from(v).ok().map(Variant::Int32),
            DataType::UInt32 => u32::try_from(v).ok().map(Variant::UInt32),
            DataType::Int64 => i64::try_from(v).ok().map(Variant::Int64),
            DataType::Int128 => i128::try_from(v)
                .ok()
                .map(|v| Variant::String(UAString::from(v.to_string()))),
            DataType::UInt64 => u64::try_from(v).ok().map(Variant::UInt64),
            DataType::Float32 => f32::try_from(v).ok().map(Variant::Float),
            DataType::Float64 => f64::try_from(v).ok().map(Variant::Double),
            DataType::String => String::try_from(v)
                .ok()
                .map(|s| Variant::String(UAString::from(s))),
            DataType::Binary => v
                .try_into()
                .ok()
                .map(|b: Vec<u8>| Variant::ByteString(ByteString::from(b))),
            DataType::Timestamp => i64::try_from(v).ok().and_then(|ms| {
                chrono::DateTime::<Utc>::from_timestamp_millis(ms)
                    .map(|dt| Variant::DateTime(Box::new(opcua_types::DateTime::from(dt))))
            }),
        }
    }
}

#[cfg(test)]
#[path = "../../tests/unit/value_codec.rs"]
mod tests;
