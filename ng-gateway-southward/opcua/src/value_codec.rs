//! Exact native scalar projection, logical transforms and source metadata.

use bytes::Bytes;
use chrono::{DateTime, Utc};
use ng_gateway_sdk::{
    error::{DriverError, DriverResult},
    sample::{
        time::{ProtocolTimeKind, ProtocolTimestamp, SourceTimeStatus},
        Freshness, PointSample, QualityValidity, RawQuality, SampleUpdateKind, SourceQuality,
    },
    southward::{codec::ValueCodec, types::DataType},
    transform::Transform,
    value::NGValue,
};
use opcua::types::{ByteString, DataValue, StatusCode, UAString, Variant};
use std::{cell::OnceCell, sync::Arc};

/// One decoded native scalar keeps large data borrowed until a matching wire
/// declaration needs ownership. Aliases clone the same admitted String/Binary.
pub(crate) struct NativeValue<'a>(NativeStorage<'a>);

/// Borrow native variable data until the declared wire representation admits it.
enum NativeStorage<'a> {
    /// Exact fixed-size scalar, including the original IEEE float bits.
    Inline(NGValue),
    Text {
        /// Native UTF-8 characters with their original null/empty distinction.
        text: &'a str,
        /// One host owner shared by all admitted String aliases.
        owned: OnceCell<NGValue>,
    },
    Binary {
        /// Native bytes borrowed only for this observation's lifetime.
        bytes: &'a [u8],
        /// One compact host copy, never an unmetered native backing allocation.
        owned: OnceCell<NGValue>,
    },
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
            Variant::String(value) if !value.is_null() => {
                return Ok(Self(NativeStorage::Text {
                    text: value.as_ref(),
                    owned: OnceCell::new(),
                }))
            }
            Variant::ByteString(value) if !value.is_null() => {
                return Ok(Self(NativeStorage::Binary {
                    bytes: value.as_ref(),
                    owned: OnceCell::new(),
                }))
            }
            _ => {
                return Err(DriverError::ValidationError(
                    "Unsupported or null native OPC UA scalar".into(),
                ))
            }
        };
        Ok(Self(NativeStorage::Inline(value)))
    }
}

impl NativeValue<'_> {
    /// Validate native wire identity before applying exactly one explicit logical
    /// transform. Native integers never take a preliminary floating-point path.
    pub(crate) fn project(
        &self,
        wire: DataType,
        logical: DataType,
        transform: &Transform,
    ) -> DriverResult<NGValue> {
        let extended;
        let raw = match &self.0 {
            NativeStorage::Inline(value) if value.data_type() == wire => value,
            NativeStorage::Text { text, owned } if wire == DataType::String => {
                owned.get_or_init(|| NGValue::String(Arc::from(*text)))
            }
            // Int128 is an explicit gateway scalar profile carried as decimal UA
            // String, because the UA built-in scalar set ends at 64-bit integers.
            NativeStorage::Text { text, .. } if wire == DataType::Int128 => {
                extended = NGValue::Int128(text.parse().map_err(|_| DriverError::ValidationError(
                    "OPC UA Int128 profile requires an exact decimal String".into(),
                ))?);
                &extended
            }
            NativeStorage::Binary { bytes, owned } if wire == DataType::Binary => {
                owned.get_or_init(|| NGValue::Binary(Bytes::copy_from_slice(bytes)))
            }
            _ => return Err(DriverError::ValidationError("Configured OPC UA wire type differs from the native scalar; use an explicit logical datatype mapping".into())),
        };
        ValueCodec::wire_to_logical_value(raw, wire, logical, transform)
    }
}

/// OPC UA sample metadata and control-value adaptation. Binary encoding,
/// sessions and security remain owned by the native client library.
pub struct OpcUaCodec;

impl OpcUaCodec {
    /// Preserve OPC UA source quality and its distinct source/server timestamps.
    pub fn point_sample(
        point_id: i32,
        point_key: Arc<str>,
        value: DriverResult<Option<NGValue>>,
        data: &DataValue,
        received: DateTime<Utc>,
    ) -> PointSample {
        let now = received;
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
                    .map(|dt| Variant::DateTime(Box::new(opcua::types::DateTime::from(dt))))
            }),
        }
    }
}

#[cfg(test)]
#[path = "../tests/unit/value_codec.rs"]
mod tests;
