pub mod binary;
pub mod text;

use self::binary::BinaryValue;
use crate::southward::types::DataType;
use base64::Engine as _;
use bytes::Bytes;
use ng_gateway_runtime::{
    admission::{ByteBudget, ByteLease},
    allocation::BackingOwner,
};
use serde::{Serialize, Serializer};
use std::{
    alloc::Layout,
    borrow::Cow,
    fmt::{self, Display},
    io,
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
    #[error("failed to parse {target} from string: {value}")]
    ParseError { target: &'static str, value: String },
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

/// JSON encoding strategy for binary values.
///
/// This only affects `NGValue::Binary`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum BinaryJsonEncoding {
    /// Encode binary as Base64 string.
    Base64,
    /// Encode binary as hex string.
    ///
    /// This is the **global default** encoding.
    #[default]
    Hex,
}

/// JSON encoding strategy for timestamp values.
///
/// This only affects `NGValue::Timestamp`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum TimestampJsonEncoding {
    /// Encode timestamp as Unix milliseconds (number).
    #[default]
    UnixMs,
    /// Encode timestamp as RFC3339 string (UTC).
    ///
    /// NOTE: This requires conversion to `chrono::DateTime<Utc>` at encoding time.
    Rfc3339Utc,
}

/// JSON encoding options for `NGValue`.
///
/// This is intentionally lightweight and copyable so callers can keep it on stack.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct NGValueJsonOptions {
    /// Binary encoding strategy.
    pub binary: BinaryJsonEncoding,
    /// Timestamp encoding strategy.
    pub timestamp: TimestampJsonEncoding,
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
/// This implementation is intentionally aligned with `NGValue::to_json_value(NGValueJsonOptions::default())`:
/// - `Binary` is encoded as **hex** string
/// - `Int64`, `UInt64` and `Int128` are canonical decimal strings requiring declared type metadata
/// - `Timestamp` is encoded as **Unix milliseconds** number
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
                if v.is_finite() {
                    serializer.serialize_f32(*v)
                } else {
                    serializer.serialize_unit()
                }
            }
            NGValue::Float64(v) => {
                if v.is_finite() {
                    serializer.serialize_f64(*v)
                } else {
                    serializer.serialize_unit()
                }
            }
            NGValue::String(v) => serializer.serialize_str(v.as_ref()),
            NGValue::Binary(v) => serializer.collect_str(&HexOctets(v)),
            NGValue::Timestamp(v) => serializer.serialize_i64(*v),
        }
    }
}

/// Stream canonical lowercase hex so a JSON writer can reject its byte limit
/// before a complete temporary string is allocated. Formatting errors originate
/// only from the formatter, as required by `Display` and streaming serializers.
struct HexOctets<'a>(&'a [u8]);

