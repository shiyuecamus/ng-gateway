use crate::{
    error::{DriverError, DriverResult},
    transform::{IntegerTransform, Transform},
};
use chrono::{DateTime, NaiveDate, NaiveDateTime, NaiveTime, Timelike, Utc};
use ng_gateway_models::{
    control::write::WriteValueError,
    value::{binary::BinaryValue, data_type::DataType, NGValue, NGValueCastError},
};
use std::sync::Arc;

/// Separates exact scalar casts from engineering projection and control inversion.
pub struct ValueCodec;

impl ValueCodec {
    /// Encode one accepted command into the exact native representation.
    pub fn logical_to_wire_value(
        value: &NGValue,
        logical_dt: DataType,
        wire_dt: DataType,
        t: &Transform,
    ) -> Result<NGValue, WriteValueError> {
        if !value.validate_datatype(logical_dt) {
            return Err(WriteValueError::TypeMismatch {
                expected: logical_dt,
                actual: value.data_type(),
            });
        }

        if (logical_dt == DataType::Int128 || wire_dt == DataType::Int128)
            && !t.is_identity_numeric()
        {
            return Err(WriteValueError::InvalidMapping(
                "Int128 does not support floating-point transforms",
            ));
        }

        if matches!(value, NGValue::Float32(n) if !n.is_finite())
            || matches!(value, NGValue::Float64(n) if !n.is_finite())
        {
            return Err(WriteValueError::NumericCast(NGValueCastError::NotFinite));
        }
        if logical_dt == wire_dt && t.is_identity_numeric() {
            return Ok(value.clone());
        }

        if !logical_dt.is_numeric() || !wire_dt.is_numeric() {
            return Err(WriteValueError::InvalidMapping(
                "Non-numeric downlink requires matching types and no numeric transform",
            ));
        }

        // Numeric identity mapping: allow strict datatype cast but never apply inverse.
        if t.is_identity_numeric() {
            if wire_dt.is_integer() {
                let fractional = match value {
                    NGValue::Float32(value) => !value.is_finite() || value.fract() != 0.0,
                    NGValue::Float64(value) => !value.is_finite() || value.fract() != 0.0,
                    _ => false,
                };
                if fractional {
                    return Err(WriteValueError::OutOfRange(
                        "Integer downlink requires an exact integral value",
                    ));
                }
            }
            return Ok(value.exact_number(wire_dt)?);
        }

        if wire_dt.is_integer() && logical_dt.is_integer() {
            let transform = IntegerTransform::try_from(t)?;
            let raw =
                transform
                    .inverse(i128::try_from(value)?)
                    .ok_or(WriteValueError::OutOfRange(
                        "Integer control has no exact physical inverse",
                    ))?;
            return Ok(NGValue::Int128(raw).exact_number(wire_dt)?);
        }
        let y = f64::try_from(value)?;
        let x = Self::inverse_transform_f64_strict(y, t)?;
        if wire_dt.is_integer() {
            return Self::integer_after_transform(x, y, logical_dt, wire_dt, t);
        }
        let wire = NGValue::Float64(x).exact_number(wire_dt)?;
        let reprojection = t.apply_f64(f64::try_from(&wire)?);
        if !reprojection.is_finite()
            || (if logical_dt == DataType::Float32 {
                reprojection as f32 != y as f32
            } else if logical_dt.is_integer() {
                reprojection != y
            } else {
                (reprojection - y).abs() > 2.0 * f64::EPSILON * reprojection.abs().max(y.abs())
            })
        {
            return Err(WriteValueError::OutOfRange(
                "Inverse mapping changes the requested logical value",
            ));
        }
        Ok(wire)
    }

    /// Admit a unique integer only when forward conversion reproduces the declared logical
    /// value. Float64 permits the relative roundoff of the two inverse arithmetic operations;
    /// Float32 additionally requires exact reproduction at its declared stored precision.
    /// Neighbor checks reject transforms whose offset/scale hide multiple physical integers.
    fn integer_after_transform(
        x: f64,
        y: f64,
        logical_dt: DataType,
        wire_dt: DataType,
        t: &Transform,
    ) -> Result<NGValue, WriteValueError> {
        let integral = x.round();
        // Above this magnitude adjacent integer inputs cannot be checked in f64.
        if integral.abs() >= (1_u64 << f64::MANTISSA_DIGITS) as f64 {
            return Err(WriteValueError::OutOfRange(
                "Inverse mapping cannot distinguish adjacent physical values",
            ));
        }
        let candidate = NGValue::Float64(integral)
            .exact_number(wire_dt)
            .map_err(|_| WriteValueError::OutOfRange("Integer inverse exceeds the wire range"))?;
        let reproduces = |native: f64| {
            let forward = t.apply_f64(native);
            if !forward.is_finite() {
                return false;
            }
            if logical_dt == DataType::Float32 {
                return forward as f32 == y as f32;
            }
            forward == y || (forward - y).abs() <= 2.0 * f64::EPSILON * forward.abs().max(y.abs())
        };
        let within_inverse_roundoff = logical_dt == DataType::Float32
            || x == integral
            || (x - integral).abs() <= 2.0 * f64::EPSILON * x.abs();
        if !within_inverse_roundoff || !reproduces(integral) {
            return Err(WriteValueError::OutOfRange(
                "Integer downlink cannot represent the logical value after inverse transform",
            ));
        }
        for neighbor in [integral - 1.0, integral + 1.0] {
            if let Ok(other) = NGValue::Float64(neighbor).exact_number(wire_dt) {
                if other != candidate && reproduces(neighbor) {
                    return Err(WriteValueError::OutOfRange(
                        "Integer downlink transform does not identify a unique physical value",
                    ));
                }
            }
        }
        Ok(candidate)
    }

