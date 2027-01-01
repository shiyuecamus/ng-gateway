//! Explicit BCD width/sign/scale projection; Core alone owns the control inverse transform.

use crate::types::{Dl645Parameter, Dl645Point};
use bytes::Bytes;
use ng_gateway_models::value::{binary::BinaryValue, data_type::DataType, NGValue};
use ng_gateway_sdk::{
    error::{DriverError, DriverResult},
    southward::{codec::ValueCodec, RuntimeParameter, RuntimePoint},
    transform::Transform,
};
use ng_proto_dlt645::bcd::Number;
use std::{alloc::Layout, mem, str as std_str, sync::Arc};

/// Typed native-value projection without duplicate DI parsing or implicit numeric quantization.
pub struct Dl645ValueCodec;
impl Dl645ValueCodec {
    /// Admit native string/binary backing and any bounded normalization before decoding.
    pub fn projection_heap_bytes(point: &Dl645Point, payload_bytes: usize) -> DriverResult<usize> {
        match point.wire_data_type() {
            DataType::String => Layout::new::<[usize; 2]>()
                .extend(
                    Layout::array::<u8>(payload_bytes)
                        .map_err(|_| invalid("String layout overflow"))?,
                )
                .map(|(layout, _)| layout.pad_to_align().size())
                .map_err(|_| invalid("String Arc layout overflow")),
            DataType::Binary => payload_bytes
                .checked_mul(2)
                .and_then(|bytes| bytes.checked_add(4 * mem::size_of::<usize>()))
                .ok_or_else(|| invalid("binary projection layout overflow")),
            _ => Ok(0),
        }
    }

