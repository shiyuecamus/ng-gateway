use serde_json::Value;
pub mod binary;
pub mod data_type;
mod decimal;
pub mod range;
pub mod text;

use self::{binary::BinaryValue, data_type::DataType};
use bytes::Bytes;
use serde::{Serialize, Serializer};
use std::{
    alloc::Layout,
    borrow::Cow,
    fmt::{Display, Formatter, Result as FmtResult},
    str::FromStr,
    sync::Arc,
};

/// Error returned when converting an `NGValue` into a concrete Rust primitive.
///
/// This is designed for protocol codecs and driver control-plane logic.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum NGValueCastError {
    /// Value is not a number (int/float).
    #[error("expected numeric value, got {actual:?}")]
    NotNumeric { actual: DataType },
    /// Numeric value is NaN/Inf and cannot be represented in target type.
    #[error("numeric value is not finite")]
    NotFinite,
    /// Numeric value is out of the representable range of the target type.
    #[error("numeric value out of range for {target}")]
    OutOfRange { target: &'static str },
    /// Strict type mismatch for non-numeric conversions.
    #[error("type mismatch: expected {expected:?}, got {actual:?}")]
    TypeMismatch {
        expected: DataType,
        actual: DataType,
    },
    /// String/Binary value cannot be parsed into the target numeric type.
    #[error("failed to parse {target} from text")]
    ParseError { target: &'static str },
    /// Binary value cannot be interpreted as UTF-8 for parsing/formatting.
    #[error("binary value is not valid UTF-8 for {target}")]
    InvalidUtf8 { target: &'static str },
    /// Binary value length does not match the expected fixed-width for this cast.
    #[error("binary length mismatch for {target}: expected {expected} bytes, got {len}")]
    InvalidBinaryLength {
        target: &'static str,
        expected: &'static str,
        len: usize,
    },
}

impl NGValueCastError {
    fn invalid_binary_length(target: &'static str, expected: &'static str, len: usize) -> Self {
        Self::InvalidBinaryLength {
            target,
            expected,
            len,
        }
    }
}

/// A strongly-typed runtime value for telemetry/attributes.
///
/// # Performance goals
/// - No `serde_json::Value` on hot paths
/// - Shared string storage (`Arc<str>`) to reduce cloning cost
/// - Complete owned binary backing with cheap immutable aliases
///
/// # Timestamp semantics
/// `NGValue::Timestamp(i64)` represents **Unix time in milliseconds** by default.
#[derive(Clone, Debug, PartialEq)]
pub enum NGValue {
    Boolean(bool),
    Int8(i8),
    UInt8(u8),
    Int16(i16),
    UInt16(u16),
    Int32(i32),
    UInt32(u32),
    /// Exact signed 64-bit integer; JSON uses a canonical decimal string.
    Int64(i64),
    /// Exact signed 128-bit integer; JSON uses a decimal string.
    Int128(i128),
    /// Exact unsigned 64-bit integer; JSON uses a canonical decimal string.
    UInt64(u64),
    Float32(f32),
    Float64(f64),
    String(Arc<str>),
    Binary(BinaryValue),
    Timestamp(i64),
}

/// Serialize `NGValue` into JSON with **default** encoding semantics.
///
/// # Semantics (must be stable)
/// First-party scalar JSON has one representation per declared type.
/// - `Binary` is encoded as **hex** string
/// - `Int64`, `UInt64` and `Int128` are canonical decimal strings requiring declared type metadata
/// - `Timestamp` is encoded as **Unix milliseconds** as signed decimal text
/// - Non-finite floats (NaN/Inf) are encoded as **null**
///
/// # Why
/// Northward plugins write JSON on a hot path. Implementing `Serialize` allows
/// `serde_json::to_writer` to stream values without allocating intermediate
/// `serde_json::Value` objects.
impl Serialize for NGValue {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        match self {
            NGValue::Boolean(v) => serializer.serialize_bool(*v),
            NGValue::Int8(v) => serializer.serialize_i8(*v),
            NGValue::UInt8(v) => serializer.serialize_u8(*v),
            NGValue::Int16(v) => serializer.serialize_i16(*v),
            NGValue::UInt16(v) => serializer.serialize_u16(*v),
            NGValue::Int32(v) => serializer.serialize_i32(*v),
            NGValue::UInt32(v) => serializer.serialize_u32(*v),
            NGValue::Int64(v) => serializer.collect_str(v),
            NGValue::Int128(v) => serializer.collect_str(v),
            NGValue::UInt64(v) => serializer.collect_str(v),
            NGValue::Float32(v) => {
                if v.is_finite() && v.abs() >= 16_777_216.0 && serializer.is_human_readable() {
                    decimal::serialize_integer(f64::from(*v), serializer)
                } else if v.is_finite() {
                    serializer.serialize_f32(*v)
                } else {
                    serializer.serialize_unit()
                }
            }
            NGValue::Float64(v) => {
                if v.is_finite()
                    && v.abs() >= 9_007_199_254_740_992.0
                    && serializer.is_human_readable()
                {
                    decimal::serialize_integer(*v, serializer)
                } else if v.is_finite() {
                    serializer.serialize_f64(*v)
                } else {
                    serializer.serialize_unit()
                }
            }
            NGValue::String(v) => serializer.serialize_str(v.as_ref()),
            NGValue::Binary(v) => serializer.collect_str(&HexOctets(v)),
            NGValue::Timestamp(v) => serializer.collect_str(v),
        }
    }
}

/// Stream canonical lowercase hex so a JSON writer can reject its byte limit
/// before a complete temporary string is allocated. Formatting errors originate
/// only from the formatter, as required by `Display` and streaming serializers.
struct HexOctets<'a>(&'a [u8]);