impl Display for HexOctets<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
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
    /// Receive the original scalar conversion's actual variable payload before it is allocated.
    /// Private Arc/Bytes controls are count-bound infrastructure, not payload byte charges.
    pub fn receive_json_scalar(
        expected: DataType,
        source: &serde_json::Value,
        original: &ByteBudget,
    ) -> io::Result<Option<BackingOwner<Self, ByteLease>>> {
        let mut output = ByteLease::new(original.clone());
        let value = Self::receive_json_scalar_into(expected, source, original, &mut output)?;
        Ok(value.map(|value| BackingOwner::new(value, output)))
    }

    /// Move newly decoded scalar backing into the caller's actual same-domain result sink.
    pub fn receive_json_scalar_into(
        expected: DataType,
        source: &serde_json::Value,
        original: &ByteBudget,
        output: &mut ByteLease,
    ) -> io::Result<Option<Self>> {
        if !output.is_admitted_by(original) {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        let capacity = match (expected, source.as_str()) {
            (DataType::String, Some(text)) => text.len(),
            (DataType::Binary, Some(text)) => {
                let text = text.trim();
                if text.starts_with("0x") || text.starts_with("0X") {
                    text.len().saturating_sub(2) / 2
                } else {
                    text.len()
                        .checked_add(3)
                        .and_then(|n| (n / 4).checked_mul(3))
                        .ok_or(io::ErrorKind::OutOfMemory)?
                }
            }
            _ => 0,
        };
        // Binary's decoded Vec may shrink into its complete Box while the old Vec is live.
        let peak = if expected == DataType::Binary {
            capacity.checked_mul(2).ok_or(io::ErrorKind::OutOfMemory)?
        } else {
            capacity
        };
        let mut backing = original.reserve(peak).ok_or(io::ErrorKind::OutOfMemory)?;
        let Some(value) = Self::try_from_json_scalar(expected, source) else {
            return Ok(None);
        };
        let bytes = match &value {
            Self::String(text) => text.len(),
            Self::Binary(value) => value.len(),
            _ => 0,
        };
        if !backing.shrink_to(bytes) || !output.merge(&mut backing) {
            drop(value);
            return Err(io::ErrorKind::OutOfMemory.into());
        }
        Ok(Some(value))
    }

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
    pub(crate) fn pending_heap_bytes(&self) -> Option<usize> {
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
    #[inline]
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
    #[inline]
    pub fn validate_datatype(&self, expected: DataType) -> bool {
        self.data_type() == expected
    }

    /// Convert this typed value into a `serde_json::Value` for northbound protocols.
    ///
    /// This conversion is intended for encoding stage (northbound plugins) and
    /// should not be used on the hot path inside collectors/snapshots.
    pub fn to_json_value(&self, opts: NGValueJsonOptions) -> serde_json::Value {
        match self {
            NGValue::Boolean(v) => serde_json::Value::Bool(*v),
            NGValue::Int8(v) => serde_json::Value::Number((*v as i64).into()),
            NGValue::UInt8(v) => serde_json::Value::Number((*v as u64).into()),
            NGValue::Int16(v) => serde_json::Value::Number((*v as i64).into()),
            NGValue::UInt16(v) => serde_json::Value::Number((*v as u64).into()),
            NGValue::Int32(v) => serde_json::Value::Number((*v as i64).into()),
            NGValue::UInt32(v) => serde_json::Value::Number((*v as u64).into()),
            NGValue::Int64(v) => serde_json::Value::String(v.to_string()),
            NGValue::Int128(v) => serde_json::Value::String(v.to_string()),
            NGValue::UInt64(v) => serde_json::Value::String(v.to_string()),
            NGValue::Float32(v) => {
                serde_json::Number::from_f64(*v as f64).map_or(serde_json::Value::Null, Into::into)
            }
            NGValue::Float64(v) => {
                serde_json::Number::from_f64(*v).map_or(serde_json::Value::Null, Into::into)
            }
            NGValue::String(v) => serde_json::Value::String(v.to_string()),
            NGValue::Binary(v) => {
                let s = match opts.binary {
                    BinaryJsonEncoding::Base64 => {
                        base64::engine::general_purpose::STANDARD.encode(v.as_ref())
                    }
                    BinaryJsonEncoding::Hex => hex::encode(v.as_ref()),
                };
                serde_json::Value::String(s)
            }
            NGValue::Timestamp(v) => match opts.timestamp {
                TimestampJsonEncoding::UnixMs => serde_json::Value::Number((*v).into()),
                TimestampJsonEncoding::Rfc3339Utc => {
                    // Avoid panicking on out-of-range timestamp by falling back to number.
                    match chrono::DateTime::<chrono::Utc>::from_timestamp_millis(*v) {
                        Some(dt) => serde_json::Value::String(dt.to_rfc3339()),
                        None => serde_json::Value::Number((*v).into()),
                    }
                }
            },
        }
    }

    /// Try to convert a JSON scalar into a strongly-typed `NGValue` with an expected `DataType`.
    ///
    /// JSON ingress uses this conversion only at its typed encoding boundary.
    ///
    /// # Rules
    /// - Strict: no implicit allocations for non-string inputs (e.g. a number will NOT be
    ///   converted into `NGValue::String`)
    /// - Strict: arrays/objects are rejected (return `None`)
    /// - Numeric conversions perform range checks for the target integer width
    /// - Boolean requires a literal JSON Boolean; numeric truthiness is forbidden
    /// - Numeric timestamps must fit signed Unix milliseconds without wrapping
    ///
    /// # Performance
    /// - Intended to be used on the encoding boundary only (not inside core snapshot/update hot loops)
    /// - For true zero-allocation hot paths, drivers should produce `NGValue` directly.
    #[inline]
    pub fn try_from_json_scalar(expected: DataType, v: &serde_json::Value) -> Option<Self> {
        match expected {
            DataType::Boolean => v.as_bool().map(NGValue::Boolean),
            DataType::Int8 => v
                .as_i64()
                .and_then(|n| i8::try_from(n).ok())
                .map(NGValue::Int8),
            DataType::UInt8 => v
                .as_u64()
                .and_then(|n| u8::try_from(n).ok())
                .map(NGValue::UInt8),
            DataType::Int16 => v
                .as_i64()
                .and_then(|n| i16::try_from(n).ok())
                .map(NGValue::Int16),
            DataType::UInt16 => v
                .as_u64()
                .and_then(|n| u16::try_from(n).ok())
                .map(NGValue::UInt16),
            DataType::Int32 => v
                .as_i64()
                .and_then(|n| i32::try_from(n).ok())
                .map(NGValue::Int32),
            DataType::UInt32 => v
                .as_u64()
                .and_then(|n| u32::try_from(n).ok())
                .map(NGValue::UInt32),
            DataType::Int64 => canonical_decimal(v).map(NGValue::Int64),
            DataType::Int128 => canonical_decimal(v).map(NGValue::Int128),
            DataType::UInt64 => canonical_decimal(v).map(NGValue::UInt64),
            DataType::Float32 => v.as_f64().and_then(|number| {
                let value = number as f32;
                value.is_finite().then_some(NGValue::Float32(value))
            }),
            DataType::Float64 => v.as_f64().map(NGValue::Float64),
            DataType::String => v.as_str().map(|s| NGValue::String(Arc::<str>::from(s))),
            DataType::Binary => {
                let s = v.as_str()?;
                let st = s.trim();
                // Prefer hex with 0x prefix (common in industrial drivers).
                let bytes = if st.starts_with("0x") || st.starts_with("0X") {
                    let hex = &st[2..];
                    if hex.is_empty() {
                        Vec::new()
                    } else {
                        hex::decode(hex).ok()?
                    }
                } else {
                    // Fallback: base64
                    base64::engine::general_purpose::STANDARD.decode(st).ok()?
                };
                Some(NGValue::Binary(BinaryValue::from(bytes)))
            }
            DataType::Timestamp => {
                if let Some(i) = v.as_i64() {
                    return Some(NGValue::Timestamp(i));
                }
                if let Some(u) = v.as_u64() {
                    return i64::try_from(u).ok().map(NGValue::Timestamp);
                }
                if let Some(s) = v.as_str() {
                    if let Ok(dt) = chrono::DateTime::parse_from_rfc3339(s.trim()) {
                        return Some(NGValue::Timestamp(dt.timestamp_millis()));
                    }
                }
                None
            }
        }
    }
}

/// Decode only an explicitly typed canonical decimal representation, never guess a string's type.
fn canonical_decimal<T: FromStr + Display>(value: &serde_json::Value) -> Option<T> {
    let text = value.as_str()?;
    let parsed = text.parse::<T>().ok()?;
    (parsed.to_string() == text).then_some(parsed)
}

// === Best-practice cast APIs for protocol codecs ===
//
// Policy:
// - Integer targets accept integer/float inputs; floats are rounded (`round()`).
// - Boolean is strict: only `NGValue::Boolean` is accepted (no implicit numeric mapping).
#[inline]
fn parse_bool_from_str(s: &str) -> Option<bool> {
    let st = s.trim().to_ascii_lowercase();
    match st.as_str() {
        "true" | "1" | "on" | "yes" | "y" | "t" => Some(true),
        "false" | "0" | "off" | "no" | "n" | "f" => Some(false),
        _ => None,
    }
}

#[inline]
fn binary_len_err(target: &'static str, expected: &'static str, len: usize) -> NGValueCastError {
    NGValueCastError::InvalidBinaryLength {
        target,
        expected,
        len,
    }
}

#[inline]
fn binary_to_u8(b: &[u8], target: &'static str) -> Result<u8, NGValueCastError> {
    if !b.is_empty() {
        Ok(b[0])
    } else {
        Err(binary_len_err(target, "1", b.len()))
    }
}

#[inline]
fn binary_to_i8(b: &[u8], target: &'static str) -> Result<i8, NGValueCastError> {
    if !b.is_empty() {
        Ok(i8::from_be_bytes([b[0]]))
    } else {
        Err(binary_len_err(target, "1", b.len()))
    }
}

#[inline]
fn binary_to_i16_be(b: &[u8], target: &'static str) -> Result<i16, NGValueCastError> {
    if b.len() >= 2 {
        Ok(i16::from_be_bytes([b[0], b[1]]))
    } else {
        Err(binary_len_err(target, "2", b.len()))
    }
}

#[inline]
fn binary_to_i32_be(b: &[u8], target: &'static str) -> Result<i32, NGValueCastError> {
    if b.len() >= 4 {
        Ok(i32::from_be_bytes([b[0], b[1], b[2], b[3]]))
    } else {
        Err(binary_len_err(target, "4", b.len()))
    }
}

#[inline]
fn binary_to_i64_be(b: &[u8], target: &'static str) -> Result<i64, NGValueCastError> {
    if b.len() >= 8 {
        Ok(i64::from_be_bytes([
            b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7],
        ]))
    } else {
        Err(binary_len_err(target, "8", b.len()))
    }
}

