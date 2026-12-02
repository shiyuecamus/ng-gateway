use chrono::{DateTime, NaiveDateTime, NaiveTime, Utc};
use ng_gateway_models::value::{data_type::DataType, text::BoundedText, NGValue};
use ng_gateway_sdk::{
    error::{DriverError, DriverResult},
    southward::codec::ValueCodec,
    transform::Transform,
};
use ng_proto_s7::{scalar::ScalarType, value::Value};
use std::{alloc::Layout, fmt::Write, mem, sync::Arc};

/// Allocation-free logical material, ready for an admitted host output factory.
pub struct PreparedValue<'a>(PreparedKind<'a>);

/// Variable text borrows native input or the caller's reusable stack buffer.
enum PreparedKind<'a> {
    /// Allocation-free logical scalar.
    Scalar(NGValue),
    /// Native or stack-rendered UTF-8, copied only after admission.
    Text(&'a str),
    /// Exact one-byte logical binary profile.
    Byte(u8),
    /// Existing S7 numeric logical binary profile uses big-endian f64 bytes.
    DoubleBytes([u8; 8]),
}

impl PreparedValue<'_> {
    /// Simultaneous destination layouts; no String or binary owner exists before admission.
    pub fn heap_bytes(&self) -> DriverResult<usize> {
        match &self.0 {
            PreparedKind::Scalar(_) => Ok(0),
            PreparedKind::Text(text) => Layout::new::<[usize; 2]>()
                .extend(
                    Layout::array::<u8>(text.len())
                        .map_err(|_| DriverError::CodecError("S7 text layout overflow".into()))?,
                )
                .map(|(layout, _)| layout.pad_to_align().size())
                .map_err(|_| DriverError::CodecError("S7 text Arc layout overflow".into())),
            PreparedKind::Byte(_) => Ok(2 + 4 * mem::size_of::<usize>()),
            PreparedKind::DoubleBytes(_) => Ok(16 + 4 * mem::size_of::<usize>()),
        }
    }
}

impl From<PreparedValue<'_>> for NGValue {
    fn from(value: PreparedValue<'_>) -> Self {
        match value.0 {
            PreparedKind::Scalar(value) => value,
            PreparedKind::Text(text) => Self::String(Arc::from(text)),
            PreparedKind::Byte(value) => {
                Self::Binary(ng_gateway_models::value::binary::BinaryValue::from(&[
                    value,
                ]))
            }
            PreparedKind::DoubleBytes(value) => {
                Self::Binary(ng_gateway_models::value::binary::BinaryValue::from(&value))
            }
        }
    }
}

/// S7 protocol specific codec helpers.
///
/// This module centralizes conversions between S7 typed values and
/// gateway-facing JSON values with optional scaling. Keeping this logic
/// here avoids duplication across drivers and preserves a clean separation
/// of concerns in the driver implementation.
pub struct S7Codec;

impl S7Codec {
    /// Sign, fixed decimal prefix, binary64 subnormal decimal zeros and round-trip digits.
    /// This also covers expanded chrono years, fractional clocks and i64 millisecond durations.
    pub const MAX_TEXT_BYTES: usize = 1 + 2 + 324 + (f64::DIGITS as usize + 2);