impl Display for HexOctets<'_> {
    fn fmt(&self, f: &mut Formatter<'_>) -> FmtResult {
        let (words, remainder) = self.0.as_chunks::<8>();
        for bytes in words {
            let word = u64::from_be_bytes(*bytes);
            let zeroes = "0000000000000000";
            if word == 0 {
                f.write_str(zeroes)?;
            } else {
                // Numeric zero-padding otherwise calls the writer once per
                // padding character, which penalizes common sparse payloads.
                let padding = (word.leading_zeros() / 4) as usize;
                if padding != 0 {
                    f.write_str(&zeroes[..padding])?;
                }
                write!(f, "{word:x}")?;
            }
        }
        for byte in remainder {
            write!(f, "{byte:02x}")?;
        }
        Ok(())
    }
}

impl NGValue {
    /// Test payload ownership, not value equality; inline values introduce no variable backing.
    pub fn shares_backing(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::String(left), Self::String(right)) => Arc::ptr_eq(left, right),
            (Self::Binary(left), Self::Binary(right)) => left.shares_backing(right),
            (Self::String(_) | Self::Binary(_), _) | (_, Self::String(_) | Self::Binary(_)) => {
                false
            }
            _ => true,
        }
    }

    /// Compact host-result backing layout on the supported Rust/bytes versions.
    /// Binary data must be normalized before long-lived retention.
    pub fn retained_heap_bytes(&self) -> Option<usize> {
        match self {
            Self::String(value) => Layout::new::<[usize; 2]>()
                .extend(Layout::array::<u8>(value.len()).ok()?)
                .ok()
                .map(|(layout, _)| layout.pad_to_align().size()),
            Self::Binary(value) => value.retained_heap_bytes(),
            _ => Some(0),
        }
    }

    /// Return the corresponding SDK `DataType` for this value.
    pub fn data_type(&self) -> DataType {
        match self {
            NGValue::Boolean(_) => DataType::Boolean,
            NGValue::Int8(_) => DataType::Int8,
            NGValue::UInt8(_) => DataType::UInt8,
            NGValue::Int16(_) => DataType::Int16,
            NGValue::UInt16(_) => DataType::UInt16,
            NGValue::Int32(_) => DataType::Int32,
            NGValue::UInt32(_) => DataType::UInt32,
            NGValue::Int64(_) => DataType::Int64,
            NGValue::Int128(_) => DataType::Int128,
            NGValue::UInt64(_) => DataType::UInt64,
            NGValue::Float32(_) => DataType::Float32,
            NGValue::Float64(_) => DataType::Float64,
            NGValue::String(_) => DataType::String,
            NGValue::Binary(_) => DataType::Binary,
            NGValue::Timestamp(_) => DataType::Timestamp,
        }
    }

    /// Validate whether this value matches the expected `DataType`.
    ///
    /// This is a strict check (no implicit casting).
    pub fn validate_datatype(&self, expected: DataType) -> bool {
        self.data_type() == expected
    }

    /// Try to convert a JSON scalar into a strongly-typed `NGValue` with an expected `DataType`.
    ///
    /// JSON ingress uses this conversion only at its typed encoding boundary.
    ///
    /// # Rules
    /// - Strict: no implicit allocations for non-string inputs (e.g. a number will NOT be
    ///   converted into `NGValue::String`)
    /// - Strict: arrays/objects are rejected (return `None`)
    /// - Binary is canonical lowercase hexadecimal with no prefix or padding
    /// - Numeric conversions perform range checks for the target integer width
    /// - Boolean requires a literal JSON Boolean; numeric truthiness is forbidden
    /// - Timestamps require canonical signed decimal text in milliseconds
    ///
    /// # Performance
    /// - Intended to be used on the encoding boundary only (not inside core snapshot/update hot loops)
    /// - For true zero-allocation hot paths, drivers should produce `NGValue` directly.
    pub fn try_from_json_scalar(expected: DataType, v: &Value) -> Option<Self> {
        match expected {
            DataType::Boolean => v.as_bool().map(NGValue::Boolean),
            DataType::Int8 => i8::try_from(decimal::integer(v.as_number()?)?)
                .ok()
                .map(NGValue::Int8),
            DataType::UInt8 => u8::try_from(decimal::integer(v.as_number()?)?)
                .ok()
                .map(NGValue::UInt8),
            DataType::Int16 => i16::try_from(decimal::integer(v.as_number()?)?)
                .ok()
                .map(NGValue::Int16),
            DataType::UInt16 => u16::try_from(decimal::integer(v.as_number()?)?)
                .ok()
                .map(NGValue::UInt16),
            DataType::Int32 => i32::try_from(decimal::integer(v.as_number()?)?)
                .ok()
                .map(NGValue::Int32),
            DataType::UInt32 => u32::try_from(decimal::integer(v.as_number()?)?)
                .ok()
                .map(NGValue::UInt32),
            DataType::Int64 => canonical_decimal(v).map(NGValue::Int64),
            DataType::Int128 => canonical_decimal(v).map(NGValue::Int128),
            DataType::UInt64 => canonical_decimal(v).map(NGValue::UInt64),
            DataType::Float32 => decimal::single(v.as_number()?).map(Self::Float32),
            DataType::Float64 => decimal::double(v.as_number()?).map(Self::Float64),
            DataType::String => v.as_str().map(|s| NGValue::String(Arc::<str>::from(s))),
            DataType::Binary => v.as_str()?.parse().ok().map(NGValue::Binary),
            DataType::Timestamp => canonical_decimal(v).map(NGValue::Timestamp),
        }
    }
}

