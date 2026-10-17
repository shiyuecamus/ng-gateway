use bytes::Bytes;
use chrono::{DateTime, NaiveDateTime, NaiveTime, Utc};
use ng_gateway_sdk::{
    error::{DriverError, DriverResult},
    southward::{codec::ValueCodec, types::DataType},
    transform::Transform,
    value::NGValue,
};
use ng_proto_s7::{scalar::ScalarType, value::Value};
use std::sync::Arc;

/// S7 protocol specific codec helpers.
///
/// This module centralizes conversions between S7 typed values and
/// gateway-facing JSON values with optional scaling. Keeping this logic
/// here avoids duplication across drivers and preserves a clean separation
/// of concerns in the driver implementation.
pub struct S7Codec;

impl S7Codec {
    /// Convert an S7 decoded wire value into a strongly-typed `NGValue`.
    ///
    /// # Performance
    /// This is the recommended hot-path conversion API for telemetry/attributes.
    /// It avoids building `serde_json::Value` intermediates.
    #[inline]
    pub fn to_value(value: &Value, logical_dt: DataType, t: &Transform) -> Option<NGValue> {
        match value {
            Value::Bit(b) => ValueCodec::coerce_bool_to_value(*b, logical_dt, t),
            Value::Byte(v) => match logical_dt {
                DataType::Binary => Some(NGValue::Binary(Bytes::copy_from_slice(&[*v]))),
                _ => ValueCodec::coerce_f64_to_value(*v as f64, logical_dt, t),
            },
            Value::Word(v) => ValueCodec::coerce_f64_to_value(*v as f64, logical_dt, t),
            Value::Int(v) => ValueCodec::coerce_f64_to_value(*v as f64, logical_dt, t),
            Value::DWord(v) => ValueCodec::coerce_f64_to_value(*v as f64, logical_dt, t),
            Value::DInt(v) => ValueCodec::coerce_f64_to_value(*v as f64, logical_dt, t),
            Value::Real(v) => ValueCodec::coerce_f64_to_value(*v as f64, logical_dt, t),
            Value::Counter(v) => ValueCodec::coerce_f64_to_value(*v as f64, logical_dt, t),
            Value::Char(c) => match logical_dt {
                DataType::String => Some(NGValue::String(Arc::<str>::from(c.to_string()))),
                DataType::Boolean => Some(NGValue::Boolean(*c != '\0')),
                DataType::Binary => Some(NGValue::Binary(Bytes::copy_from_slice(&[(*c as u32)
                    .min(0xFF)
                    as u8]))),
                _ => ValueCodec::coerce_f64_to_value(((*c as u32).min(0xFF)) as f64, logical_dt, t),
            },
            Value::String(s) | Value::WString(s) => match logical_dt {
                DataType::String => Some(NGValue::String(Arc::<str>::from(s.as_str()))),
                DataType::Timestamp => chrono::DateTime::parse_from_rfc3339(s.as_str())
                    .ok()
                    .map(|dt| NGValue::Timestamp(dt.timestamp_millis())),
                _ => s
                    .trim()
                    .parse::<f64>()
                    .ok()
                    .and_then(|n| ValueCodec::coerce_f64_to_value(n, logical_dt, t)),
            },
            Value::Date(d) => match logical_dt {
                DataType::Timestamp => ValueCodec::date_to_epoch_ms(*d).map(NGValue::Timestamp),
                DataType::String => Some(NGValue::String(Arc::<str>::from(d.to_string()))),
                _ => None,
            },
            Value::DateTime(ndt) | Value::DateTimeLong(ndt) => match logical_dt {
                DataType::Timestamp => {
                    Some(NGValue::Timestamp(ValueCodec::datetime_to_epoch_ms(*ndt)))
                }
                DataType::UInt64 => {
                    let ms = ValueCodec::datetime_to_epoch_ms(*ndt);
                    if ms >= 0 {
                        Some(NGValue::UInt64(ms as u64))
                    } else {
                        None
                    }
                }
                DataType::Int64 => Some(NGValue::Int64(ValueCodec::datetime_to_epoch_ms(*ndt))),
                DataType::String => Some(NGValue::String(Arc::<str>::from(ndt.to_string()))),
                _ => {
                    let ms = ValueCodec::datetime_to_epoch_ms(*ndt);
                    ValueCodec::coerce_f64_to_value(ms as f64, logical_dt, t)
                }
            },
            Value::TimeOfDay(tod) => match logical_dt {
                DataType::Timestamp => Some(NGValue::Timestamp(
                    ValueCodec::time_of_day_to_ms(*tod) as i64,
                )),
                DataType::String => Some(NGValue::String(Arc::<str>::from(
                    tod.format("%H:%M:%S").to_string(),
                ))),
                _ => {
                    let ms = ValueCodec::time_of_day_to_ms(*tod) as f64;
                    ValueCodec::coerce_f64_to_value(ms, logical_dt, t)
                }
            },
            Value::Time(dur) | Value::S5Time(dur) | Value::Timer(dur) => match logical_dt {
                DataType::Timestamp => Some(NGValue::Timestamp(ValueCodec::duration_to_ms(*dur))),
                DataType::String => Some(NGValue::String(Arc::<str>::from(format!(
                    "{}ms",
                    ValueCodec::duration_to_ms(*dur)
                )))),
                _ => {
                    let ms = ValueCodec::duration_to_ms(*dur) as f64;
                    ValueCodec::coerce_f64_to_value(ms, logical_dt, t)
                }
            },
        }
    }