#[inline]
fn binary_to_u16_be(b: &[u8], target: &'static str) -> Result<u16, NGValueCastError> {
    if b.len() >= 2 {
        Ok(u16::from_be_bytes([b[0], b[1]]))
    } else {
        Err(binary_len_err(target, "2", b.len()))
    }
}

#[inline]
fn binary_to_u32_be(b: &[u8], target: &'static str) -> Result<u32, NGValueCastError> {
    if b.len() >= 4 {
        Ok(u32::from_be_bytes([b[0], b[1], b[2], b[3]]))
    } else {
        Err(binary_len_err(target, "4", b.len()))
    }
}

#[inline]
fn binary_to_u64_be(b: &[u8], target: &'static str) -> Result<u64, NGValueCastError> {
    if b.len() >= 8 {
        Ok(u64::from_be_bytes([
            b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7],
        ]))
    } else {
        Err(binary_len_err(target, "8", b.len()))
    }
}

#[inline]
fn parse_f64_from_str(target: &'static str, s: &str) -> Result<f64, NGValueCastError> {
    let st = s.trim();
    if st.is_empty() {
        return Err(NGValueCastError::ParseError {
            target,
            value: st.to_string(),
        });
    }

    // Support common "0x..." hex integers (e.g. configs / PLC parameters).
    let parsed = if let Some(hex) = st.strip_prefix("0x").or(st.strip_prefix("0X")) {
        let n = u64::from_str_radix(hex.trim(), 16).map_err(|_| NGValueCastError::ParseError {
            target,
            value: st.to_string(),
        })?;
        n as f64
    } else {
        st.parse::<f64>()
            .map_err(|_| NGValueCastError::ParseError {
                target,
                value: st.to_string(),
            })?
    };

    if !parsed.is_finite() {
        return Err(NGValueCastError::NotFinite);
    }
    Ok(parsed)
}

#[inline]
fn parse_i64_from_str(target: &'static str, s: &str) -> Result<i64, NGValueCastError> {
    let st = s.trim();
    if st.is_empty() {
        return Err(NGValueCastError::ParseError {
            target,
            value: st.to_string(),
        });
    }

    // Fast path: decimal integer.
    if let Ok(n) = st.parse::<i64>() {
        return Ok(n);
    }

    // Hex integer, allow +/-0x...
    let (sign, rest) = match st.as_bytes().first().copied() {
        Some(b'+') => (1i128, &st[1..]),
        Some(b'-') => (-1i128, &st[1..]),
        _ => (1i128, st),
    };
    if let Some(hex) = rest.strip_prefix("0x").or(rest.strip_prefix("0X")) {
        let u = u64::from_str_radix(hex.trim(), 16).map_err(|_| NGValueCastError::ParseError {
            target,
            value: st.to_string(),
        })? as i128;
        let signed = sign * u;
        if signed < i64::MIN as i128 || signed > i64::MAX as i128 {
            return Err(NGValueCastError::OutOfRange { target });
        }
        return Ok(signed as i64);
    }

    // Fallback: parse float then apply the same rounding policy as float->int casts.
    let f = parse_f64_from_str(target, st)?;
    let r = f.round();
    if r < i64::MIN as f64 || r > i64::MAX as f64 {
        return Err(NGValueCastError::OutOfRange { target });
    }
    Ok(r as i64)
}