    /// Validate the declared wire type before applying the engineering mapping once.
    pub fn wire_to_logical_value(
        value: &NGValue,
        wire_dt: DataType,
        logical_dt: DataType,
        t: &Transform,
    ) -> DriverResult<NGValue> {
        if !value.validate_datatype(wire_dt) {
            return Err(DriverError::ValidationError(format!(
                "type mismatch: expected wire {:?}, got {:?}",
                wire_dt,
                value.data_type()
            )));
        }

        if (logical_dt == DataType::Int128 || wire_dt == DataType::Int128)
            && !t.is_identity_numeric()
        {
            return Err(DriverError::ConfigurationError(
                "Int128 does not support floating-point transforms".to_string(),
            ));
        }

        // If logical is non-numeric, we only allow identity transform and strict (wire==logical).
        // For numeric logical types we support "numeric-like" wire encodings such as String/Binary.
        if !logical_dt.is_numeric() {
            if !t.is_identity_numeric() {
                return Err(DriverError::ConfigurationError(format!(
                    "non-numeric uplink cannot apply numeric transform: wire={:?}, logical={:?}, transform={:?}",
                    wire_dt, logical_dt, t
                )));
            }
            if wire_dt != logical_dt {
                return Err(DriverError::ValidationError(format!(
                    "non-numeric uplink does not support wire/logical datatype mapping: wire={:?}, logical={:?}",
                    wire_dt, logical_dt
                )));
            }
            return Ok(value.clone());
        }

        Self::project_scalar(value, logical_dt, t).ok_or_else(|| {
            DriverError::ValidationError(format!(
                "uplink wire->logical conversion failed: wire={wire_dt:?}, logical={logical_dt:?}, transform={t:?}"
            ))
        })
    }

    fn inverse_transform_f64_strict(y: f64, t: &Transform) -> Result<f64, WriteValueError> {
        if matches!(t.transform_scale, Some(s) if s == 0.0) {
            return Err(WriteValueError::InvalidMapping(
                "transform_scale must not be zero for downlink inverse transform",
            ));
        }
        let x = t.inverse_f64(y);
        if x.is_finite() {
            Ok(x)
        } else {
            Err(WriteValueError::OutOfRange(
                "Numeric downlink inverse transform produced a non-finite value",
            ))
        }
    }

    /// Project a protocol scalar after its native decoder has qualified the
    /// original type. Integer targets require exact arithmetic, including scale.
    pub fn project_scalar(value: &NGValue, expected: DataType, t: &Transform) -> Option<NGValue> {
        if t.is_identity_numeric() && expected == value.data_type() {
            return Some(value.clone());
        }
        if !expected.is_numeric() {
            return match expected {
                DataType::Boolean => bool::try_from(value).ok().map(NGValue::Boolean),
                DataType::String => String::try_from(value)
                    .ok()
                    .map(|v| NGValue::String(Arc::from(v))),
                DataType::Binary => Vec::try_from(value)
                    .ok()
                    .map(|v| NGValue::Binary(BinaryValue::from(v))),
                DataType::Timestamp if !matches!(value, NGValue::Boolean(_)) => {
                    i64::try_from(value).ok().map(NGValue::Timestamp)
                }
                _ => None,
            };
        }
        if t.is_identity_numeric() {
            return value.exact_number(expected).ok();
        }
        if expected == DataType::Int128 || matches!(value, NGValue::Int128(_)) {
            return None;
        }
        if value.data_type().is_integer() && expected.is_integer() {
            let transform = IntegerTransform::try_from(t).ok()?;
            let logical = transform.apply(i128::try_from(value).ok()?)?;
            return NGValue::Int128(logical).exact_number(expected).ok();
        }
        if t.transform_scale == Some(0.0) {
            return None;
        }
        let logical = t.apply_f64(f64::try_from(value).ok()?);
        if !logical.is_finite() {
            return None;
        }
        if expected == DataType::Float32 {
            let sample = logical as f32;
            return sample.is_finite().then_some(NGValue::Float32(sample));
        }
        NGValue::Float64(logical).exact_number(expected).ok()
    }

    /// Time helpers: centralize rendering to string or epoch-ms conversions for drivers.
    pub fn time_of_day_to_ms(t: NaiveTime) -> u64 {
        (t.num_seconds_from_midnight() as u64) * 1000 + (t.nanosecond() / 1_000_000) as u64
    }

