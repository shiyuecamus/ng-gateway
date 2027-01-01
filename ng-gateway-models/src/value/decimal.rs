//! JSON numeric admission retains the decimal token until the logical type
//! is known. A decimal spelling is never first cast through a wider float.

use serde::{ser::Error as SerializeError, Serialize, Serializer};
use serde_json::Number;
use std::{
    io::{Cursor, Write},
    str,
};

/// Decimal equality modulo exponent spelling and insignificant zeroes.
/// The point, if present, does not occupy a significant digit.
#[derive(Clone, Copy)]
struct Decimal<'a> {
    negative: bool,
    significant: &'a str,
    exponent: i32,
}

impl<'a> Decimal<'a> {
    fn read(token: &'a str) -> Option<Self> {
        let negative = token.starts_with('-');
        let unsigned = token.strip_prefix('-').unwrap_or(token);
        let (mantissa, power) = unsigned.split_once(['e', 'E']).unwrap_or((unsigned, "0"));
        let significant = mantissa.trim_matches(['0', '.']);
        if significant.is_empty() {
            return Some(Self {
                negative,
                significant,
                exponent: 0,
            });
        }
        let decimals = mantissa.split_once('.').map_or(0, |(_, tail)| tail.len());
        let trailing = mantissa
            .bytes()
            .rev()
            .take_while(|c| matches!(*c, b'0' | b'.'))
            .filter(|c| *c == b'0')
            .count();
        let exponent = power
            .parse::<i32>()
            .ok()?
            .checked_sub(i32::try_from(decimals).ok()?)?
            .checked_add(i32::try_from(trailing).ok()?)?;
        Some(Self {
            negative,
            significant,
            exponent,
        })
    }

    fn digits(self) -> impl Iterator<Item = u8> + 'a {
        self.significant.bytes().filter(|c| *c != b'.')
    }

    fn matches(self, rendered: &[u8]) -> bool {
        let Some(other) = str::from_utf8(rendered).ok().and_then(Decimal::read) else {
            return false;
        };
        self.negative == other.negative
            && self.exponent == other.exponent
            && self.digits().eq(other.digits())
    }

    /// A true integer must equal the exact binary integer. For an engineering
    /// fraction accept the shortest round-trip decimal, or the actual exact
    /// decimal expansion of the binary value. Extra digits cannot be erased.
    fn admitted(self, value: f64, shortest: &[u8]) -> bool {
        if !value.is_finite() || self.negative != value.is_sign_negative() {
            return false;
        }
        if value == 0.0 {
            return self.significant.is_empty();
        }
        if (self.exponent >= 0) != (value.fract() == 0.0) {
            return false;
        }
        if self.exponent < 0 && self.matches(shortest) {
            return true;
        }
        // A finite binary64 has at most 1074 fractional decimal digits.
        // The exact dyadic denominator also bounds the work on rejected input.
        let bits = value.to_bits();
        let biased = ((bits >> 52) & 0x7ff) as i32;
        let significand = (bits & ((1u64 << 52) - 1)) | if biased == 0 { 0 } else { 1u64 << 52 };
        let places = (1075 - biased.max(1) - significand.trailing_zeros() as i32).max(0);
        if places > 0 && self.exponent != -places {
            return false;
        }
        let mut storage = [0_u8; 1080];
        let mut out = Cursor::new(storage.as_mut_slice());
        if write!(out, "{value:.precision$}", precision = places as usize).is_err() {
            return false;
        }
        let written = out.position() as usize;
        self.matches(&storage[..written])
    }
}

/// Numbers near the limits of IEEE 754 are parsed directly at their declared
/// width. This avoids both double rounding and a binary64 saturation test.
macro_rules! float_input {
    ($name:ident, $ty:ty) => {
        pub(super) fn $name(number: &Number) -> Option<$ty> {
            let token = number.as_str();
            let decimal = Decimal::read(token)?;
            let value = token.parse::<$ty>().ok()?;
            if !value.is_finite() {
                return None;
            }
            if decimal.exponent >= 0 {
                return decimal.admitted(f64::from(value), &[]).then_some(value);
            }
            let mut storage = [0u8; 32];
            let mut text = Cursor::new(storage.as_mut_slice());
            write!(text, "{value:e}").ok()?;
            let written = text.position() as usize;
            decimal
                .admitted(f64::from(value), &storage[..written])
                .then_some(value)
        }
    };
}
float_input!(single, f32);
float_input!(double, f64);