#[inline]
fn parse_u64_from_str(target: &'static str, s: &str) -> Result<u64, NGValueCastError> {
    let st = s.trim();
    if st.is_empty() {
        return Err(NGValueCastError::ParseError {
            target,
            value: st.to_string(),
        });
    }

    // Fast path: decimal integer.
    if let Ok(n) = st.parse::<u64>() {
        return Ok(n);
    }

    // Hex integer (no sign for u64).
    if let Some(hex) = st.strip_prefix("0x").or(st.strip_prefix("0X")) {
        return u64::from_str_radix(hex.trim(), 16).map_err(|_| NGValueCastError::ParseError {
            target,
            value: st.to_string(),
        });
    }

    // Fallback: parse float then apply rounding.
    let f = parse_f64_from_str(target, st)?;
    let r = f.round();
    if r < 0.0 || r > u64::MAX as f64 {
        return Err(NGValueCastError::OutOfRange { target });
    }
    Ok(r as u64)
}

impl TryFrom<&NGValue> for bool {
    type Error = NGValueCastError;

    #[inline]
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
            NGValue::String(s) => {
                parse_bool_from_str(s.as_ref()).ok_or(NGValueCastError::ParseError {
                    target: "bool",
                    value: s.to_string(),
                })
            }
            // Binary: treat as raw bytes, not UTF-8 digits.
            // - empty => false
            // - any non-zero byte => true
            NGValue::Binary(b) => Ok(b.as_ref().iter().any(|x| *x != 0)),
        }
    }
}

impl TryFrom<&NGValue> for i8 {
    type Error = NGValueCastError;

    #[inline]
    fn try_from(v: &NGValue) -> Result<Self, Self::Error> {
        match v {
            NGValue::Int128(x) => {
                i8::try_from(*x).map_err(|_| NGValueCastError::OutOfRange { target: "i8" })
            }
            NGValue::Boolean(x) => Ok(if *x { 1 } else { 0 }),
            NGValue::Int8(x) => Ok(*x),
            NGValue::UInt8(x) => {
                i8::try_from(*x).map_err(|_| NGValueCastError::OutOfRange { target: "i8" })
            }
            NGValue::Int16(x) => {
                i8::try_from(*x).map_err(|_| NGValueCastError::OutOfRange { target: "i8" })
            }
            NGValue::UInt16(x) => {
                i8::try_from(*x).map_err(|_| NGValueCastError::OutOfRange { target: "i8" })
            }
            NGValue::Int32(x) => {
                i8::try_from(*x).map_err(|_| NGValueCastError::OutOfRange { target: "i8" })
            }
            NGValue::UInt32(x) => {
                i8::try_from(*x).map_err(|_| NGValueCastError::OutOfRange { target: "i8" })
            }
            NGValue::Int64(x) => {
                i8::try_from(*x).map_err(|_| NGValueCastError::OutOfRange { target: "i8" })
            }
            NGValue::UInt64(x) => {
                i8::try_from(*x).map_err(|_| NGValueCastError::OutOfRange { target: "i8" })
            }
            NGValue::Float32(x) => {
                let r = (*x as f64).round();
                if !r.is_finite() {
                    return Err(NGValueCastError::NotFinite);
                }
                if r >= i8::MIN as f64 && r <= i8::MAX as f64 {
                    Ok(r as i8)
                } else {
                    Err(NGValueCastError::OutOfRange { target: "i8" })
                }
            }
            NGValue::Float64(x) => {
                let r = x.round();
                if !r.is_finite() {
                    return Err(NGValueCastError::NotFinite);
                }
                if r >= i8::MIN as f64 && r <= i8::MAX as f64 {
                    Ok(r as i8)
                } else {
                    Err(NGValueCastError::OutOfRange { target: "i8" })
                }
            }
            NGValue::Timestamp(ms) => {
                i8::try_from(*ms).map_err(|_| NGValueCastError::OutOfRange { target: "i8" })
            }
            NGValue::String(s) => {
                let n = parse_i64_from_str("i8", s.as_ref())?;
                i8::try_from(n).map_err(|_| NGValueCastError::OutOfRange { target: "i8" })
            }
            NGValue::Binary(b) => binary_to_i8(b, "i8"),
        }
    }
}

impl TryFrom<&NGValue> for u8 {
    type Error = NGValueCastError;

    #[inline]
    fn try_from(v: &NGValue) -> Result<Self, Self::Error> {
        match v {
            NGValue::Int128(x) => {
                u8::try_from(*x).map_err(|_| NGValueCastError::OutOfRange { target: "u8" })
            }
            NGValue::Boolean(x) => {
                if *x {
                    Ok(1)
                } else {
                    Ok(0)
                }
            }
            NGValue::UInt8(x) => Ok(*x),
            NGValue::Int8(x) => {
                u8::try_from(*x).map_err(|_| NGValueCastError::OutOfRange { target: "u8" })
            }
            NGValue::UInt16(x) => {
                u8::try_from(*x).map_err(|_| NGValueCastError::OutOfRange { target: "u8" })
            }
            NGValue::Int16(x) => {
                u8::try_from(*x).map_err(|_| NGValueCastError::OutOfRange { target: "u8" })
            }
            NGValue::UInt32(x) => {
                u8::try_from(*x).map_err(|_| NGValueCastError::OutOfRange { target: "u8" })
            }
            NGValue::Int32(x) => {
                u8::try_from(*x).map_err(|_| NGValueCastError::OutOfRange { target: "u8" })
            }
            NGValue::UInt64(x) => {
                u8::try_from(*x).map_err(|_| NGValueCastError::OutOfRange { target: "u8" })
            }
            NGValue::Int64(x) => {
                u8::try_from(*x).map_err(|_| NGValueCastError::OutOfRange { target: "u8" })
            }
            NGValue::Float32(x) => {
                let r = (*x as f64).round();
                if !r.is_finite() {
                    return Err(NGValueCastError::NotFinite);
                }
                if r >= 0.0 && r <= u8::MAX as f64 {
                    Ok(r as u8)
                } else {
                    Err(NGValueCastError::OutOfRange { target: "u8" })
                }
            }
            NGValue::Float64(x) => {
                let r = x.round();
                if !r.is_finite() {
                    return Err(NGValueCastError::NotFinite);
                }
                if r >= 0.0 && r <= u8::MAX as f64 {
                    Ok(r as u8)
                } else {
                    Err(NGValueCastError::OutOfRange { target: "u8" })
                }
            }
            NGValue::Timestamp(ms) => {
                u8::try_from(*ms).map_err(|_| NGValueCastError::OutOfRange { target: "u8" })
            }
            NGValue::String(s) => {
                let n = parse_u64_from_str("u8", s.as_ref())?;
                u8::try_from(n).map_err(|_| NGValueCastError::OutOfRange { target: "u8" })
            }
            NGValue::Binary(b) => binary_to_u8(b, "u8"),
        }
    }
}

