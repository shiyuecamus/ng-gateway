//! Logical numeric limits. Wide integers and epoch milliseconds never pass through a float.

use super::{data_type::DataType, decimal, NGValue};
use serde::{de::Error, Deserialize, Deserializer, Serialize, Serializer};
use serde_json::{Number, Value};
use std::{
    cmp::Ordering,
    fmt::{Display, Formatter, Result as FmtResult},
    str::FromStr,
};

/// Invalid binding or attempted comparison of independent numeric representations.
#[derive(Debug, Copy, Clone, PartialEq, Eq, thiserror::Error)]
pub enum RangeError {
    /// Unknown encoding, non-finite number or a value outside the declared type.
    #[error("invalid numeric bound for the logical type")]
    InvalidBound,
    /// The lower endpoint must not exceed the upper endpoint.
    #[error("minimum exceeds maximum")]
    Reversed,
    /// A logical input must match the type that owns its bounds.
    #[error("value does not match the configured range")]
    TypeMismatch,
    /// A finite input lies outside the inclusive interval.
    #[error("value below minimum {0}")]
    Below(NumericBound),
    /// A finite input lies outside the inclusive interval.
    #[error("value above maximum {0}")]
    Above(NumericBound),
}

/// JSON numbers are admitted only for finite floating-point and narrow integer fields.
/// A decimal string has its own representation all the way to comparison and persistence.
#[derive(Clone, Copy, Debug)]
enum Repr {
    Number(f64),
    Decimal(i128),
}

/// A finite number or canonical signed/unsigned wide integer, before logical type binding.
#[derive(Clone, Copy, Debug)]
pub struct NumericBound(Repr);

impl PartialEq for NumericBound {
    fn eq(&self, other: &Self) -> bool {
        self.compare(*other) == Some(Ordering::Equal)
    }
}
impl Eq for NumericBound {}

impl TryFrom<f64> for NumericBound {
    type Error = RangeError;
    fn try_from(number: f64) -> Result<Self, Self::Error> {
        if !number.is_finite() {
            return Err(RangeError::InvalidBound);
        }
        Ok(Self(Repr::Number(if number == 0.0 { 0.0 } else { number })))
    }
}

impl From<i128> for NumericBound {
    fn from(number: i128) -> Self {
        Self(Repr::Decimal(number))
    }
}

impl FromStr for NumericBound {
    type Err = RangeError;
    fn from_str(text: &str) -> Result<Self, Self::Err> {
        let raw = text.parse::<i128>().map_err(|_| RangeError::InvalidBound)?;
        if text != raw.to_string() {
            return Err(RangeError::InvalidBound);
        }
        Ok(Self::from(raw))
    }
}

impl Display for NumericBound {
    fn fmt(&self, f: &mut Formatter<'_>) -> FmtResult {
        match self.0 {
            Repr::Decimal(integer) => Display::fmt(&integer, f),
            Repr::Number(number) => Display::fmt(&number, f),
        }
    }
}

impl Serialize for NumericBound {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self.0 {
            Repr::Decimal(integer) => serializer.collect_str(&integer),
            Repr::Number(number) => NGValue::Float64(number).serialize(serializer),
        }
    }
}

impl<'de> Deserialize<'de> for NumericBound {
    fn deserialize<D: Deserializer<'de>>(decoder: D) -> Result<Self, D::Error> {
        let wire = Value::deserialize(decoder)?;
        Self::try_from(&wire).map_err(D::Error::custom)
    }
}
impl TryFrom<&Value> for NumericBound {
    type Error = RangeError;
    fn try_from(value: &Value) -> Result<Self, Self::Error> {
        match value {
            Value::String(decimal) => decimal.parse(),
            Value::Number(number) => {
                Self::try_from(decimal::double(number).ok_or(RangeError::InvalidBound)?)
            }
            _ => Err(RangeError::InvalidBound),
        }
    }
}

impl NumericBound {
    fn compare(self, other: Self) -> Option<Ordering> {
        match (self.0, other.0) {
            (Repr::Number(a), Repr::Number(b)) => a.partial_cmp(&b),
            (Repr::Decimal(a), Repr::Decimal(b)) => Some(a.cmp(&b)),
            _ => None,
        }
    }

