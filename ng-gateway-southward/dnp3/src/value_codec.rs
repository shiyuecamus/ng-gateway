//! Strict projection of native measurement values; exactly one configured SDK Transform.

use crate::points::PointMeta;
use ng_gateway_models::value::NGValue;
use ng_gateway_sdk::{
    error::{DriverError, DriverResult},
    southward::codec::ValueCodec,
    transform::Transform,
};
use std::sync::Arc;

/// Native normalized measurement, before configured wire/logical projection.
pub(crate) enum Value<'a> {
    /// Original binary state.
    Binary(bool),
    /// Exact counter or double-bit state ordinal.
    Unsigned(u64),
    /// Native normalized analog sample; nonfinite values never become JSON null/zero.
    Analog(f64),
    /// Original octets, borrowed only during the synchronous callback.
    Octets(&'a [u8]),
}
impl Value<'_> {
    /// Variable value backing; scalar and container layouts are charged by their owners.
    pub fn maximum_heap_bytes(&self) -> usize {
        match self {
            // Reserve both reference-count headers as the projection may share the backing.
            Self::Octets(bytes) => bytes.len().saturating_add(4 * std::mem::size_of::<usize>()),
            _ => 0,
        }
    }
    /// Keep native information intact, then apply the canonical exact cast and uplink contract.
    pub fn project(&self, meta: &PointMeta) -> DriverResult<NGValue> {
        let raw = match self {
            Self::Binary(value) => NGValue::Boolean(*value),
            Self::Unsigned(value) => NGValue::UInt64(*value),
            Self::Analog(value) if value.is_finite() => NGValue::Float64(*value),
            Self::Analog(_) => {
                return Err(DriverError::CodecError(
                    "DNP3 analog sample is nonfinite".into(),
                ))
            }
            Self::Octets(bytes) => match meta.wire_data_type() {
                ng_gateway_models::value::data_type::DataType::Binary => {
                    NGValue::Binary(ng_gateway_models::value::binary::BinaryValue::from(*bytes))
                }
                ng_gateway_models::value::data_type::DataType::String => {
                    NGValue::String(Arc::from(std::str::from_utf8(bytes).map_err(|_| {
                        DriverError::CodecError("DNP3 octet string is not UTF-8".into())
                    })?))
                }
                _ => {
                    return Err(DriverError::ConfigurationError(
                        "DNP3 octets require explicit Binary or UTF-8 String".into(),
                    ))
                }
            },
        };
        let wire = ValueCodec::logical_to_wire_value(
            &raw,
            raw.data_type(),
            meta.wire_data_type(),
            &Transform::default(),
        )?;
        ValueCodec::wire_to_logical_value(
            &wire,
            meta.wire_data_type(),
            meta.logical_data_type(),
            &meta.transform,
        )
    }
}