impl TryFrom<&NGValue> for u16 {
    type Error = NGValueCastError;

    #[inline]
    fn try_from(v: &NGValue) -> Result<Self, Self::Error> {
        match v {
            NGValue::Int128(x) => {
                u16::try_from(*x).map_err(|_| NGValueCastError::OutOfRange { target: "u16" })
            }
            NGValue::Boolean(x) => Ok(if *x { 1 } else { 0 }),
            NGValue::UInt16(x) => Ok(*x),
            NGValue::UInt8(x) => Ok(*x as u16),
            NGValue::Int8(x) => {
                u16::try_from(*x).map_err(|_| NGValueCastError::OutOfRange { target: "u16" })
            }
            NGValue::Int16(x) => {
                u16::try_from(*x).map_err(|_| NGValueCastError::OutOfRange { target: "u16" })
            }
            NGValue::Int32(x) => {
                u16::try_from(*x).map_err(|_| NGValueCastError::OutOfRange { target: "u16" })
            }
            NGValue::UInt32(x) => {
                u16::try_from(*x).map_err(|_| NGValueCastError::OutOfRange { target: "u16" })
            }
            NGValue::Int64(x) => {
                u16::try_from(*x).map_err(|_| NGValueCastError::OutOfRange { target: "u16" })
            }
            NGValue::UInt64(x) => {
                u16::try_from(*x).map_err(|_| NGValueCastError::OutOfRange { target: "u16" })
            }
            NGValue::Float32(x) => {
                let r = (*x as f64).round();
                if !r.is_finite() {
                    return Err(NGValueCastError::NotFinite);
                }
                if r >= 0.0 && r <= u16::MAX as f64 {
                    Ok(r as u16)
                } else {
                    Err(NGValueCastError::OutOfRange { target: "u16" })
                }
            }
            NGValue::Float64(x) => {
                let r = x.round();
                if !r.is_finite() {
                    return Err(NGValueCastError::NotFinite);
                }
                if r >= 0.0 && r <= u16::MAX as f64 {
                    Ok(r as u16)
                } else {
                    Err(NGValueCastError::OutOfRange { target: "u16" })
                }
            }
            NGValue::Timestamp(ms) => {
                u16::try_from(*ms).map_err(|_| NGValueCastError::OutOfRange { target: "u16" })
            }
            NGValue::String(s) => {
                let n = parse_u64_from_str("u16", s.as_ref())?;
                u16::try_from(n).map_err(|_| NGValueCastError::OutOfRange { target: "u16" })
            }
            NGValue::Binary(b) => binary_to_u16_be(b, "u16"),
        }
    }
}

impl TryFrom<&NGValue> for i16 {
    type Error = NGValueCastError;

    #[inline]
    fn try_from(v: &NGValue) -> Result<Self, Self::Error> {
        match v {
            NGValue::Int128(x) => {
                i16::try_from(*x).map_err(|_| NGValueCastError::OutOfRange { target: "i16" })
            }
            NGValue::Boolean(x) => {
                if *x {
                    Ok(1)
                } else {
                    Ok(0)
                }
            }
            NGValue::Int16(x) => Ok(*x),
            NGValue::Int8(x) => Ok(*x as i16),
            NGValue::UInt8(x) => Ok(*x as i16),
            NGValue::UInt16(x) => {
                i16::try_from(*x).map_err(|_| NGValueCastError::OutOfRange { target: "i16" })
            }
            NGValue::Int32(x) => {
                i16::try_from(*x).map_err(|_| NGValueCastError::OutOfRange { target: "i16" })
            }
            NGValue::UInt32(x) => {
                i16::try_from(*x).map_err(|_| NGValueCastError::OutOfRange { target: "i16" })
            }
            NGValue::Int64(x) => {
                i16::try_from(*x).map_err(|_| NGValueCastError::OutOfRange { target: "i16" })
            }
            NGValue::UInt64(x) => {
                i16::try_from(*x).map_err(|_| NGValueCastError::OutOfRange { target: "i16" })
            }
            NGValue::Float32(x) => {
                let r = (*x as f64).round();
                if !r.is_finite() {
                    return Err(NGValueCastError::NotFinite);
                }
                if r >= i16::MIN as f64 && r <= i16::MAX as f64 {
                    Ok(r as i16)
                } else {
                    Err(NGValueCastError::OutOfRange { target: "i16" })
                }
            }
            NGValue::Float64(x) => {
                let r = x.round();
                if !r.is_finite() {
                    return Err(NGValueCastError::NotFinite);
                }
                if r >= i16::MIN as f64 && r <= i16::MAX as f64 {
                    Ok(r as i16)
                } else {
                    Err(NGValueCastError::OutOfRange { target: "i16" })
                }
            }
            NGValue::Timestamp(ms) => {
                i16::try_from(*ms).map_err(|_| NGValueCastError::OutOfRange { target: "i16" })
            }
            NGValue::String(s) => {
                let n = parse_i64_from_str("i16", s.as_ref())?;
                i16::try_from(n).map_err(|_| NGValueCastError::OutOfRange { target: "i16" })
            }
            NGValue::Binary(b) => binary_to_i16_be(b, "i16"),
        }
    }
}

