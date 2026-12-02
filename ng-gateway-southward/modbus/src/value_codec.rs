//! SDK projection after complete native field assembly; exactly one uplink transform.

use crate::layout::Layout;
use ng_gateway_models::value::{data_type::DataType, NGValue};
use ng_gateway_sdk::{
    error::{DriverError, DriverResult},
    southward::codec::ValueCodec,
    transform::Transform,
};
use std::{mem, sync::Arc};

/// Admit the whole register-to-byte temporary plus its string/binary destination.
pub(crate) fn projection_heap_bytes(wire: DataType, words: usize) -> DriverResult<usize> {
    if !matches!(wire, DataType::String | DataType::Binary) {
        return Ok(0);
    }
    words
        .checked_mul(4)
        .and_then(|bytes| bytes.checked_add(4 * mem::size_of::<usize>()))
        .ok_or_else(|| DriverError::CodecError("Modbus projection layout overflow".into()))
}

/// Qualify an entire declared register field before any request is authorized.
pub(crate) fn validate(wire: DataType, quantity: u16) -> DriverResult<()> {
    let exact = match wire {
        DataType::Boolean | DataType::UInt16 | DataType::Int16 => Some(1),
        DataType::Float32 | DataType::UInt32 | DataType::Int32 => Some(2),
        DataType::Float64 | DataType::UInt64 | DataType::Int64 | DataType::Timestamp => Some(4),
        DataType::String | DataType::Binary => None,
        // Modbus has whole 16-bit registers. An 8-bit logical point must explicitly select
        // a 16-bit wire type through Transform rather than silently discard a byte lane.
        DataType::UInt8 | DataType::Int8 => {
            return Err(DriverError::ConfigurationError(
                "Modbus register UInt8/Int8 requires a 16-bit wire dataType and an explicit logical transform".into(),
            ))
        }
        DataType::Int128 => return Err(DriverError::ConfigurationError(
            "Modbus Int128 wire fields are not qualified; explicit 16/32/64-bit wire types may project into Int128".into(),
        )),
    };
    if quantity == 0 || exact.is_some_and(|count| quantity != count) {
        return Err(DriverError::ConfigurationError(format!(
            "Modbus register field requires its exact wire width: {wire:?} quantity={quantity}"
        )));
    }
    Ok(())
}

/// Decode all native words using the complete-field layout, then project once into SDK values.
pub(crate) fn decode(
    words: &[u16],
    wire: DataType,
    logical: DataType,
    layout: Layout,
    transform: &Transform,
) -> DriverResult<NGValue> {
    let quantity = u16::try_from(words.len()).map_err(|_| {
        DriverError::CodecError("Modbus field exceeds native address capacity".into())
    })?;
    validate(wire, quantity)?;
    let layout_error = |error: crate::layout::Error| DriverError::CodecError(error.to_string());
    let raw = match wire {
        DataType::Boolean => NGValue::Boolean(
            u16::from_be_bytes(layout.scalar::<2>(words).map_err(layout_error)?) != 0,
        ),
        DataType::UInt16 => NGValue::UInt16(u16::from_be_bytes(
            layout.scalar::<2>(words).map_err(layout_error)?,
        )),
        DataType::Int16 => NGValue::Int16(i16::from_be_bytes(
            layout.scalar::<2>(words).map_err(layout_error)?,
        )),
        DataType::UInt32 => NGValue::UInt32(u32::from_be_bytes(
            layout.scalar::<4>(words).map_err(layout_error)?,
        )),
        DataType::Int32 => NGValue::Int32(i32::from_be_bytes(
            layout.scalar::<4>(words).map_err(layout_error)?,
        )),
        DataType::UInt64 => NGValue::UInt64(u64::from_be_bytes(
            layout.scalar::<8>(words).map_err(layout_error)?,
        )),
        DataType::Int64 => NGValue::Int64(i64::from_be_bytes(
            layout.scalar::<8>(words).map_err(layout_error)?,
        )),
        DataType::Float32 => {
            let value = f32::from_be_bytes(layout.scalar::<4>(words).map_err(layout_error)?);
            if !value.is_finite() {
                return Err(DriverError::CodecError(
                    "Modbus Float32 field is nonfinite".into(),
                ));
            }
            NGValue::Float32(value)
        }
        DataType::Float64 => {
            let value = f64::from_be_bytes(layout.scalar::<8>(words).map_err(layout_error)?);
            if !value.is_finite() {
                return Err(DriverError::CodecError(
                    "Modbus Float64 field is nonfinite".into(),
                ));
            }
            NGValue::Float64(value)
        }
        DataType::Timestamp => NGValue::Timestamp(i64::from_be_bytes(
            layout.scalar::<8>(words).map_err(layout_error)?,
        )),
        DataType::String => {
            let mut bytes = layout.bytes(words);
            let end = bytes
                .iter()
                .rposition(|&byte| byte != 0)
                .map_or(0, |last| last + 1);
            bytes.truncate(end);
            let text = String::from_utf8(bytes)
                .map_err(|_| DriverError::CodecError("Modbus String field is not UTF-8".into()))?;
            NGValue::String(Arc::from(text))
        }
        DataType::Binary => NGValue::Binary(ng_gateway_models::value::binary::BinaryValue::from(
            layout.bytes(words),
        )),
        DataType::UInt8 | DataType::Int8 | DataType::Int128 => {
            return Err(DriverError::ConfigurationError(
                "unqualified native register width".into(),
            ))
        }
    };
    // Preserve the SDK's exact integer and 2^53 admission rules; low-level coerce helpers
    // alone would bypass those guards when an affine transform is enabled.
    ValueCodec::wire_to_logical_value(&raw, wire, logical, transform)
}