    /// Compare floating limits at the same width as their declared value.
    fn at_width(self, ty: DataType) -> Result<Self, RangeError> {
        if let (Repr::Number(value), DataType::Float32) = (self.0, ty) {
            if let Ok(single) = f32::try_from(&NGValue::Float64(value)) {
                return Self::try_from(f64::from(single));
            }
            let number = Number::from_f64(value).ok_or(RangeError::InvalidBound)?;
            return Self::try_from(f64::from(
                decimal::single(&number).ok_or(RangeError::InvalidBound)?,
            ));
        }
        Ok(self)
    }

    fn validate(self, ty: DataType) -> Result<(), RangeError> {
        let valid = match (self.0, ty) {
            (Repr::Decimal(number), DataType::Int64 | DataType::Timestamp) => {
                i64::try_from(number).is_ok()
            }
            (Repr::Decimal(number), DataType::UInt64) => u64::try_from(number).is_ok(),
            (Repr::Decimal(_), DataType::Int128) => true,
            (
                Repr::Number(_),
                DataType::Int64 | DataType::UInt64 | DataType::Int128 | DataType::Timestamp,
            ) => false,
            (Repr::Number(_), DataType::Float32) => self.at_width(DataType::Float32).is_ok(),
            (Repr::Number(n), ty) if ty.is_numeric() => {
                NGValue::Float64(n).exact_number(ty).is_ok()
            }
            _ => false,
        };
        if valid {
            Ok(())
        } else {
            Err(RangeError::InvalidBound)
        }
    }

    /// Canonical ABI v5 field. Decimal integers are signed little-endian 128-bit.
    /// Narrow and floating bounds are binary64 with eight reserved zero bytes.
    pub fn native(self) -> [u8; 16] {
        match self.0 {
            Repr::Decimal(number) => number.to_le_bytes(),
            Repr::Number(value) => {
                let mut bytes = [0; 16];
                bytes[..8].copy_from_slice(&value.to_le_bytes());
                bytes
            }
        }
    }

    /// Bind fixed bytes to the actual logical type before exposing plugin metadata.
    pub fn from_native(ty: DataType, bytes: [u8; 16]) -> Result<Self, RangeError> {
        let value = match ty {
            DataType::Int64 | DataType::UInt64 | DataType::Int128 | DataType::Timestamp => {
                Self::from(i128::from_le_bytes(bytes))
            }
            _ => {
                let (encoded, reserved) = bytes.split_at(8);
                if reserved != [0; 8] {
                    return Err(RangeError::InvalidBound);
                }
                Self::try_from(f64::from_le_bytes(
                    encoded.try_into().map_err(|_| RangeError::InvalidBound)?,
                ))?
            }
        };
        value.validate(ty)?;
        Ok(value)
    }

    /// Integral limits have no approximate projection. A narrow value may be used
    /// by a protocol exposing binary64 engineering metadata.
    pub fn finite_number(self) -> Option<f64> {
        match self.0 {
            Repr::Number(number) => Some(number),
            Repr::Decimal(_) => None,
        }
    }

    /// Select the field decoder for an explicit workbook cell, preserving exact wide text.
    pub fn from_cell(ty: DataType, value: &Value) -> Result<Self, RangeError> {
        let endpoint = match (ty, value) {
            (
                DataType::Int64 | DataType::UInt64 | DataType::Int128 | DataType::Timestamp,
                Value::String(decimal),
            ) => decimal.parse()?,
            (_, Value::String(number)) => {
                let parsed = number
                    .parse::<Number>()
                    .map_err(|_| RangeError::InvalidBound)?;
                Self::try_from(decimal::double(&parsed).ok_or(RangeError::InvalidBound)?)?
            }
            _ => Self::try_from(value)?,
        };
        endpoint.validate(ty)?;
        Ok(endpoint)
    }
}

/// Inclusive, independently optional bounds over exactly one logical representation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TypedRange {
    logical: DataType,
    minimum: Option<NumericBound>,
    maximum: Option<NumericBound>,
}