    pub fn date_to_epoch_ms(d: NaiveDate) -> Option<i64> {
        let ndt = d.and_time(NaiveTime::from_hms_opt(0, 0, 0)?);
        let dt = DateTime::<Utc>::from_naive_utc_and_offset(ndt, Utc);
        Some(dt.timestamp_millis())
    }

    pub fn datetime_to_epoch_ms(ndt: NaiveDateTime) -> i64 {
        let dt = DateTime::<Utc>::from_naive_utc_and_offset(ndt, Utc);
        dt.timestamp_millis()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ng_gateway_models::value::binary::BinaryValue;

    #[test]
    fn rejected_uplink_diagnostic_does_not_expand_the_untrusted_payload() {
        let value = NGValue::Binary(BinaryValue::from(&[0xab; 8192]));
        let error = ValueCodec::wire_to_logical_value(
            &value,
            DataType::Binary,
            DataType::Float64,
            &Transform::default(),
        );
        let Err(DriverError::ValidationError(message)) = error else {
            panic!("malformed numeric binary must return the typed validation failure");
        };
        assert!(message.contains("wire=Binary"));
        assert!(message.contains("logical=Float64"));
        assert!(
            message.len() < 512,
            "diagnostics must not duplicate the source payload"
        );
    }

    #[test]
    fn integer_downlink_rejects_operator_quantization_but_preserves_float_roundoff(
    ) -> DriverResult<()> {
        let identity = Transform {
            transform_data_type: Some(DataType::Float64),
            ..Transform::default()
        };
        for value in [7.25, 7.5, -0.000_000_000_000_001] {
            assert!(matches!(
                ValueCodec::logical_to_wire_value(
                    &NGValue::Float64(value),
                    DataType::Float64,
                    DataType::Int16,
                    &identity
                ),
                Err(WriteValueError::OutOfRange(_))
            ));
        }
        let scaled = Transform {
            transform_data_type: Some(DataType::Float64),
            transform_scale: Some(2.0),
            ..Transform::default()
        };
        assert!(matches!(
            ValueCodec::logical_to_wire_value(
                &NGValue::Float64(14.5),
                DataType::Float64,
                DataType::UInt16,
                &scaled
            ),
            Err(WriteValueError::OutOfRange(_))
        ));
        assert_eq!(
            ValueCodec::logical_to_wire_value(
                &NGValue::Float64(20.0),
                DataType::Float64,
                DataType::UInt16,
                &scaled
            )?,
            NGValue::UInt16(10)
        );
        let decimal = Transform {
            transform_data_type: Some(DataType::Float64),
            transform_scale: Some(0.1),
            ..Transform::default()
        };
        assert_eq!(
            ValueCodec::logical_to_wire_value(
                &NGValue::Float64(0.3),
                DataType::Float64,
                DataType::UInt16,
                &decimal
            )?,
            NGValue::UInt16(3)
        );
        let single = Transform {
            transform_data_type: Some(DataType::Float32),
            transform_scale: Some(0.1),
            ..Transform::default()
        };
        assert_eq!(
            ValueCodec::logical_to_wire_value(
                &NGValue::Float32(0.3),
                DataType::Float32,
                DataType::UInt16,
                &single
            )?,
            NGValue::UInt16(3)
        );
        Ok(())
    }

    #[test]
    fn an_integer_control_requires_a_unique_observable_value_after_the_transform() {
        let ambiguous = Transform {
            transform_data_type: Some(DataType::Float32),
            transform_scale: Some(0.01),
            transform_offset: Some(1_000_000_000.0),
            ..Transform::default()
        };
        assert!(matches!(
            ValueCodec::logical_to_wire_value(
                &NGValue::Float32(1_000_000_000.0),
                DataType::Float32,
                DataType::UInt16,
                &ambiguous
            ),
            Err(WriteValueError::OutOfRange(_))
        ));
    }

    #[test]
    fn write_codec_distinguishes_wrong_type_mapping_and_wire_range() {
        let scale = Transform {
            transform_scale: Some(0.5),
            ..Transform::default()
        };
        assert!(matches!(
            ValueCodec::logical_to_wire_value(
                &NGValue::Boolean(true),
                DataType::Float64,
                DataType::UInt16,
                &scale,
            ),
            Err(WriteValueError::TypeMismatch { .. })
        ));
        assert!(matches!(
            ValueCodec::logical_to_wire_value(
                &NGValue::Float64(100_000.0),
                DataType::Float64,
                DataType::UInt16,
                &scale,
            ),
            Err(WriteValueError::OutOfRange(_))
        ));
        assert!(matches!(
            ValueCodec::logical_to_wire_value(
                &NGValue::Float64(f64::from(f32::MAX)),
                DataType::Float64,
                DataType::Float32,
                &scale,
            ),
            Err(WriteValueError::NumericCast(
                NGValueCastError::OutOfRange { .. }
            ))
        ));
        assert!(matches!(
            ValueCodec::logical_to_wire_value(
                &NGValue::Boolean(true),
                DataType::Boolean,
                DataType::Boolean,
                &scale,
            ),
            Err(WriteValueError::InvalidMapping(_))
        ));
    }
}