impl TryFrom<&NGValue> for i32 {
    type Error = NGValueCastError;

    #[inline]
    fn try_from(v: &NGValue) -> Result<Self, Self::Error> {
        match v {
            NGValue::Int128(x) => {
                i32::try_from(*x).map_err(|_| NGValueCastError::OutOfRange { target: "i32" })
            }
            NGValue::Boolean(x) => {
                if *x {
                    Ok(1)
                } else {
                    Ok(0)
                }
            }
            NGValue::Int32(x) => Ok(*x),
            NGValue::Int16(x) => Ok(*x as i32),
            NGValue::Int8(x) => Ok(*x as i32),
            NGValue::UInt8(x) => Ok(*x as i32),
            NGValue::UInt16(x) => Ok(*x as i32),
            NGValue::UInt32(x) => {
                i32::try_from(*x).map_err(|_| NGValueCastError::OutOfRange { target: "i32" })
            }
            NGValue::Int64(x) => {
                i32::try_from(*x).map_err(|_| NGValueCastError::OutOfRange { target: "i32" })
            }
            NGValue::UInt64(x) => {
                i32::try_from(*x).map_err(|_| NGValueCastError::OutOfRange { target: "i32" })
            }
            NGValue::Float32(x) => {
                let r = (*x as f64).round();
                if !r.is_finite() {
                    return Err(NGValueCastError::NotFinite);
                }
                if r >= i32::MIN as f64 && r <= i32::MAX as f64 {
                    Ok(r as i32)
                } else {
                    Err(NGValueCastError::OutOfRange { target: "i32" })
                }
            }
            NGValue::Float64(x) => {
                let r = x.round();
                if !r.is_finite() {
                    return Err(NGValueCastError::NotFinite);
                }
                if r >= i32::MIN as f64 && r <= i32::MAX as f64 {
                    Ok(r as i32)
                } else {
                    Err(NGValueCastError::OutOfRange { target: "i32" })
                }
            }
            NGValue::Timestamp(ms) => {
                i32::try_from(*ms).map_err(|_| NGValueCastError::OutOfRange { target: "i32" })
            }
            NGValue::String(s) => {
                let n = parse_i64_from_str("i32", s.as_ref())?;
                i32::try_from(n).map_err(|_| NGValueCastError::OutOfRange { target: "i32" })
            }
            NGValue::Binary(b) => binary_to_i32_be(b, "i32"),
        }
    }
}

impl TryFrom<&NGValue> for u32 {
    type Error = NGValueCastError;

    #[inline]
    fn try_from(v: &NGValue) -> Result<Self, Self::Error> {
        match v {
            NGValue::Int128(x) => {
                u32::try_from(*x).map_err(|_| NGValueCastError::OutOfRange { target: "u32" })
            }
            NGValue::Boolean(x) => Ok(if *x { 1 } else { 0 }),
            NGValue::UInt32(x) => Ok(*x),
            NGValue::UInt16(x) => Ok(*x as u32),
            NGValue::UInt8(x) => Ok(*x as u32),
            NGValue::Int8(x) => {
                u32::try_from(*x).map_err(|_| NGValueCastError::OutOfRange { target: "u32" })
            }
            NGValue::Int16(x) => {
                u32::try_from(*x).map_err(|_| NGValueCastError::OutOfRange { target: "u32" })
            }
            NGValue::Int32(x) => {
                u32::try_from(*x).map_err(|_| NGValueCastError::OutOfRange { target: "u32" })
            }
            NGValue::Int64(x) => {
                u32::try_from(*x).map_err(|_| NGValueCastError::OutOfRange { target: "u32" })
            }
            NGValue::UInt64(x) => {
                u32::try_from(*x).map_err(|_| NGValueCastError::OutOfRange { target: "u32" })
            }
            NGValue::Float32(x) => {
                let r = (*x as f64).round();
                if !r.is_finite() {
                    return Err(NGValueCastError::NotFinite);
                }
                if r >= 0.0 && r <= u32::MAX as f64 {
                    Ok(r as u32)
                } else {
                    Err(NGValueCastError::OutOfRange { target: "u32" })
                }
            }
            NGValue::Float64(x) => {
                let r = x.round();
                if !r.is_finite() {
                    return Err(NGValueCastError::NotFinite);
                }
                if r >= 0.0 && r <= u32::MAX as f64 {
                    Ok(r as u32)
                } else {
                    Err(NGValueCastError::OutOfRange { target: "u32" })
                }
            }
            NGValue::Timestamp(ms) => {
                u32::try_from(*ms).map_err(|_| NGValueCastError::OutOfRange { target: "u32" })
            }
            NGValue::String(s) => {
                let n = parse_u64_from_str("u32", s.as_ref())?;
                u32::try_from(n).map_err(|_| NGValueCastError::OutOfRange { target: "u32" })
            }
            NGValue::Binary(b) => binary_to_u32_be(b, "u32"),
        }
    }
}

impl TryFrom<&NGValue> for i64 {
    type Error = NGValueCastError;