    /// Project only a completely correlated original logical read's value bytes.
    pub fn decode_point_value(point: &Dl645Point, payload: &[u8]) -> DriverResult<NGValue> {
        if payload.is_empty() {
            return Err(invalid("empty value payload"));
        }
        let wire = point.wire_data_type();
        let value = match wire {
            DataType::Boolean => match payload {
                [0] => NGValue::Boolean(false),
                [1] => NGValue::Boolean(true),
                _ => return Err(invalid("Boolean requires one exact 00/01 octet")),
            },
            DataType::String => {
                let length = payload
                    .iter()
                    .rposition(|byte| *byte != 0)
                    .map_or(0, |index| index + 1);
                let text = std_str::from_utf8(&payload[..length])
                    .map_err(|_| invalid("String requires valid UTF-8"))?;
                NGValue::String(Arc::from(text))
            }
            DataType::Binary => NGValue::Binary(BinaryValue::from(payload)),
            DataType::Timestamp => {
                return Err(invalid("Timestamp has no admitted native calendar mapping"))
            }
            _ => {
                let format = point
                    .bcd
                    .as_ref()
                    .ok_or_else(|| invalid("numeric point requires an explicit BCD format"))?;
                if payload.len() != usize::from(format.width) {
                    return Err(invalid("BCD value differs from declared native width"));
                }
                let number = Number::decode(payload, format.signed)
                    .map_err(|error| invalid(&error.to_string()))?;
                let scale = scale(format.decimals)?;
                if matches!(wire, DataType::Float32 | DataType::Float64) {
                    let value = number.magnitude as f64 / scale as f64
                        * if number.negative { -1.0 } else { 1.0 };
                    let projected = if wire == DataType::Float32 {
                        NGValue::Float32(value as f32)
                    } else {
                        NGValue::Float64(value)
                    };
                    // The exact same inverse, including adjacent native mantissas,
                    // protects both control writes and CompleteRead observations.
                    let recovered = floating_number(
                        f64::try_from(&projected)
                            .map_err(|_| invalid("BCD projection is not finite"))?,
                        format.decimals,
                        wire == DataType::Float32,
                    )?;
                    if recovered != number {
                        return Err(invalid(
                            "BCD value is not uniquely recoverable at the declared precision",
                        ));
                    }
                    projected
                } else {
                    if number.magnitude % scale != 0 {
                        return Err(invalid("fractional BCD cannot be decoded as an integer"));
                    }
                    let magnitude = number.magnitude / scale;
                    let identity = Transform::default();
                    let value = if number.negative {
                        let signed = i64::try_from(magnitude)
                            .map_err(|_| invalid("signed BCD out of range"))?;
                        ValueCodec::project_scalar(&NGValue::Int64(-signed), wire, &identity)
                    } else {
                        ValueCodec::project_scalar(&NGValue::UInt64(magnitude), wire, &identity)
                    };
                    value.ok_or_else(|| invalid("BCD integer exceeds declared gateway type"))?
                }
            }
        };
        ValueCodec::wire_to_logical_value(&value, wire, point.logical_data_type(), &point.transform)
    }
    /// Encode already transformed wire values into the exact declared native field.
    pub fn encode_parameter_value(
        parameter: &Dl645Parameter,
        value: &NGValue,
    ) -> DriverResult<Bytes> {
        if !value.validate_datatype(parameter.wire_data_type()) {
            return Err(invalid("control value differs from prepared wire type"));
        }
        let format = || {
            parameter
                .bcd
                .as_ref()
                .ok_or_else(|| invalid("numeric write requires explicit BCD format"))
        };
        let number = match value {
            NGValue::Boolean(value) => return Ok(Bytes::from(vec![u8::from(*value)])),
            NGValue::String(value) => return Ok(Bytes::copy_from_slice(value.as_bytes())),
            NGValue::Binary(value) => return Ok(Bytes::from(value)),
            NGValue::Timestamp(_) => {
                return Err(invalid("Timestamp has no admitted native calendar mapping"))
            }
            NGValue::Float32(value) => {
                floating_number(f64::from(*value), format()?.decimals, true)?
            }
            NGValue::Float64(value) => floating_number(*value, format()?.decimals, false)?,
            _ => {
                let (magnitude, negative) = match value {
                    NGValue::Int8(value) => (u64::from(value.unsigned_abs()), *value < 0),
                    NGValue::Int16(value) => (u64::from(value.unsigned_abs()), *value < 0),
                    NGValue::Int32(value) => (u64::from(value.unsigned_abs()), *value < 0),
                    NGValue::Int64(value) => (value.unsigned_abs(), *value < 0),
                    NGValue::Int128(value) => (
                        u64::try_from(value.unsigned_abs())
                            .map_err(|_| invalid("BCD Int128 magnitude exceeds native width"))?,
                        *value < 0,
                    ),
                    NGValue::UInt8(value) => (u64::from(*value), false),
                    NGValue::UInt16(value) => (u64::from(*value), false),
                    NGValue::UInt32(value) => (u64::from(*value), false),
                    NGValue::UInt64(value) => (*value, false),
                    _ => return Err(invalid("unsupported native numeric value")),
                };
                let magnitude = magnitude
                    .checked_mul(scale(format()?.decimals)?)
                    .ok_or_else(|| invalid("BCD scaled magnitude overflow"))?;
                Number {
                    magnitude,
                    negative,
                }
            }
        };
        let format = format()?;
        number
            .encode(usize::from(format.width), format.signed)
            .map_err(|error| invalid(&error.to_string()))
    }
}
fn scale(decimals: u8) -> DriverResult<u64> {
    if decimals > 16 {
        return Err(invalid("BCD decimals must be 0..=16"));
    }
    Ok(10u64.pow(u32::from(decimals)))
}
fn floating_number(value: f64, decimals: u8, float32: bool) -> DriverResult<Number> {
    let scale = scale(decimals)? as f64;
    let scaled = value.abs() * scale;
    if !value.is_finite() || !scaled.is_finite() || scaled > 9_007_199_254_740_991.0 {
        return Err(invalid("nonfinite or ambiguous floating BCD mantissa"));
    }
    let magnitude = scaled.round() as u64;
    let matches = |candidate: u64| {
        let reconstructed = candidate as f64 / scale;
        if float32 {
            reconstructed as f32 == value.abs() as f32
        } else {
            reconstructed == value.abs()
        }
    };
    if !matches(magnitude)
        || magnitude.checked_sub(1).is_some_and(matches)
        || matches(magnitude + 1)
    {
        return Err(invalid(
            "value requires undeclared BCD quantization or an ambiguous mantissa",
        ));
    }
    Ok(Number {
        magnitude,
        negative: value.is_sign_negative(),
    })
}
fn invalid(reason: &str) -> DriverError {
    DriverError::ValidationError(format!("DL/T645 native value: {reason}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::{BcdFormat, Dl645FunctionCode};
    use ng_gateway_sdk::southward::types::{AccessMode, DataPointType};

    fn parameter(data_type: DataType) -> Dl645Parameter {
        Dl645Parameter {
            name: "Native value".into(),
            key: "native-value".into(),
            data_type,
            required: true,
            default_value: None,
            max_value: None,
            min_value: None,
            transform: Transform::default(),
            bcd: Some(BcdFormat::new(4, 2, false, "1".into()).expect("valid test BCD field")),
            function_code: Dl645FunctionCode::WriteData,
            di: Some(1),
        }
    }

    #[test]
    fn numeric_write_has_no_implicit_decimal_position() -> DriverResult<()> {
        let mut field = parameter(DataType::UInt16);
        let value = NGValue::UInt16(12);
        field.bcd = None;
        assert!(Dl645ValueCodec::encode_parameter_value(&field, &value).is_err());
        for (decimals, expected) in [(0, [0x12, 0, 0, 0]), (3, [0, 0x20, 0x01, 0])] {
            field.bcd = Some(BcdFormat::new(4, decimals, false, "1".into())?);
            assert_eq!(
                Dl645ValueCodec::encode_parameter_value(&field, &value)?.as_ref(),
                expected
            );
        }
        Ok(())
    }

    #[test]
    fn bcd_write_rejects_nonfinite_and_undeclared_quantization() {
        let parameter = parameter(DataType::Float64);
        for value in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY, 1.234] {
            assert!(
                Dl645ValueCodec::encode_parameter_value(&parameter, &NGValue::Float64(value))
                    .is_err(),
                "invalid BCD write {value}"
            );
        }
    }

    #[test]
    fn exact_width_and_unique_declared_float_precision_survive_native_projection(
    ) -> DriverResult<()> {
        let parameter = parameter(DataType::Float64);
        assert_eq!(
            Dl645ValueCodec::encode_parameter_value(&parameter, &NGValue::Float64(0.29))?.as_ref(),
            [0x29, 0, 0, 0]
        );
        let mut float32 = parameter.clone();
        float32.data_type = DataType::Float32;
        assert_eq!(
            Dl645ValueCodec::encode_parameter_value(&float32, &NGValue::Float32(0.29))?.as_ref(),
            [0x29, 0, 0, 0]
        );
        assert!(
            Dl645ValueCodec::encode_parameter_value(&float32, &NGValue::Float32(12_000_000.0))
                .is_err()
        );
        let mut missing = parameter;
        missing.bcd = None;
        assert!(Dl645ValueCodec::encode_parameter_value(&missing, &NGValue::Float64(1.0)).is_err());
        Ok(())
    }

    #[test]
    fn bcd_read_cannot_merge_adjacent_mantissas_into_one_feedback_value() -> DriverResult<()> {
        let mut point = Dl645Point {
            id: 1,
            device_id: 1,
            name: "Pressure".into(),
            key: "pressure".into(),
            r#type: DataPointType::Telemetry,
            data_type: DataType::Float32,
            access_mode: AccessMode::Read,
            unit: None,
            min_value: None,
            max_value: None,
            transform: Transform::default(),
            di: 1,
            bcd: Some(BcdFormat::new(4, 0, false, "1".into())?),
        };
        for first in [0x16, 0x17] {
            let bytes = [first, 0x72, 0x77, 0x16];
            assert!(Dl645ValueCodec::decode_point_value(&point, &bytes).is_err());
        }
        assert_eq!(
            Dl645ValueCodec::decode_point_value(&point, &[0x15, 0x72, 0x77, 0x16])?,
            NGValue::Float32(16_777_215.0)
        );
        point.data_type = DataType::Float64;
        assert_eq!(
            Dl645ValueCodec::decode_point_value(&point, &[0x17, 0x72, 0x77, 0x16])?,
            NGValue::Float64(16_777_217.0)
        );
        point.data_type = DataType::Float32;
        point.bcd = Some(BcdFormat::new(4, 2, false, "1".into())?);
        assert_eq!(
            Dl645ValueCodec::decode_point_value(&point, &[0x29, 0, 0, 0])?,
            NGValue::Float32(0.29)
        );
        Ok(())
    }

    #[test]
    fn sixteen_bcd_digits_preserve_exact_u64_in_both_directions() -> DriverResult<()> {
        let mut parameter = parameter(DataType::UInt64);
        parameter.bcd = Some(BcdFormat::new(8, 0, false, "1".into())?);
        let value = NGValue::UInt64(9_999_999_999_999_999);
        let bytes = Dl645ValueCodec::encode_parameter_value(&parameter, &value)?;
        assert_eq!(bytes.as_ref(), [0x99; 8]);
        let point = Dl645Point {
            id: 1,
            device_id: 1,
            name: "Exact BCD".into(),
            key: "exact-bcd".into(),
            r#type: DataPointType::Telemetry,
            data_type: DataType::UInt64,
            access_mode: AccessMode::Read,
            unit: None,
            min_value: None,
            max_value: None,
            transform: Transform::default(),
            di: 1,
            bcd: Some(BcdFormat::new(8, 0, false, "1".into()).expect("valid test BCD field")),
        };
        assert_eq!(Dl645ValueCodec::decode_point_value(&point, &bytes)?, value);
        Ok(())
    }
}