impl TypedRange {
    /// Bind endpoints at conversion time, before granting a control.
    pub fn new(
        logical: DataType,
        minimum: Option<NumericBound>,
        maximum: Option<NumericBound>,
    ) -> Result<Self, RangeError> {
        let minimum = minimum.map(|bound| bound.at_width(logical)).transpose()?;
        let maximum = maximum.map(|bound| bound.at_width(logical)).transpose()?;
        for bound in [minimum, maximum].into_iter().flatten() {
            bound.validate(logical)?;
        }
        if let (Some(min), Some(max)) = (minimum, maximum) {
            if min.compare(max) == Some(Ordering::Greater) {
                return Err(RangeError::Reversed);
            }
        }
        Ok(Self {
            logical,
            minimum,
            maximum,
        })
    }

    /// Enforce the actual logical type with no lossy widening or narrowing.
    pub fn check(&self, value: &NGValue) -> Result<(), RangeError> {
        if value.data_type() != self.logical {
            return Err(RangeError::TypeMismatch);
        }
        let value = match value {
            NGValue::Int64(n) | NGValue::Timestamp(n) => NumericBound::from(i128::from(*n)),
            NGValue::UInt64(n) => NumericBound::from(i128::from(*n)),
            NGValue::Int128(n) => NumericBound::from(*n),
            NGValue::Boolean(_) | NGValue::Binary(_) | NGValue::String(_) => return Ok(()),
            _ => {
                NumericBound::try_from(f64::try_from(value).map_err(|_| RangeError::TypeMismatch)?)?
            }
        };
        if let Some(min) = self.minimum {
            if value.compare(min).ok_or(RangeError::TypeMismatch)? == Ordering::Less {
                return Err(RangeError::Below(min));
            }
        }
        if let Some(max) = self.maximum {
            if value.compare(max).ok_or(RangeError::TypeMismatch)? == Ordering::Greater {
                return Err(RangeError::Above(max));
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::error::Error;

    #[test]
    fn adjacent_wide_limits_survive_json_and_native_comparison() -> Result<(), Box<dyn Error>> {
        for (ty, min, max, below, accepted, above) in [
            (
                DataType::Int64,
                9007199254740993,
                9007199254740994,
                NGValue::Int64(9007199254740992),
                NGValue::Int64(9007199254740993),
                NGValue::Int64(9007199254740995),
            ),
            (
                DataType::UInt64,
                18446744073709551613,
                18446744073709551614,
                NGValue::UInt64(u64::MAX - 3),
                NGValue::UInt64(u64::MAX - 1),
                NGValue::UInt64(u64::MAX),
            ),
            (
                DataType::Int128,
                i128::MIN + 1,
                i128::MIN + 2,
                NGValue::Int128(i128::MIN),
                NGValue::Int128(i128::MIN + 1),
                NGValue::Int128(i128::MIN + 3),
            ),
        ] {
            let lower = NumericBound::from(min);
            let upper = NumericBound::from(max);
            let range = TypedRange::new(ty, Some(lower), Some(upper))?;
            assert_eq!(range.check(&below), Err(RangeError::Below(lower)));
            range.check(&accepted)?;
            assert_eq!(range.check(&above), Err(RangeError::Above(upper)));
            assert_eq!(serde_json::to_value(lower)?, min.to_string());
            assert_eq!(NumericBound::from_native(ty, min.to_le_bytes())?, lower);
            assert_eq!(upper.native(), max.to_le_bytes());
            assert!(TypedRange::new(ty, Some(NumericBound::try_from(1.0)?), None).is_err());
            assert_eq!(
                TypedRange::new(ty, Some(upper), Some(lower)),
                Err(RangeError::Reversed)
            );
        }
        Ok(())
    }

    #[test]
    fn invalid_or_mixed_limits_never_become_unbounded() -> Result<(), Box<dyn Error>> {
        for text in ["-0", "01", "+1", " 1", "1.0", "1e4"] {
            assert!(text.parse::<NumericBound>().is_err());
        }
        assert!(NumericBound::try_from(f64::NAN).is_err());
        assert!(NumericBound::try_from(f64::INFINITY).is_err());
        assert!(TypedRange::new(DataType::UInt64, Some((-1_i128).into()), None).is_err());
        assert!(TypedRange::new(DataType::Int8, None, Some(1.5.try_into()?)).is_err());
        assert!(TypedRange::new(DataType::Float64, None, Some(1_i128.into())).is_err());
        assert!(TypedRange::new(DataType::Boolean, Some(1.0.try_into()?), None).is_err());
        assert!(NumericBound::from_native(DataType::Float64, [1; 16]).is_err());
        Ok(())
    }
}