/// Decode only an explicitly typed canonical decimal representation, never guess a string's type.
fn canonical_decimal<T: FromStr + Display>(value: &Value) -> Option<T> {
    let text = value.as_str()?;
    let parsed = text.parse::<T>().ok()?;
    (parsed.to_string() == text).then_some(parsed)
}

// === Best-practice cast APIs for protocol codecs ===
//
// Policy:
// - Integer targets require an integral, finite and exactly representable source.
// - Boolean is strict: only `NGValue::Boolean` is accepted (no implicit numeric mapping).
fn parse_bool_from_str(s: &str) -> Option<bool> {
    let st = s.trim().to_ascii_lowercase();
    match st.as_str() {
        "true" | "1" | "on" | "yes" | "y" | "t" => Some(true),
        "false" | "0" | "off" | "no" | "n" | "f" => Some(false),
        _ => None,
    }
}

/// Signed magnitudes are checked before converting to a native integer.
/// Decimal strings never take an intermediate floating-point path.
fn parse_integer(target: &'static str, text: &str) -> Result<i128, NGValueCastError> {
    let text = text.trim();
    let (negative, digits) = match text.as_bytes().first() {
        Some(b'-') => (true, &text[1..]),
        Some(b'+') => (false, &text[1..]),
        _ => (false, text),
    };
    if let Some(hex) = digits
        .strip_prefix("0x")
        .or_else(|| digits.strip_prefix("0X"))
    {
        let magnitude =
            u64::from_str_radix(hex, 16).map_err(|_| NGValueCastError::ParseError { target })?;
        let wide = i128::from(magnitude);
        return Ok(if negative { -wide } else { wide });
    }
    text.parse::<i128>()
        .map_err(|_| NGValueCastError::ParseError { target })
}

/// An intermediate wider than every supported float-to-integer destination.
/// The upper bound is exclusive: u64::MAX rounds UP to 2^64 in binary64.
fn integral_float(value: f64, target: &'static str) -> Result<i128, NGValueCastError> {
    if !value.is_finite() {
        return Err(NGValueCastError::NotFinite);
    }
    if !(i64::MIN as f64..(1_u128 << 64) as f64).contains(&value) || value.fract() != 0.0 {
        return Err(NGValueCastError::OutOfRange { target });
    }
    Ok(value as i128)
}

impl NGValue {
    /// Convert a scalar to the declared numeric representation without rounding
    /// or saturation. Engineering transforms and display rounding are separate.
    pub fn exact_number(&self, target: DataType) -> Result<Self, NGValueCastError> {
        match target {
            DataType::Int8 => i8::try_from(self).map(Self::Int8),
            DataType::UInt8 => u8::try_from(self).map(Self::UInt8),
            DataType::Int16 => i16::try_from(self).map(Self::Int16),
            DataType::UInt16 => u16::try_from(self).map(Self::UInt16),
            DataType::Int32 => i32::try_from(self).map(Self::Int32),
            DataType::UInt32 => u32::try_from(self).map(Self::UInt32),
            DataType::Int64 => i64::try_from(self).map(Self::Int64),
            DataType::UInt64 => u64::try_from(self).map(Self::UInt64),
            DataType::Int128 => i128::try_from(self).map(Self::Int128),
            DataType::Float32 => f32::try_from(self).map(Self::Float32),
            DataType::Float64 => f64::try_from(self).map(Self::Float64),
            actual => Err(NGValueCastError::NotNumeric { actual }),
        }
    }

    fn integer(&self, target: &'static str) -> Result<i128, NGValueCastError> {
        match self {
            Self::Float32(n) => integral_float(f64::from(*n), target),
            Self::Float64(n) => integral_float(*n, target),
            Self::Boolean(b) => Ok(i128::from(*b)),
            Self::Timestamp(ms) => Ok(i128::from(*ms)),
            Self::String(text) => parse_integer(target, text),
            _ => i128::try_from(self),
        }
    }
}

impl TryFrom<&NGValue> for bool {
    type Error = NGValueCastError;