    /// Prepare text/binary without heap allocation and preserve the existing target-type
    /// transform policy. The SDK applies numeric transforms only to numeric target types.
    pub fn prepare<'a>(
        value: &'a Value,
        logical_dt: DataType,
        transform: &Transform,
        text: &'a mut BoundedText<{ Self::MAX_TEXT_BYTES }>,
    ) -> Option<PreparedValue<'a>> {
        if logical_dt == DataType::String {
            text.clear();
            match value {
                Value::Bit(value) => {
                    return Some(PreparedValue(PreparedKind::Text(if *value {
                        "true"
                    } else {
                        "false"
                    })))
                }
                Value::String(value) | Value::WString(value) => {
                    return Some(PreparedValue(PreparedKind::Text(value)))
                }
                Value::Char(value) => write!(text, "{value}").ok()?,
                Value::Date(value) => write!(text, "{value}").ok()?,
                Value::DateTime(value) | Value::DateTimeLong(value) => {
                    write!(text, "{value}").ok()?
                }
                Value::TimeOfDay(value) => write!(text, "{value}").ok()?,
                Value::Time(value) | Value::S5Time(value) | Value::Timer(value) => {
                    write!(text, "{}ms", value.num_milliseconds()).ok()?
                }
                _ => {
                    let NGValue::Float64(value) =
                        Self::scalar(value, DataType::Float64, &Transform::default())?
                    else {
                        return None;
                    };
                    write!(text, "{value}").ok()?;
                }
            }
            return Some(PreparedValue(PreparedKind::Text(
                <&str>::try_from(&*text).ok()?,
            )));
        }
        if logical_dt == DataType::Binary {
            let material = match value {
                Value::Bit(value) => PreparedKind::Byte(u8::from(*value)),
                Value::Byte(value) => PreparedKind::Byte(*value),
                Value::Char(value) => PreparedKind::Byte((*value as u32).min(0xff) as u8),
                Value::Date(_) => return None,
                _ => {
                    let NGValue::Float64(value) =
                        Self::scalar(value, DataType::Float64, &Transform::default())?
                    else {
                        return None;
                    };
                    PreparedKind::DoubleBytes(value.to_be_bytes())
                }
            };
            return Some(PreparedValue(material));
        }
        Self::scalar(value, logical_dt, transform)
            .map(|value| PreparedValue(PreparedKind::Scalar(value)))
    }

    /// Prepare a fixed-size logical scalar without allocating a variable representation.
    fn scalar(value: &Value, logical_dt: DataType, t: &Transform) -> Option<NGValue> {
        match value {
            Value::Bit(b) => ValueCodec::coerce_bool_to_value(*b, logical_dt, t),
            Value::Byte(v) => ValueCodec::coerce_f64_to_value(*v as f64, logical_dt, t),
            Value::Word(v) => ValueCodec::coerce_f64_to_value(*v as f64, logical_dt, t),
            Value::Int(v) => ValueCodec::coerce_f64_to_value(*v as f64, logical_dt, t),
            Value::DWord(v) => ValueCodec::coerce_f64_to_value(*v as f64, logical_dt, t),
            Value::DInt(v) => ValueCodec::coerce_f64_to_value(*v as f64, logical_dt, t),
            Value::Real(v) => ValueCodec::coerce_f64_to_value(*v as f64, logical_dt, t),
            Value::Counter(v) => ValueCodec::coerce_f64_to_value(*v as f64, logical_dt, t),
            Value::Char(c) => match logical_dt {
                DataType::Boolean => Some(NGValue::Boolean(*c != '\0')),
                _ => ValueCodec::coerce_f64_to_value(((*c as u32).min(0xFF)) as f64, logical_dt, t),
            },
            Value::String(s) | Value::WString(s) => match logical_dt {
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
                _ => {
                    let ms = ValueCodec::datetime_to_epoch_ms(*ndt);
                    ValueCodec::coerce_f64_to_value(ms as f64, logical_dt, t)
                }
            },
            Value::TimeOfDay(tod) => match logical_dt {
                DataType::Timestamp => Some(NGValue::Timestamp(
                    ValueCodec::time_of_day_to_ms(*tod) as i64,
                )),
                _ => {
                    let ms = ValueCodec::time_of_day_to_ms(*tod) as f64;
                    ValueCodec::coerce_f64_to_value(ms, logical_dt, t)
                }
            },
            Value::Time(dur) | Value::S5Time(dur) | Value::Timer(dur) => match logical_dt {
                DataType::Timestamp => Some(NGValue::Timestamp(dur.num_milliseconds())),
                _ => {
                    let ms = dur.num_milliseconds() as f64;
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
    fn prepared_variable_profiles_preserve_target_transform_policy_and_calendar_text(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let mut text = BoundedText::default();
        let transform = Transform {
            transform_scale: Some(5.0),
            transform_offset: Some(1.0),
            ..Transform::default()
        };
        let input = Value::Real(0.5);
        let prepared = S7Codec::prepare(&input, DataType::String, &transform, &mut text)
            .ok_or("text preparation failed")?;
        assert!(prepared.heap_bytes()? > 0);
        assert_eq!(NGValue::from(prepared), NGValue::String(Arc::from("0.5")));
        let prepared = S7Codec::prepare(&input, DataType::Binary, &transform, &mut text)
            .ok_or("binary preparation failed")?;
        assert_eq!(
            NGValue::from(prepared),
            NGValue::Binary(ng_gateway_models::value::binary::BinaryValue::from(
                &0.5_f64.to_be_bytes()
            ))
        );
        let prepared = S7Codec::prepare(&input, DataType::Float64, &transform, &mut text)
            .ok_or("numeric preparation failed")?;
        assert_eq!(prepared.heap_bytes()?, 0);
        assert_eq!(NGValue::from(prepared), NGValue::Float64(3.5));
        let calendar = chrono::NaiveDate::from_ymd_opt(2026, 1, 8)
            .and_then(|date| date.and_hms_nano_opt(6, 30, 15, 123_000_000))
            .ok_or("invalid test calendar")?;
        let native = Value::DateTime(calendar);
        let prepared = S7Codec::prepare(&native, DataType::String, &transform, &mut text)
            .ok_or("calendar preparation failed")?;
        assert_eq!(
            NGValue::from(prepared),
            NGValue::String(Arc::from("2026-01-08 06:30:15.123"))
        );
        Ok(())
    }

    #[test]
    fn prepared_utf8_and_extreme_real_text_stay_in_the_fixed_buffer(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let mut text = BoundedText::default();
        for (native, expected) in [
            (Value::String("设备".into()), "设备".to_owned()),
            (Value::Bit(true), "true".to_owned()),
            (
                Value::Real(f32::from_bits(1)),
                f64::from(f32::from_bits(1)).to_string(),
            ),
            (Value::Real(f32::MAX), f64::from(f32::MAX).to_string()),
        ] {
            let prepared =
                S7Codec::prepare(&native, DataType::String, &Transform::default(), &mut text)
                    .ok_or("variable text preparation failed")?;
            assert_eq!(
                NGValue::from(prepared),
                NGValue::String(Arc::from(expected))
            );
        }
        Ok(())
    }

    /// Reused bounded preparation must retain decoded clock precision and leap seconds.
    #[test]
    fn prepared_time_of_day_preserves_fractional_whole_and_leap_second_text(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let mut text = BoundedText::default();
        for (hour, minute, second, nanos, expected) in [
            (12, 34, 56, 789_000_000, "12:34:56.789"),
            (0, 0, 0, 1_000_000, "00:00:00.001"),
            (12, 34, 56, 0, "12:34:56"),
            (23, 59, 59, 999_000_000, "23:59:59.999"),
            (23, 59, 59, 1_000_000_000, "23:59:60"),
            (23, 59, 59, 1_123_000_000, "23:59:60.123"),
        ] {
            let time = NaiveTime::from_hms_nano_opt(hour, minute, second, nanos)
                .ok_or("invalid clock fixture")?;
            let native = Value::TimeOfDay(time);
            let prepared =
                S7Codec::prepare(&native, DataType::String, &Transform::default(), &mut text)
                    .ok_or("time preparation failed")?;
            assert!(prepared.heap_bytes()? > 0);
            assert_eq!(
                NGValue::from(prepared),
                NGValue::String(Arc::from(expected))
            );
            assert_eq!(<&str>::try_from(&text)?, expected);
            assert_eq!(text.len(), expected.len());
        }
        Ok(())
    }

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