/// Encode the already normalized wire value without applying a second downlink transform.
pub(crate) fn encode(
    value: &NGValue,
    wire: DataType,
    layout: Layout,
    quantity: u16,
) -> DriverResult<Vec<u16>> {
    validate(wire, quantity)?;
    if !value.validate_datatype(wire) {
        return Err(DriverError::ValidationError(
            "Modbus normalized wire value has another data type".into(),
        ));
    }
    let cast = |error: ng_gateway_models::value::NGValueCastError| {
        DriverError::ValidationError(format!(
            "Modbus wire value cannot be cast to {wire:?}: {error}"
        ))
    };
    let encode = |raw: &[u8]| {
        layout
            .encode(raw, quantity)
            .map_err(|error| DriverError::ValidationError(error.to_string()))
    };
    match wire {
        DataType::Boolean => encode(&u16::from(bool::try_from(value).map_err(cast)?).to_be_bytes()),
        DataType::UInt16 => encode(&u16::try_from(value).map_err(cast)?.to_be_bytes()),
        DataType::Int16 => encode(&i16::try_from(value).map_err(cast)?.to_be_bytes()),
        DataType::UInt32 => encode(&u32::try_from(value).map_err(cast)?.to_be_bytes()),
        DataType::Int32 => encode(&i32::try_from(value).map_err(cast)?.to_be_bytes()),
        DataType::UInt64 => encode(&u64::try_from(value).map_err(cast)?.to_be_bytes()),
        DataType::Int64 => encode(&i64::try_from(value).map_err(cast)?.to_be_bytes()),
        DataType::Float32 => {
            let value = f32::try_from(value).map_err(cast)?;
            if !value.is_finite() {
                return Err(DriverError::ValidationError(
                    "Modbus Float32 cannot encode a nonfinite value".into(),
                ));
            }
            encode(&value.to_be_bytes())
        }
        DataType::Float64 => {
            let value = f64::try_from(value).map_err(cast)?;
            if !value.is_finite() {
                return Err(DriverError::ValidationError(
                    "Modbus Float64 cannot encode a nonfinite value".into(),
                ));
            }
            encode(&value.to_be_bytes())
        }
        DataType::Timestamp => match value {
            NGValue::Timestamp(value) => encode(&value.to_be_bytes()),
            _ => Err(DriverError::ValidationError(
                "Modbus Timestamp requires i64 milliseconds".into(),
            )),
        },
        DataType::String => match value {
            NGValue::String(value) => encode(value.as_bytes()),
            _ => Err(DriverError::ValidationError(
                "Modbus String requires a String value".into(),
            )),
        },
        DataType::Binary => match value {
            NGValue::Binary(value) => encode(value),
            _ => Err(DriverError::ValidationError(
                "Modbus Binary requires a Binary value".into(),
            )),
        },
        DataType::UInt8 | DataType::Int8 | DataType::Int128 => Err(
            DriverError::ConfigurationError("unqualified native register width".into()),
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::layout::Order;

    #[test]
    fn exact_integer_precision_and_strict_field_admission() -> DriverResult<()> {
        let layout = Layout {
            byte_order: Order::Big,
            word_order: Order::Little,
        };
        for (value, kind, count) in [
            (NGValue::UInt64(u64::MAX), DataType::UInt64, 4),
            (NGValue::Int64(i64::MIN + 1), DataType::Int64, 4),
            (NGValue::Boolean(true), DataType::Boolean, 1),
        ] {
            let words = encode(&value, kind, layout, count)?;
            assert_eq!(
                decode(&words, kind, kind, layout, &Transform::default())?,
                value
            );
        }
        assert!(decode(
            &[0xffff; 4],
            DataType::UInt64,
            DataType::Float64,
            layout,
            &Transform {
                transform_scale: Some(0.5),
                ..Transform::default()
            }
        )
        .is_err());
        assert!(decode(
            &[0x7f80, 0],
            DataType::Float32,
            DataType::Float32,
            Layout {
                byte_order: Order::Big,
                word_order: Order::Big
            },
            &Transform::default()
        )
        .is_err());
        assert!(validate(DataType::Float32, 3).is_err());
        assert!(validate(DataType::UInt8, 1).is_err());
        assert!(encode(
            &NGValue::String(Arc::from("ABCDE")),
            DataType::String,
            layout,
            2
        )
        .is_err());
        assert!(decode(
            &[0xffff],
            DataType::String,
            DataType::String,
            layout,
            &Transform::default()
        )
        .is_err());
        Ok(())
    }
}