    fn try_from(v: &NGValue) -> Result<Self, Self::Error> {
        match v {
            NGValue::Boolean(b) => Ok(*b),
            // Numeric-like: 0 => false, non-zero => true
            NGValue::Int8(x) => Ok(*x != 0),
            NGValue::UInt8(x) => Ok(*x != 0),
            NGValue::Int16(x) => Ok(*x != 0),
            NGValue::UInt16(x) => Ok(*x != 0),
            NGValue::Int32(x) => Ok(*x != 0),
            NGValue::UInt32(x) => Ok(*x != 0),
            NGValue::Int64(x) => Ok(*x != 0),
            NGValue::Int128(x) => Ok(*x != 0),
            NGValue::UInt64(x) => Ok(*x != 0),
            NGValue::Float32(x) => {
                let f = *x as f64;
                if !f.is_finite() {
                    return Err(NGValueCastError::NotFinite);
                }
                Ok(f != 0.0)
            }
            NGValue::Float64(x) => {
                if !x.is_finite() {
                    return Err(NGValueCastError::NotFinite);
                }
                Ok(*x != 0.0)
            }
            NGValue::Timestamp(ms) => Ok(*ms != 0),
            NGValue::String(s) => parse_bool_from_str(s.as_ref())
                .ok_or(NGValueCastError::ParseError { target: "bool" }),
            // Binary: treat as raw bytes, not UTF-8 digits.
            // - empty => false
            // - any non-zero byte => true
            NGValue::Binary(b) => Ok(b.as_ref().iter().any(|x| *x != 0)),
        }
    }
}

// Decode binary inputs at exactly the destination width. Numeric sources
// share one range check before the final fallible narrowing.
macro_rules! integer_conversion {
    ($($ty:ty => $width:literal),+ $(,)?) => {
        $(
            impl TryFrom<&NGValue> for $ty {
                type Error = NGValueCastError;

                fn try_from(value: &NGValue) -> Result<Self, Self::Error> {
                    const TARGET: &str = stringify!($ty);
                    if let NGValue::Binary(bytes) = value {
                        let raw = bytes.as_ref().try_into()
                            .map_err(|_| NGValueCastError::invalid_binary_length(TARGET, $width, bytes.len()))?;
                        return Ok(Self::from_be_bytes(raw));
                    }
                    Self::try_from(value.integer(TARGET)?)
                        .map_err(|_| NGValueCastError::OutOfRange { target: TARGET })
                }
            }
        )+
    };
}

integer_conversion!(i8 => "1", u8 => "1", i16 => "2", u16 => "2", i32 => "4", u32 => "4", i64 => "8", u64 => "8");

/// Check the number of significant
/// bits instead of casting back through a saturating float-to-integer conversion.
fn exact_double(n: i128) -> Result<f64, NGValueCastError> {
    let magnitude = n.unsigned_abs();
    if magnitude != 0
        && u128::BITS - magnitude.leading_zeros() - magnitude.trailing_zeros()
            > f64::MANTISSA_DIGITS
    {
        return Err(NGValueCastError::OutOfRange { target: "f64" });
    }
    Ok(n as f64)
}

impl TryFrom<&NGValue> for f64 {
    type Error = NGValueCastError;

    fn try_from(v: &NGValue) -> Result<Self, Self::Error> {
        let f = match v {
            NGValue::Int128(_) => {
                return Err(NGValueCastError::TypeMismatch {
                    expected: DataType::Float64,
                    actual: v.data_type(),
                })
            }
            NGValue::Float32(x) => f64::from(*x),
            NGValue::Float64(x) => *x,
            NGValue::String(s) => {
                let text = s.trim();
                if let Ok(n) = parse_integer("f64", text) {
                    return exact_double(n);
                }
                if !text.contains(['.', 'e', 'E']) {
                    return Err(NGValueCastError::ParseError { target: "f64" });
                }
                text.parse::<f64>()
                    .map_err(|_| NGValueCastError::ParseError { target: "f64" })?
            }
            NGValue::Boolean(b) => f64::from(u8::from(*b)),
            NGValue::Int8(n) => f64::from(*n),
            NGValue::UInt8(n) => f64::from(*n),
            NGValue::Int16(n) => f64::from(*n),
            NGValue::UInt16(n) => f64::from(*n),
            NGValue::Int32(n) => f64::from(*n),
            NGValue::UInt32(n) => f64::from(*n),
            NGValue::Int64(n) | NGValue::Timestamp(n) => return exact_double(i128::from(*n)),
            NGValue::UInt64(n) => return exact_double(i128::from(*n)),
            NGValue::Binary(b) => match b.len() {
                4 => {
                    let f = f32::from_be_bytes([b[0], b[1], b[2], b[3]]);
                    f as f64
                }
                8 => f64::from_be_bytes([b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7]]),
                other => {
                    return Err(NGValueCastError::invalid_binary_length(
                        "f64", "4 or 8", other,
                    ))
                }
            },
        };

        if !f.is_finite() {
            return Err(NGValueCastError::NotFinite);
        }
        Ok(f)
    }
}

impl TryFrom<&NGValue> for f32 {
    type Error = NGValueCastError;