    #[inline]
    fn try_from(v: &NGValue) -> Result<Self, Self::Error> {
        match v {
            NGValue::Int128(x) => {
                i64::try_from(*x).map_err(|_| NGValueCastError::OutOfRange { target: "i64" })
            }
            NGValue::Boolean(x) => {
                if *x {
                    Ok(1)
                } else {
                    Ok(0)
                }
            }
            NGValue::Int64(x) => Ok(*x),
            NGValue::Int32(x) => Ok(*x as i64),
            NGValue::Int16(x) => Ok(*x as i64),
            NGValue::Int8(x) => Ok(*x as i64),
            NGValue::UInt8(x) => Ok(*x as i64),
            NGValue::UInt16(x) => Ok(*x as i64),
            NGValue::UInt32(x) => Ok(*x as i64),
            NGValue::UInt64(x) => {
                i64::try_from(*x).map_err(|_| NGValueCastError::OutOfRange { target: "i64" })
            }
            NGValue::Float32(x) => {
                let r = (*x as f64).round();
                if !r.is_finite() {
                    return Err(NGValueCastError::NotFinite);
                }
                if r >= i64::MIN as f64 && r <= i64::MAX as f64 {
                    Ok(r as i64)
                } else {
                    Err(NGValueCastError::OutOfRange { target: "i64" })
                }
            }
            NGValue::Float64(x) => {
                let r = x.round();
                if !r.is_finite() {
                    return Err(NGValueCastError::NotFinite);
                }
                if r >= i64::MIN as f64 && r <= i64::MAX as f64 {
                    Ok(r as i64)
                } else {
                    Err(NGValueCastError::OutOfRange { target: "i64" })
                }
            }
            NGValue::Timestamp(ms) => Ok(*ms),
            NGValue::String(s) => parse_i64_from_str("i64", s.as_ref()),
            NGValue::Binary(b) => binary_to_i64_be(b, "i64"),
        }
    }
}

impl TryFrom<&NGValue> for u64 {
    type Error = NGValueCastError;

    #[inline]
    fn try_from(v: &NGValue) -> Result<Self, Self::Error> {
        match v {
            NGValue::Int128(x) => {
                u64::try_from(*x).map_err(|_| NGValueCastError::OutOfRange { target: "u64" })
            }
            NGValue::Boolean(x) => {
                if *x {
                    Ok(1)
                } else {
                    Ok(0)
                }
            }
            NGValue::UInt64(x) => Ok(*x),
            NGValue::UInt32(x) => Ok(*x as u64),
            NGValue::UInt16(x) => Ok(*x as u64),
            NGValue::UInt8(x) => Ok(*x as u64),
            NGValue::Int8(x) => {
                u64::try_from(*x).map_err(|_| NGValueCastError::OutOfRange { target: "u64" })
            }
            NGValue::Int16(x) => {
                u64::try_from(*x).map_err(|_| NGValueCastError::OutOfRange { target: "u64" })
            }
            NGValue::Int32(x) => {
                u64::try_from(*x).map_err(|_| NGValueCastError::OutOfRange { target: "u64" })
            }
            NGValue::Int64(x) => {
                u64::try_from(*x).map_err(|_| NGValueCastError::OutOfRange { target: "u64" })
            }
            NGValue::Float32(x) => {
                let r = (*x as f64).round();
                if !r.is_finite() {
                    return Err(NGValueCastError::NotFinite);
                }
                if r >= 0.0 && r <= u64::MAX as f64 {
                    Ok(r as u64)
                } else {
                    Err(NGValueCastError::OutOfRange { target: "u64" })
                }
            }
            NGValue::Float64(x) => {
                let r = x.round();
                if !r.is_finite() {
                    return Err(NGValueCastError::NotFinite);
                }
                if r >= 0.0 && r <= u64::MAX as f64 {
                    Ok(r as u64)
                } else {
                    Err(NGValueCastError::OutOfRange { target: "u64" })
                }
            }
            NGValue::Timestamp(ms) => {
                u64::try_from(*ms).map_err(|_| NGValueCastError::OutOfRange { target: "u64" })
            }
            NGValue::String(s) => parse_u64_from_str("u64", s.as_ref()),
            NGValue::Binary(b) => binary_to_u64_be(b, "u64"),
        }
    }
}

impl TryFrom<&NGValue> for f64 {
    type Error = NGValueCastError;