    /// Convert a strongly-typed `NGValue` into an S7 typed value according to `ScalarType`.
    ///
    /// # Best practice
    /// `Driver::write_point` receives `NGValue` and should avoid round-tripping through
    /// `serde_json::Value` on the hot path. This API keeps `execute_action` flexible (JSON object
    /// parameters) while letting `write_point` stay strongly-typed.
    #[inline]
    pub fn from_value(v: &NGValue, ts: ScalarType) -> DriverResult<Value> {
        if !matches!(
            ts,
            ScalarType::Bit
                | ScalarType::Char
                | ScalarType::String
                | ScalarType::WString
                | ScalarType::Real
        ) {
            Self::require_integral(v)?;
        }

        match ts {
            ScalarType::Bit => {
                let bit = match v {
                    NGValue::Boolean(value) => *value,
                    NGValue::String(value) if value.eq_ignore_ascii_case("true") => true,
                    NGValue::String(value) if value.eq_ignore_ascii_case("false") => false,
                    _ => {
                        let value = f64::try_from(v).map_err(|_| {
                            DriverError::CodecError("BIT requires boolean or exactly 0/1".into())
                        })?;
                        if value != 0.0 && value != 1.0 {
                            return Err(DriverError::CodecError("BIT requires exactly 0/1".into()));
                        }
                        value == 1.0
                    }
                };
                Ok(Value::Bit(bit))
            }
            ScalarType::Char => match v {
                NGValue::String(value) => {
                    let mut chars = value.chars();
                    let character = chars.next().ok_or_else(|| {
                        DriverError::CodecError("CHAR requires one Latin-1 character".into())
                    })?;
                    if chars.next().is_some() || u32::from(character) > 255 {
                        return Err(DriverError::CodecError(
                            "CHAR requires one Latin-1 character".into(),
                        ));
                    }
                    Ok(Value::Char(character))
                }
                _ => {
                    Self::require_integral(v)?;
                    let code = u8::try_from(v).map_err(|_| {
                        DriverError::CodecError("CHAR requires an exact byte code".into())
                    })?;
                    Ok(Value::Char(char::from(code)))
                }
            },
            ScalarType::Byte => Ok(u8::try_from(v)
                .map(Value::Byte)
                .map_err(|_| DriverError::CodecError("Expected numeric for u8".to_string()))?),
            ScalarType::Word => Ok(u16::try_from(v)
                .map(Value::Word)
                .map_err(|_| DriverError::CodecError("Expected numeric for u16".to_string()))?),
            ScalarType::Int => Ok(i16::try_from(v)
                .map(Value::Int)
                .map_err(|_| DriverError::CodecError("Expected numeric for i16".to_string()))?),
            ScalarType::DWord => Ok(u32::try_from(v)
                .map(Value::DWord)
                .map_err(|_| DriverError::CodecError("Expected numeric for u32".to_string()))?),
            ScalarType::DInt => Ok(i32::try_from(v)
                .map(Value::DInt)
                .map_err(|_| DriverError::CodecError("Expected numeric for i32".to_string()))?),
            ScalarType::Real => Ok(f32::try_from(v)
                .map(Value::Real)
                .map_err(|_| DriverError::CodecError("Expected numeric for f32".to_string()))?),
            ScalarType::String => Ok(String::try_from(v).map(Value::String).map_err(|_| {
                DriverError::CodecError("Expected string for S7 String".to_string())
            })?),
            ScalarType::WString => Ok(String::try_from(v).map(Value::WString).map_err(|_| {
                DriverError::CodecError("Expected string for S7 WString".to_string())
            })?),
            ScalarType::Date => {
                // Treat any numeric-like value as unix milliseconds (same semantic as NGValue::Timestamp).
                let ms = i64::try_from(v).map_err(|_| {
                    DriverError::CodecError("Expected timestamp(ms) for S7 Date".to_string())
                })?;
                if ms.rem_euclid(86_400_000) != 0 {
                    return Err(DriverError::CodecError(
                        "DATE requires exact UTC midnight".into(),
                    ));
                }
                let dt = DateTime::<Utc>::from_timestamp_millis(ms)
                    .ok_or(DriverError::CodecError("Invalid timestamp".to_string()))?;
                Ok(Value::Date(dt.naive_utc().date()))
            }
            ScalarType::DateTime | ScalarType::DateTimeLong => {
                // Treat any numeric-like value as unix milliseconds (same semantic as NGValue::Timestamp).
                let ms = i64::try_from(v).map_err(|_| {
                    DriverError::CodecError("Expected timestamp(ms) for S7 DateTime".to_string())
                })?;
                let dt = DateTime::<Utc>::from_timestamp_millis(ms)
                    .ok_or(DriverError::CodecError("Invalid timestamp".to_string()))?;
                let ndt: NaiveDateTime = dt.naive_utc();
                if matches!(ts, ScalarType::DateTime) {
                    Ok(Value::DateTime(ndt))
                } else {
                    Ok(Value::DateTimeLong(ndt))
                }
            }
            ScalarType::TimeOfDay => {
                let total_ms = u32::try_from(v).map_err(|_| {
                    DriverError::CodecError("TOD requires exact milliseconds since midnight".into())
                })?;
                let time = NaiveTime::from_num_seconds_from_midnight_opt(
                    total_ms / 1000,
                    total_ms % 1000 * 1_000_000,
                )
                .ok_or_else(|| DriverError::CodecError("TOD outside one day".into()))?;
                Ok(Value::TimeOfDay(time))
            }
            ScalarType::Time | ScalarType::S5Time | ScalarType::Timer => {
                let millis = i32::try_from(v).map_err(|_| {
                    DriverError::CodecError(
                        "native duration requires exact signed milliseconds".into(),
                    )
                })?;
                let duration = chrono::Duration::milliseconds(i64::from(millis));
                match ts {
                    ScalarType::Time => Ok(Value::Time(duration)),
                    ScalarType::S5Time => Ok(Value::S5Time(duration)),
                    ScalarType::Timer => Ok(Value::Timer(duration)),
                    _ => Err(DriverError::CodecError(
                        "unsupported duration format".into(),
                    )),
                }
            }
            ScalarType::Counter => Ok(i32::try_from(v).map(Value::Counter).map_err(|_| {
                DriverError::CodecError("Expected numeric for COUNTER".to_string())
            })?),
            ScalarType::IECTimer | ScalarType::IECEvent | ScalarType::HSCounter => Err(
                DriverError::CodecError("Unsupported transport size for write".to_string()),
            ),
        }
    }
    /// Core owns operator transformations; this boundary must reject fractional
    /// integers rather than inherit the SDK's general-purpose rounding conversions.
    fn require_integral(value: &NGValue) -> DriverResult<()> {
        let numeric = match value {
            NGValue::Float32(value) => Some(f64::from(*value)),
            NGValue::Float64(value) => Some(*value),
            NGValue::String(value) => {
                let value = value.trim();
                let unsigned = value.trim_start_matches(['+', '-']);
                if value.parse::<i128>().is_err()
                    && value.parse::<u128>().is_err()
                    && !unsigned.starts_with("0x")
                    && !unsigned.starts_with("0X")
                {
                    return Err(DriverError::CodecError(
                        "native integer string requires whole integer syntax".into(),
                    ));
                }
                None
            }
            _ => None,
        };
        if numeric.is_some_and(|value| !value.is_finite() || value.fract() != 0.0) {
            return Err(DriverError::CodecError(
                "native integer is fractional or non-finite".into(),
            ));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bytes::BytesMut;

    #[test]
    fn native_control_does_not_inherit_general_integer_rounding_or_boolean_truthiness() {
        for kind in [
            ScalarType::Byte,
            ScalarType::Word,
            ScalarType::Int,
            ScalarType::DWord,
            ScalarType::DInt,
            ScalarType::Char,
            ScalarType::Time,
            ScalarType::TimeOfDay,
            ScalarType::S5Time,
            ScalarType::Counter,
        ] {
            assert!(
                S7Codec::from_value(&NGValue::Float64(1.5), kind).is_err(),
                "fractional {kind:?}"
            );
            assert!(
                S7Codec::from_value(&NGValue::Float64(f64::NAN), kind).is_err(),
                "non-finite {kind:?}"
            );
        }
        assert!(S7Codec::from_value(&NGValue::Float64(2.0), ScalarType::Bit).is_err());
        assert!(S7Codec::from_value(
            &NGValue::String("1.0000000000000000001".into()),
            ScalarType::Word
        )
        .is_err());
        assert!(S7Codec::from_value(&NGValue::String("ab".into()), ScalarType::Char).is_err());
        assert!(S7Codec::from_value(&NGValue::Int32(-1), ScalarType::Char).is_err());
        assert!(S7Codec::from_value(&NGValue::UInt32(86_400_000), ScalarType::TimeOfDay).is_err());
        assert!(S7Codec::from_value(&NGValue::Timestamp(1), ScalarType::Date).is_err());
    }

    #[test]
    fn exact_signed_time_latin1_and_integer_inputs_keep_their_original_units() -> DriverResult<()> {
        let values = [
            (NGValue::Float64(42.0), ScalarType::Word, vec![0, 42]),
            (
                NGValue::Int32(-1000),
                ScalarType::Time,
                vec![0xff, 0xff, 0xfc, 0x18],
            ),
            (NGValue::String("é".into()), ScalarType::Char, vec![0xe9]),
            (NGValue::Boolean(true), ScalarType::Bit, vec![1]),
        ];
        for (input, kind, expected) in values {
            let value = S7Codec::from_value(&input, kind)?;
            let mut output = BytesMut::new();
            value
                .encode(&mut output)
                .map_err(|error| DriverError::CodecError(error.to_string()))?;
            assert_eq!(output.as_ref(), expected);
        }
        Ok(())
    }
}