    fn try_from(v: &NGValue) -> Result<Self, Self::Error> {
        let f = f64::try_from(v)?;
        let narrowed = f as f32;
        if f64::from(narrowed) != f {
            return Err(NGValueCastError::OutOfRange { target: "f32" });
        }
        Ok(narrowed)
    }
}

impl TryFrom<&NGValue> for String {
    type Error = NGValueCastError;

    fn try_from(v: &NGValue) -> Result<Self, Self::Error> {
        match v {
            NGValue::String(s) => Ok(s.to_string()),
            NGValue::Binary(b) => Ok(hex::encode(b.as_ref())),
            NGValue::Timestamp(ms) => Ok(ms.to_string()),
            NGValue::Boolean(b) => Ok(b.to_string()),
            NGValue::Int8(n) => Ok(n.to_string()),
            NGValue::UInt8(n) => Ok(n.to_string()),
            NGValue::Int16(n) => Ok(n.to_string()),
            NGValue::UInt16(n) => Ok(n.to_string()),
            NGValue::Int32(n) => Ok(n.to_string()),
            NGValue::UInt32(n) => Ok(n.to_string()),
            NGValue::Int64(n) => Ok(n.to_string()),
            NGValue::Int128(n) => Ok(n.to_string()),
            NGValue::UInt64(n) => Ok(n.to_string()),
            NGValue::Float32(n) => Ok(n.to_string()),
            NGValue::Float64(n) => Ok(n.to_string()),
        }
    }
}

/// Best-effort string view for telemetry encoding / logging.
///
/// Unlike `TryFrom<&NGValue> for &str` (which can only borrow `NGValue::String`),
/// this conversion can represent **all** `NGValue` variants by allocating when needed.
impl<'a> TryFrom<&'a NGValue> for Cow<'a, str> {
    type Error = NGValueCastError;

    fn try_from(v: &'a NGValue) -> Result<Self, Self::Error> {
        Ok(match v {
            NGValue::String(s) => Cow::Borrowed(s.as_ref()),
            NGValue::Binary(b) => Cow::Owned(hex::encode(b.as_ref())),
            NGValue::Timestamp(ms) => Cow::Owned(ms.to_string()),
            NGValue::Boolean(b) => Cow::Owned(b.to_string()),
            NGValue::Int8(n) => Cow::Owned(n.to_string()),
            NGValue::UInt8(n) => Cow::Owned(n.to_string()),
            NGValue::Int16(n) => Cow::Owned(n.to_string()),
            NGValue::UInt16(n) => Cow::Owned(n.to_string()),
            NGValue::Int32(n) => Cow::Owned(n.to_string()),
            NGValue::UInt32(n) => Cow::Owned(n.to_string()),
            NGValue::Int64(n) => Cow::Owned(n.to_string()),
            NGValue::Int128(n) => Cow::Owned(n.to_string()),
            NGValue::UInt64(n) => Cow::Owned(n.to_string()),
            NGValue::Float32(n) => Cow::Owned(n.to_string()),
            NGValue::Float64(n) => Cow::Owned(n.to_string()),
        })
    }
}

impl TryFrom<&NGValue> for Bytes {
    type Error = NGValueCastError;

    /// Canonical byte encoding (big-endian for numeric primitives).
    ///
    /// This avoids cloning the whole `NGValue` when the caller already has a reference.
    /// Note: `Bytes::clone()` is cheap (ref-counted).
    fn try_from(v: &NGValue) -> Result<Self, Self::Error> {
        Ok(match v {
            NGValue::Binary(b) => Bytes::from(b),
            NGValue::String(s) => Bytes::copy_from_slice(s.as_ref().as_bytes()),
            NGValue::Boolean(b) => Bytes::from(vec![if *b { 1 } else { 0 }]),
            NGValue::Int8(n) => Bytes::from(vec![*n as u8]),
            NGValue::UInt8(n) => Bytes::from(vec![*n]),
            NGValue::Int16(n) => Bytes::copy_from_slice(&n.to_be_bytes()),
            NGValue::UInt16(n) => Bytes::copy_from_slice(&n.to_be_bytes()),
            NGValue::Int32(n) => Bytes::copy_from_slice(&n.to_be_bytes()),
            NGValue::UInt32(n) => Bytes::copy_from_slice(&n.to_be_bytes()),
            NGValue::Int64(n) => Bytes::copy_from_slice(&n.to_be_bytes()),
            NGValue::Int128(n) => Bytes::copy_from_slice(&n.to_be_bytes()),
            NGValue::UInt64(n) => Bytes::copy_from_slice(&n.to_be_bytes()),
            NGValue::Float32(n) => Bytes::copy_from_slice(&n.to_be_bytes()),
            NGValue::Float64(n) => Bytes::copy_from_slice(&n.to_be_bytes()),
            NGValue::Timestamp(ms) => Bytes::copy_from_slice(&ms.to_be_bytes()),
        })
    }
}

impl TryFrom<&NGValue> for Vec<u8> {
    type Error = NGValueCastError;