/// Narrow integer fields accept equivalent numeric spellings, never a fraction.
pub(super) fn integer(number: &Number) -> Option<i64> {
    if let Some(n) = number.as_i64() {
        return Some(n);
    }
    let decimal = Decimal::read(number.as_str())?;
    let power = u32::try_from(decimal.exponent).ok()?;
    let mut n = 0_i64;
    for byte in decimal.digits() {
        let d = i64::from(byte.checked_sub(b'0')?);
        n = n
            .checked_mul(10)?
            .checked_add(if decimal.negative { -d } else { d })?;
    }
    n.checked_mul(10_i64.checked_pow(power)?)
}

/// The shortest display spelling of a large integral float is not necessarily
/// its exact mathematical integer. Preserve its exact intent on a JSON hop.
pub(super) fn serialize_integer<S: Serializer>(
    value: f64,
    serializer: S,
) -> Result<S::Ok, S::Error> {
    let mut storage = [0u8; 312];
    let mut text = Cursor::new(storage.as_mut_slice());
    write!(text, "{value:.0}").map_err(S::Error::custom)?;
    let length = text.position() as usize;
    let number = str::from_utf8(&storage[..length])
        .map_err(S::Error::custom)?
        .parse::<Number>()
        .map_err(S::Error::custom)?;
    number.serialize(serializer)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::value::{data_type::DataType, NGValue};
    use std::error::Error;

    #[test]
    fn exact_decimal_boundaries_and_reusable_native_values() -> Result<(), Box<dyn Error>> {
        for input in ["0.1", "1.0e-1", "10000e-5", "0.100000001490116119384765625"] {
            assert_eq!(single(&input.parse()?), Some(0.1));
        }
        for input in [
            "16777217.0",
            "0.10000000001",
            "1e-50",
            "-1e-50",
            "3.4028236e38",
            "1e+999",
        ] {
            assert_eq!(single(&input.parse()?), None, "{input}");
        }
        for input in [
            "9007199254740993.0",
            "9.007199254740993e15",
            "1e-500",
            "-1e-500",
            "1.7976931348623159e308",
        ] {
            assert_eq!(double(&input.parse()?), None, "{input}");
        }
        for v in [
            f32::MAX,
            -f32::MAX,
            f32::MAX.next_down(),
            16_777_216.0_f32.next_down(),
            16_777_216.0,
            16_777_216.0_f32.next_up(),
            f32::MIN_POSITIVE,
            f32::from_bits(1),
            f32::from_bits(2),
            -f32::from_bits(1),
            0.1,
            -0.1,
            0.0,
            -0.0,
        ] {
            let input = NGValue::Float32(v);
            let raw = serde_json::to_vec(&input)?;
            let parsed = serde_json::from_slice(&raw)?;
            let Some(NGValue::Float32(restored)) =
                NGValue::try_from_json_scalar(DataType::Float32, &parsed)
            else {
                return Err(format!("failed to decode float32 {v} from {parsed}").into());
            };
            assert_eq!(v.to_bits(), restored.to_bits());
        }
        for v in [
            f64::MAX,
            -f64::MAX,
            f64::MAX.next_down(),
            9_007_199_254_740_992.0_f64.next_down(),
            9_007_199_254_740_992.0,
            9_007_199_254_740_992.0_f64.next_up(),
            f64::MIN_POSITIVE,
            f64::from_bits(1),
            f64::from_bits(2),
            -f64::from_bits(1),
            0.1,
            -0.1,
            0.0,
            -0.0,
        ] {
            let input = NGValue::Float64(v);
            let raw = serde_json::to_vec(&input)?;
            let parsed = serde_json::from_slice(&raw)?;
            let Some(NGValue::Float64(restored)) =
                NGValue::try_from_json_scalar(DataType::Float64, &parsed)
            else {
                return Err(format!("failed to decode float64 {v} from {parsed}").into());
            };
            assert_eq!(v.to_bits(), restored.to_bits());
        }
        for raw in ["123", "123.00", "0.123e+3", "12300.0e-2"] {
            assert_eq!(integer(&raw.parse()?), Some(123));
        }
        for raw in ["123.000000000000001", "-1e-101", "-123.5", "1e+40"] {
            assert_eq!(integer(&raw.parse()?), None);
        }
        Ok(())
    }
}