    #[inline]
    fn try_from(v: &NGValue) -> Result<Self, Self::Error> {
        let f = match v {
            NGValue::Boolean(x) => {
                if *x {
                    1.0
                } else {
                    0.0
                }
            }
            NGValue::Int8(x) => *x as f64,
            NGValue::UInt8(x) => *x as f64,
            NGValue::Int16(x) => *x as f64,
            NGValue::UInt16(x) => *x as f64,
            NGValue::Int32(x) => *x as f64,
            NGValue::UInt32(x) => *x as f64,
            NGValue::Int64(x) => *x as f64,
            NGValue::Int128(_) => {
                return Err(NGValueCastError::TypeMismatch {
                    expected: DataType::Float64,
                    actual: DataType::Int128,
                })
            }
            NGValue::UInt64(x) => *x as f64,
            NGValue::Float32(x) => *x as f64,
            NGValue::Float64(x) => *x,
            NGValue::Timestamp(ms) => *ms as f64,
            NGValue::String(s) => parse_f64_from_str("f64", s.as_ref())?,
            NGValue::Binary(b) => match b.len() {
                4 => {
                    let f = f32::from_be_bytes([b[0], b[1], b[2], b[3]]);
                    f as f64
                }
                8 => f64::from_be_bytes([b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7]]),
                other => return Err(binary_len_err("f64", "4 or 8", other)),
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

    #[inline]
    fn try_from(v: &NGValue) -> Result<Self, Self::Error> {
        let f = f64::try_from(v)?;
        // f64::try_from already checks NotFinite
        if f < f32::MIN as f64 || f > f32::MAX as f64 {
            return Err(NGValueCastError::OutOfRange { target: "f32" });
        }
        Ok(f as f32)
    }
}

impl TryFrom<&NGValue> for String {
    type Error = NGValueCastError;

    #[inline]
    fn try_from(v: &NGValue) -> Result<Self, Self::Error> {
        match v {
            NGValue::String(s) => Ok(s.to_string()),
            NGValue::Binary(b) => Ok(base64::engine::general_purpose::STANDARD.encode(b.as_ref())),
            NGValue::Timestamp(ms) => {
                match chrono::DateTime::<chrono::Utc>::from_timestamp_millis(*ms) {
                    Some(dt) => Ok(dt.to_rfc3339()),
                    None => Ok(ms.to_string()),
                }
            }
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

    #[inline]
    fn try_from(v: &'a NGValue) -> Result<Self, Self::Error> {
        Ok(match v {
            NGValue::String(s) => Cow::Borrowed(s.as_ref()),
            NGValue::Binary(b) => {
                Cow::Owned(base64::engine::general_purpose::STANDARD.encode(b.as_ref()))
            }
            NGValue::Timestamp(ms) => {
                match chrono::DateTime::<chrono::Utc>::from_timestamp_millis(*ms) {
                    Some(dt) => Cow::Owned(dt.to_rfc3339()),
                    None => Cow::Owned(ms.to_string()),
                }
            }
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
    #[inline]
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
    #[inline]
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
    #[inline]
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
    #[inline]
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
            NGValue::String(v) => v.parse().map_err(|_| NGValueCastError::ParseError {
                target: "i128",
                value: v.to_string(),
            }),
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
    use std::{
        error::Error,
        io::{self, Write},
    };

    struct LimitedWriter {
        bytes: Vec<u8>,
        maximum: usize,
    }
    impl Write for LimitedWriter {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            if bytes.len() > self.maximum.saturating_sub(self.bytes.len()) {
                return Err(io::Error::other("canonical JSON byte limit"));
            }
            self.bytes.extend_from_slice(bytes);
            Ok(bytes.len())
        }
        fn flush(&mut self) -> io::Result<()> {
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
                assert_eq!(
                    serde_json::to_value(&value)?,
                    serde_json::Value::String(expected)
                );
                assert_eq!(
                    serde_json::to_value(&value)?,
                    value.to_json_value(NGValueJsonOptions::default())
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
            fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
                self.writes += 1;
                if self.writes >= 2 {
                    return Err(io::Error::new(io::ErrorKind::BrokenPipe, "peer closed"));
                }
                Ok(bytes.len())
            }
            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }
        let value = NGValue::Binary(vec![0xab; 1025].into());
        let error =
            serde_json::to_writer(Broken { writes: 0 }, &value).expect_err("writer is broken");
        assert_eq!(error.io_error_kind(), Some(io::ErrorKind::BrokenPipe));
    }
}

#[cfg(test)]
mod wide_integer_tests {
    use super::{NGValue, NGValueJsonOptions};
    use crate::{
        southward::{codec::ValueCodec, types::DataType},
        transform::Transform,
    };
    use std::sync::Arc;

    #[test]
    fn int128_identity_is_exact_and_transforms_are_rejected(
    ) -> Result<(), crate::error::DriverError> {
        let value = NGValue::Int128(i128::MAX);
        assert_eq!(
            ValueCodec::wire_to_logical_value(
                &value,
                DataType::Int128,
                DataType::Int128,
                &Transform::default()
            )?,
            value
        );
        assert_eq!(
            ValueCodec::coerce_u64_to_value(u64::MAX, DataType::Int128, &Transform::default()),
            Some(NGValue::Int128(i128::from(u64::MAX)))
        );
        let transform = Transform {
            transform_scale: Some(2.0),
            ..Transform::default()
        };
        assert!(ValueCodec::wire_to_logical_value(
            &value,
            DataType::Int128,
            DataType::Int128,
            &transform
        )
        .is_err());
        assert!(ValueCodec::logical_to_wire_value(
            &value,
            DataType::Int128,
            DataType::Float64,
            &Transform::default()
        )
        .is_err());
        assert!(
            ValueCodec::coerce_f64_to_value(1.0, DataType::Int128, &Transform::default()).is_none()
        );
        Ok(())
    }

    #[test]
    fn int128_extremes_use_exact_json_strings() -> Result<(), serde_json::Error> {
        for number in [i128::MIN, i128::MAX, 0, 9_007_199_254_740_993] {
            let value = NGValue::Int128(number);
            let json = serde_json::Value::String(number.to_string());
            assert_eq!(serde_json::to_value(&value)?, json);
            assert_eq!(value.to_json_value(NGValueJsonOptions::default()), json);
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
    ) -> Result<(), serde_json::Error> {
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
            assert_eq!(encoded, value.to_json_value(NGValueJsonOptions::default()));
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
                NGValue::try_from_json_scalar(DataType::Timestamp, &json!(value)),
                Some(NGValue::Timestamp(value))
            );
        }
        let maximum = i64::MAX as u64;
        assert_eq!(
            NGValue::try_from_json_scalar(DataType::Timestamp, &json!(maximum)),
            Some(NGValue::Timestamp(i64::MAX))
        );
        for value in [maximum + 1, u64::MAX] {
            assert!(
                NGValue::try_from_json_scalar(DataType::Timestamp, &json!(value)).is_none(),
                "unsigned timestamp wrapped into a signed epoch"
            );
        }
    }
}

#[cfg(test)]
#[path = "../tests/unit/value/receiving.rs"]
mod receiving_tests;