    /// Canonical byte encoding (big-endian for numeric primitives).
    ///
    /// This avoids cloning the whole `NGValue` when the caller already has a reference.
    fn try_from(v: &NGValue) -> Result<Self, Self::Error> {
        Ok(match v {
            NGValue::Binary(b) => b.as_ref().to_vec(),
            NGValue::String(s) => s.as_ref().as_bytes().to_vec(),
            NGValue::Boolean(b) => vec![if *b { 1 } else { 0 }],
            NGValue::Int8(n) => vec![*n as u8],
            NGValue::UInt8(n) => vec![*n],
            NGValue::Int16(n) => n.to_be_bytes().to_vec(),
            NGValue::UInt16(n) => n.to_be_bytes().to_vec(),
            NGValue::Int32(n) => n.to_be_bytes().to_vec(),
            NGValue::UInt32(n) => n.to_be_bytes().to_vec(),
            NGValue::Int64(n) => n.to_be_bytes().to_vec(),
            NGValue::Int128(n) => n.to_be_bytes().to_vec(),
            NGValue::UInt64(n) => n.to_be_bytes().to_vec(),
            NGValue::Float32(n) => n.to_be_bytes().to_vec(),
            NGValue::Float64(n) => n.to_be_bytes().to_vec(),
            NGValue::Timestamp(ms) => ms.to_be_bytes().to_vec(),
        })
    }
}

impl TryFrom<NGValue> for Bytes {
    type Error = NGValueCastError;

    /// Canonical byte encoding (big-endian for numeric primitives).
    fn try_from(v: NGValue) -> Result<Self, Self::Error> {
        Ok(match v {
            NGValue::Binary(b) => Bytes::from(b),
            NGValue::String(s) => Bytes::copy_from_slice(s.as_ref().as_bytes()),
            NGValue::Boolean(b) => Bytes::from(vec![if b { 1 } else { 0 }]),
            NGValue::Int8(n) => Bytes::from(vec![n as u8]),
            NGValue::UInt8(n) => Bytes::from(vec![n]),
            NGValue::Int16(n) => Bytes::copy_from_slice(&n.to_be_bytes()),
            NGValue::UInt16(n) => Bytes::copy_from_slice(&n.to_be_bytes()),
            NGValue::Int32(n) => Bytes::copy_from_slice(&n.to_be_bytes()),
            NGValue::UInt32(n) => Bytes::copy_from_slice(&n.to_be_bytes()),
            NGValue::Int64(n) => Bytes::copy_from_slice(&n.to_be_bytes()),
            NGValue::Int128(n) => Bytes::copy_from_slice(&n.to_be_bytes()),
            NGValue::UInt64(n) => Bytes::copy_from_slice(&n.to_be_bytes()),
            NGValue::Float32(n) => Bytes::copy_from_slice(&n.to_be_bytes()),
            NGValue::Float64(n) => Bytes::copy_from_slice(&n.to_be_bytes()),
            NGValue::Timestamp(ms) => Bytes::copy_from_slice(&ms.to_be_bytes()),
        })
    }
}

impl TryFrom<NGValue> for Vec<u8> {
    type Error = NGValueCastError;

    /// Canonical byte encoding (big-endian for numeric primitives).
    fn try_from(v: NGValue) -> Result<Self, Self::Error> {
        Ok(match v {
            NGValue::Binary(b) => Vec::from(b),
            NGValue::String(s) => s.as_ref().as_bytes().to_vec(),
            NGValue::Boolean(b) => vec![if b { 1 } else { 0 }],
            NGValue::Int8(n) => vec![n as u8],
            NGValue::UInt8(n) => vec![n],
            NGValue::Int16(n) => n.to_be_bytes().to_vec(),
            NGValue::UInt16(n) => n.to_be_bytes().to_vec(),
            NGValue::Int32(n) => n.to_be_bytes().to_vec(),
            NGValue::UInt32(n) => n.to_be_bytes().to_vec(),
            NGValue::Int64(n) => n.to_be_bytes().to_vec(),
            NGValue::Int128(n) => n.to_be_bytes().to_vec(),
            NGValue::UInt64(n) => n.to_be_bytes().to_vec(),
            NGValue::Float32(n) => n.to_be_bytes().to_vec(),
            NGValue::Float64(n) => n.to_be_bytes().to_vec(),
            NGValue::Timestamp(ms) => ms.to_be_bytes().to_vec(),
        })
    }
}

/// Convert an integer representation without passing through floating point.
impl TryFrom<&NGValue> for i128 {
    type Error = NGValueCastError;

    fn try_from(value: &NGValue) -> Result<Self, Self::Error> {
        match value {
            NGValue::Int128(v) => Ok(*v),
            NGValue::Int8(v) => Ok(i128::from(*v)),
            NGValue::UInt8(v) => Ok(i128::from(*v)),
            NGValue::Int16(v) => Ok(i128::from(*v)),
            NGValue::UInt16(v) => Ok(i128::from(*v)),
            NGValue::Int32(v) => Ok(i128::from(*v)),
            NGValue::UInt32(v) => Ok(i128::from(*v)),
            NGValue::Int64(v) => Ok(i128::from(*v)),
            NGValue::UInt64(v) => Ok(i128::from(*v)),
            NGValue::String(v) => v
                .parse()
                .map_err(|_| NGValueCastError::ParseError { target: "i128" }),
            NGValue::Binary(v) => {
                let bytes: [u8; 16] =
                    v.as_ref()
                        .try_into()
                        .map_err(|_| NGValueCastError::InvalidBinaryLength {
                            target: "i128",
                            expected: "16",
                            len: v.len(),
                        })?;
                Ok(i128::from_be_bytes(bytes))
            }
            _ => Err(NGValueCastError::TypeMismatch {
                expected: DataType::Int128,
                actual: value.data_type(),
            }),
        }
    }
}

#[cfg(test)]
mod binary_json_tests {
    use super::*;
    use serde_json::Value;
    use std::{
        error::Error,
        io::{Error as IoError, ErrorKind as StdErrorKind, Result as StdResult, Write},
    };

    #[test]
    fn declared_binary_has_one_canonical_representation_even_when_also_base64(
    ) -> Result<(), Box<dyn Error>> {
        for (raw, encoded) in [
            (&[][..], ""),
            (&[0xab][..], "ab"),
            (&[0xab, 0xcd][..], "abcd"),
            (&[0, 0xab, 0xff][..], "00abff"),
            (&[0, 1, 2, 3][..], "00010203"),
        ] {
            let expected = NGValue::Binary(BinaryValue::from(raw));
            assert_eq!(serde_json::to_value(&expected)?, encoded);
            assert_eq!(
                NGValue::try_from_json_scalar(DataType::Binary, &Value::from(encoded)),
                Some(expected)
            );
        }
        for input in [
            "a", "0xab", "ABCD", " abcd", "abcd ", "AAEC/w==", "AQID", "É",
        ] {
            assert!(
                NGValue::try_from_json_scalar(DataType::Binary, &Value::from(input)).is_none(),
                "{input}"
            );
        }
        Ok(())
    }

    struct LimitedWriter {
        bytes: Vec<u8>,
        maximum: usize,
    }
    impl Write for LimitedWriter {
        fn write(&mut self, bytes: &[u8]) -> StdResult<usize> {
            if bytes.len() > self.maximum.saturating_sub(self.bytes.len()) {
                return Err(IoError::other("canonical JSON byte limit"));
            }
            self.bytes.extend_from_slice(bytes);
            Ok(bytes.len())
        }
        fn flush(&mut self) -> StdResult<()> {
            Ok(())
        }
    }

    #[test]
    fn binary_json_preserves_empty_lowercase_octets_and_word_boundaries(
    ) -> Result<(), Box<dyn Error>> {
        for length in [0, 1, 7, 8, 9, 15, 16, 17, 255, 256, 257, 1023, 1024, 1025] {
            for bytes in [
                (0..=u8::MAX).cycle().take(length).collect::<Vec<_>>(),
                vec![0; length],
                vec![0xab; length],
            ] {
                let expected = bytes
                    .iter()
                    .map(|byte| format!("{byte:02x}"))
                    .collect::<String>();
                let value = NGValue::Binary(bytes.into());
                assert_eq!(serde_json::to_string(&value)?, format!("\"{expected}\""));
                assert_eq!(serde_json::to_value(&value)?, Value::String(expected));
                assert_eq!(
                    serde_json::to_value(&value)?,
                    serde_json::from_slice::<Value>(&serde_json::to_vec(&value)?)?
                );
            }
        }
        let sparse = NGValue::Binary(1u64.to_be_bytes().to_vec().into());
        assert_eq!(serde_json::to_string(&sparse)?, "\"0000000000000001\"");
        Ok(())
    }

    #[test]
    fn binary_json_enforces_exact_canonical_limits_including_quotes() -> Result<(), Box<dyn Error>>
    {
        for length in [0, 1, 7, 8, 9, 512, 1025] {
            let value = NGValue::Binary(vec![0xab; length].into());
            let exact = length * 2 + 2;
            let mut writer = LimitedWriter {
                bytes: Vec::new(),
                maximum: exact,
            };
            serde_json::to_writer(&mut writer, &value)?;
            assert_eq!(writer.bytes.len(), exact);
            for maximum in [0, 1, exact - 1] {
                let mut writer = LimitedWriter {
                    bytes: Vec::new(),
                    maximum,
                };
                let error = serde_json::to_writer(&mut writer, &value)
                    .expect_err("quota must reject the complete encoding");
                assert!(error.is_io());
                assert!(writer.bytes.len() <= maximum);
            }
        }
        Ok(())
    }

    #[test]
    fn binary_json_preserves_formatter_io_failures_without_panicking() {
        struct Broken {
            writes: usize,
        }
        impl Write for Broken {
            fn write(&mut self, bytes: &[u8]) -> StdResult<usize> {
                self.writes += 1;
                if self.writes >= 2 {
                    return Err(IoError::new(StdErrorKind::BrokenPipe, "peer closed"));
                }
                Ok(bytes.len())
            }
            fn flush(&mut self) -> StdResult<()> {
                Ok(())
            }
        }
        let value = NGValue::Binary(vec![0xab; 1025].into());
        let error =
            serde_json::to_writer(Broken { writes: 0 }, &value).expect_err("writer is broken");
        assert_eq!(error.io_error_kind(), Some(StdErrorKind::BrokenPipe));
    }
}

#[cfg(test)]
mod wide_integer_tests {
    use super::{DataType, NGValue};
    use serde_json::{Error, Value};
    use std::sync::Arc;

    #[test]
    fn int128_extremes_use_exact_json_strings() -> Result<(), Error> {
        for number in [i128::MIN, i128::MAX, 0, 9_007_199_254_740_993] {
            let value = NGValue::Int128(number);
            let json = Value::String(number.to_string());
            assert_eq!(serde_json::to_value(&value)?, json);
            assert_eq!(
                serde_json::from_slice::<Value>(&serde_json::to_vec(&value)?)?,
                json
            );
            assert_eq!(
                NGValue::try_from_json_scalar(DataType::Int128, &json),
                Some(value.clone())
            );
            assert!(f64::try_from(&value).is_err());
            assert!(f32::try_from(&value).is_err());
        }
        assert!(NGValue::try_from_json_scalar(DataType::Int128, &serde_json::json!(1)).is_none());
        assert!(i128::try_from(&NGValue::Float64(1.0)).is_err());
        Ok(())
    }

    #[test]
    fn wide_integer_json_is_canonical_and_never_accepts_an_untyped_numeric_payload(
    ) -> Result<(), Error> {
        for value in [
            NGValue::Int64(i64::MIN),
            NGValue::Int64(i64::MAX),
            NGValue::Int64(9_007_199_254_740_993),
            NGValue::UInt64(0),
            NGValue::UInt64(u64::MAX),
            NGValue::UInt64(9_007_199_254_740_993),
            NGValue::Int128(i128::MIN),
            NGValue::Int128(i128::MAX),
        ] {
            let encoded = serde_json::to_value(&value)?;
            assert!(encoded.is_string());
            assert_eq!(
                encoded,
                serde_json::from_slice::<Value>(&serde_json::to_vec(&value)?)?
            );
            assert_eq!(
                NGValue::try_from_json_scalar(value.data_type(), &encoded),
                Some(value)
            );
        }
        for kind in [DataType::Int64, DataType::UInt64, DataType::Int128] {
            for invalid in [
                serde_json::json!(1),
                serde_json::json!(1.0),
                serde_json::json!("01"),
                serde_json::json!("+1"),
                serde_json::json!("-0"),
                serde_json::json!(" 1"),
                serde_json::json!("1.0"),
                serde_json::json!("1e3"),
            ] {
                assert!(
                    NGValue::try_from_json_scalar(kind, &invalid).is_none(),
                    "accepted {invalid} as {kind:?}"
                );
            }
        }
        assert!(NGValue::try_from_json_scalar(
            DataType::Int64,
            &serde_json::json!("9223372036854775808")
        )
        .is_none());
        assert!(NGValue::try_from_json_scalar(
            DataType::UInt64,
            &serde_json::json!("18446744073709551616")
        )
        .is_none());
        assert!(
            NGValue::try_from_json_scalar(DataType::UInt64, &serde_json::json!("-1")).is_none()
        );
        assert_eq!(
            NGValue::try_from_json_scalar(
                DataType::String,
                &serde_json::json!("18446744073709551615")
            ),
            Some(NGValue::String(Arc::from("18446744073709551615")))
        );
        Ok(())
    }
}

#[cfg(test)]
mod scalar_json_tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn boolean_json_requires_literal_execution_intent() {
        for expected in [false, true] {
            assert_eq!(
                NGValue::try_from_json_scalar(DataType::Boolean, &json!(expected)),
                Some(NGValue::Boolean(expected))
            );
        }
        for value in [
            json!(0),
            json!(1),
            json!(2),
            json!(-1),
            json!(1.0),
            json!("true"),
            json!(null),
        ] {
            assert!(
                NGValue::try_from_json_scalar(DataType::Boolean, &value).is_none(),
                "a non-boolean JSON token became Boolean execution intent"
            );
        }
    }

    #[test]
    fn timestamp_json_rejects_unsigned_overflow_without_wrapping_the_epoch() {
        for value in [i64::MIN, -1, 0, 1, i64::MAX] {
            assert_eq!(
                NGValue::try_from_json_scalar(DataType::Timestamp, &json!(value.to_string())),
                Some(NGValue::Timestamp(value))
            );
        }
        let maximum = i64::MAX as u64;
        assert_eq!(
            NGValue::try_from_json_scalar(DataType::Timestamp, &json!(maximum.to_string())),
            Some(NGValue::Timestamp(i64::MAX))
        );
        for value in [i64::MIN, -1, 0, 1, i64::MAX] {
            assert!(NGValue::try_from_json_scalar(DataType::Timestamp, &json!(value)).is_none());
            assert_eq!(
                serde_json::to_value(NGValue::Timestamp(value)).ok(),
                Some(json!(value.to_string()))
            );
        }
        for value in [maximum + 1, u64::MAX] {
            assert!(
                NGValue::try_from_json_scalar(DataType::Timestamp, &json!(value.to_string()))
                    .is_none()
            );
            assert!(
                NGValue::try_from_json_scalar(DataType::Timestamp, &json!(value)).is_none(),
                "unsigned timestamp wrapped into a signed epoch"
            );
        }
    }
}
