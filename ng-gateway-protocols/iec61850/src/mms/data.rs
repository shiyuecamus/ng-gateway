//! MMS Data and per-variable AccessResult values.
//!
//! Integer and IEEE encodings retain exact bits. Binary/UTC time values remain
//! protocol bytes; the library never fills a missing calendar or quality field
//! from a gateway clock. Known unsupported MMS choices return typed errors.

use crate::{
    asn1::{
        bit_string, children, context, oid, string_octets, BitStringValue, DecodeBudget,
        ObjectIdentifier,
    },
    ber::{Class, Element, EncodeLimits, LengthForm, Writer},
    error::ProtocolError,
};
use bytes::Bytes;
use std::{borrow::Cow, mem::size_of};

/// Local resource limits, independent of the negotiated MMS PDU/window limits.
#[derive(Clone, Copy, Debug)]
pub struct Limits {
    pub max_depth: usize,
    pub max_children: usize,
    pub max_string_bytes: usize,
    pub max_bit_string_bytes: usize,
    pub max_oid_bytes: usize,
}
impl Default for Limits {
    fn default() -> Self {
        Self {
            max_depth: 32,
            max_children: 4096,
            max_string_bytes: 1024 * 1024,
            max_bit_string_bytes: 1024 * 1024,
            max_oid_bytes: 128,
        }
    }
}
/// IEEE binary32/binary64 payload bits, including signed zero, infinity and NaN.
/// Conversion to a finite gateway application value is a separate policy.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FloatingPoint {
    Binary32(u32),
    Binary64(u64),
}
impl From<f32> for FloatingPoint {
    fn from(value: f32) -> Self {
        Self::Binary32(value.to_bits())
    }
}
impl From<f64> for FloatingPoint {
    fn from(value: f64) -> Self {
        Self::Binary64(value.to_bits())
    }
}
/// MMS TimeOfDay has either four octets or six with the date component.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BinaryTime {
    TimeOnly([u8; 4]),
    TimeAndDate([u8; 6]),
}
/// Schema-tagged MMS value. Arrays and structures deliberately remain distinct.
#[derive(Debug, PartialEq, Eq)]
pub enum Data<'a> {
    Array(Vec<Data<'a>>),
    Structure(Vec<Data<'a>>),
    Boolean(bool),
    BitString(BitStringValue<'a>),
    Integer(i128),
    Unsigned(u128),
    Float(FloatingPoint),
    OctetString(Cow<'a, [u8]>),
    VisibleString(Cow<'a, str>),
    BinaryTime(BinaryTime),
    BooleanArray(BitStringValue<'a>),
    ObjectIdentifier(ObjectIdentifier<'a>),
    /// Public MMS schemas expose this UTF-8 extension at context tag 16.
    MmsString(Cow<'a, str>),
    /// Eight-octet IEC 61850 UTC-time extension; all quality/fraction bits survive.
    UtcTime([u8; 8]),
}

impl Data<'_> {
    /// Transfer one complete value into bounded ownership before its capture buffer is reused.
    /// Owned scalar buffers move; borrowed scalar bytes copy. No lifetime aliases or
    /// re-decoding are used. The caller retains a runtime lease for the resulting charge.
    pub fn retain(
        self,
        budget: &mut crate::asn1::retention::Budget,
    ) -> Result<Data<'static>, ProtocolError> {
        budget.allocation(size_of::<Data<'static>>())?;
        self.retain_at(budget, 0)
    }

    fn retain_at(
        self,
        budget: &mut crate::asn1::retention::Budget,
        depth: usize,
    ) -> Result<Data<'static>, ProtocolError> {
        budget.node(depth)?;
        Ok(match self {
            Self::Array(values) => Data::Array(Self::retain_children(values, budget, depth)?),
            Self::Structure(values) => {
                Data::Structure(Self::retain_children(values, budget, depth)?)
            }
            Self::Boolean(value) => Data::Boolean(value),
            Self::BitString(value) => Data::BitString(value.retain(budget)?),
            Self::Integer(value) => Data::Integer(value),
            Self::Unsigned(value) => Data::Unsigned(value),
            Self::Float(value) => Data::Float(value),
            Self::OctetString(value) => Data::OctetString(budget.bytes(value)?),
            Self::VisibleString(value) => Data::VisibleString(budget.text(value)?),
            Self::BinaryTime(value) => Data::BinaryTime(value),
            Self::BooleanArray(value) => Data::BooleanArray(value.retain(budget)?),
            Self::ObjectIdentifier(value) => Data::ObjectIdentifier(value.retain(budget)?),
            Self::MmsString(value) => Data::MmsString(budget.text(value)?),
            Self::UtcTime(value) => Data::UtcTime(value),
        })
    }

    fn retain_children(
        values: Vec<Data<'_>>,
        budget: &mut crate::asn1::retention::Budget,
        depth: usize,
    ) -> Result<Vec<Data<'static>>, ProtocolError> {
        let mut owned = budget.vector::<Data<'static>>(values.len())?;
        for value in values {
            owned.push(value.retain_at(budget, depth + 1)?);
        }
        Ok(owned)
    }

    /// Compare decoded values without re-encoding or allocating. BER BIT STRING
    /// padding is outside the abstract value; raw padding remains available to
    /// the caller. Array/structure choices and raw floating formats stay exact.
    pub fn same_value(&self, other: &Data<'_>) -> Result<bool, ProtocolError> {
        match (self, other) {
            (Self::Array(left), Data::Array(right))
            | (Self::Structure(left), Data::Structure(right)) => {
                if left.len() != right.len() {
                    return Ok(false);
                }
                for (left, right) in left.iter().zip(right) {
                    if !left.same_value(right)? {
                        return Ok(false);
                    }
                }
                Ok(true)
            }
            (Self::BitString(left), Data::BitString(right))
            | (Self::BooleanArray(left), Data::BooleanArray(right)) => {
                let left = left.as_bits()?;
                let right = right.as_bits()?;
                if left.len() != right.len() {
                    return Ok(false);
                }
                match (left.bytes().split_last(), right.bytes().split_last()) {
                    (Some((left_last, left_prefix)), Some((right_last, right_prefix))) => {
                        let mask = u8::MAX << left.unused_bits();
                        Ok(
                            left_prefix == right_prefix
                                && (left_last & mask) == (right_last & mask),
                        )
                    }
                    (None, None) => Ok(true),
                    _ => Ok(false),
                }
            }
            (Self::Boolean(left), Data::Boolean(right)) => Ok(left == right),
            (Self::Integer(left), Data::Integer(right)) => Ok(left == right),
            (Self::Unsigned(left), Data::Unsigned(right)) => Ok(left == right),
            (Self::Float(left), Data::Float(right)) => Ok(left == right),
            (Self::OctetString(left), Data::OctetString(right)) => Ok(left == right),
            (Self::VisibleString(left), Data::VisibleString(right))
            | (Self::MmsString(left), Data::MmsString(right)) => Ok(left == right),
            (Self::BinaryTime(left), Data::BinaryTime(right)) => Ok(left == right),
            (Self::ObjectIdentifier(left), Data::ObjectIdentifier(right)) => {
                Ok(left.contents() == right.contents())
            }
            (Self::UtcTime(left), Data::UtcTime(right)) => Ok(left == right),
            _ => Ok(false),
        }
    }
}
/// Remote access failure for one variable, never a successful null value.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AccessError {
    ObjectInvalidated,
    HardwareFault,
    TemporarilyUnavailable,
    AccessDenied,
    ObjectUndefined,
    InvalidAddress,
    TypeUnsupported,
    TypeInconsistent,
    AttributeInconsistent,
    AccessUnsupported,
    ObjectNonExistent,
    ValueInvalid,
    /// Unknown integer failure code is retained as failure without guessing meaning.
    Other(i128),
}
impl From<i128> for AccessError {
    fn from(code: i128) -> Self {
        match code {
            0 => Self::ObjectInvalidated,
            1 => Self::HardwareFault,
            2 => Self::TemporarilyUnavailable,
            3 => Self::AccessDenied,
            4 => Self::ObjectUndefined,
            5 => Self::InvalidAddress,
            6 => Self::TypeUnsupported,
            7 => Self::TypeInconsistent,
            8 => Self::AttributeInconsistent,
            9 => Self::AccessUnsupported,
            10 => Self::ObjectNonExistent,
            11 => Self::ValueInvalid,
            other => Self::Other(other),
        }
    }
}
impl From<AccessError> for i128 {
    fn from(error: AccessError) -> Self {
        match error {
            AccessError::ObjectInvalidated => 0,
            AccessError::HardwareFault => 1,
            AccessError::TemporarilyUnavailable => 2,
            AccessError::AccessDenied => 3,
            AccessError::ObjectUndefined => 4,
            AccessError::InvalidAddress => 5,
            AccessError::TypeUnsupported => 6,
            AccessError::TypeInconsistent => 7,
            AccessError::AttributeInconsistent => 8,
            AccessError::AccessUnsupported => 9,
            AccessError::ObjectNonExistent => 10,
            AccessError::ValueInvalid => 11,
            AccessError::Other(code) => code,
        }
    }
}
#[derive(Debug, PartialEq, Eq)]
pub enum AccessResult<'a> {
    Success(Data<'a>),
    Failure(AccessError),
}
fn check(value: usize, max: usize, resource: &'static str) -> Result<(), ProtocolError> {
    if value > max {
        Err(ProtocolError::LimitExceeded {
            resource,
            limit: max,
        })
    } else {
        Ok(())
    }
}
/// Decode exactly one Data value with shared BER/schema accounting.
pub fn decode<'a>(
    bytes: &'a [u8],
    limits: Limits,
    budget: &mut DecodeBudget,
) -> Result<Data<'a>, ProtocolError> {
    let root = budget.parse(bytes)?;
    decode_element(root, limits, budget)
}
/// Consume an already validated nested BER value under the same schema budget.
pub fn decode_element<'a>(
    element: Element<'a>,
    limits: Limits,
    budget: &mut DecodeBudget,
) -> Result<Data<'a>, ProtocolError> {
    decode_at(element, limits, budget, 1)
}
fn decode_at<'a>(
    element: Element<'a>,
    limits: Limits,
    budget: &mut DecodeBudget,
    depth: usize,
) -> Result<Data<'a>, ProtocolError> {
    check(depth, limits.max_depth.min(64), "MMS Data depth")?;
    budget.work(1)?;
    if element.tag.class != Class::Context {
        return Err(ProtocolError::InvalidMms(
            "Data must have a context-specific tag",
        ));
    }
    let number = element.tag.number;
    match number {
        1 | 2 => {
            let elements = children(element, context(number, true))?;
            check(elements.len(), limits.max_children, "MMS Data children")?;
            let mut values = budget.vector(elements.len())?;
            for element in elements {
                values.push(decode_at(element, limits, budget, depth + 1)?);
            }
            Ok(if number == 1 {
                Data::Array(values)
            } else {
                Data::Structure(values)
            })
        }
        3 if !element.tag.constructed => Ok(Data::Boolean(element.boolean()?)),
        4 => Ok(Data::BitString(bit_string(
            &element,
            limits.max_bit_string_bytes,
            budget,
        )?)),
        5 if !element.tag.constructed => Ok(Data::Integer(element.integer_i128()?)),
        6 if !element.tag.constructed => Ok(Data::Unsigned(element.unsigned_u128()?)),
        7 => {
            let bytes = string_octets(&element, limits.max_string_bytes, budget)?;
            match bytes.as_ref() {
                [8, a, b, c, d] => Ok(Data::Float(FloatingPoint::Binary32(u32::from_be_bytes([
                    *a, *b, *c, *d,
                ])))),
                [11, a, b, c, d, e, f, g, h] => {
                    Ok(Data::Float(FloatingPoint::Binary64(u64::from_be_bytes([
                        *a, *b, *c, *d, *e, *f, *g, *h,
                    ]))))
                }
                [] => Err(ProtocolError::InvalidMms(
                    "FloatingPoint lacks exponent-width octet",
                )),
                _ => Err(ProtocolError::UnsupportedMms {
                    kind: "FloatingPoint representation",
                    tag: 7,
                }),
            }
        }
        9 => Ok(Data::OctetString(string_octets(
            &element,
            limits.max_string_bytes,
            budget,
        )?)),
        10 => Ok(Data::VisibleString(text(
            &element,
            false,
            limits.max_string_bytes,
            budget,
        )?)),
        12 => {
            let bytes = string_octets(&element, limits.max_string_bytes, budget)?;
            match bytes.len() {
                4 => {
                    let mut raw = [0; 4];
                    raw.copy_from_slice(&bytes);
                    Ok(Data::BinaryTime(BinaryTime::TimeOnly(raw)))
                }
                6 => {
                    let mut raw = [0; 6];
                    raw.copy_from_slice(&bytes);
                    Ok(Data::BinaryTime(BinaryTime::TimeAndDate(raw)))
                }
                _ => Err(ProtocolError::InvalidMms(
                    "TimeOfDay requires four or six octets",
                )),
            }
        }
        14 => Ok(Data::BooleanArray(bit_string(
            &element,
            limits.max_bit_string_bytes,
            budget,
        )?)),
        15 if !element.tag.constructed => {
            check(
                element.primitive()?.len(),
                limits.max_oid_bytes,
                "MMS OID bytes",
            )?;
            Ok(Data::ObjectIdentifier(oid(&element, budget)?))
        }
        16 => Ok(Data::MmsString(text(
            &element,
            true,
            limits.max_string_bytes,
            budget,
        )?)),
        17 => {
            let bytes = string_octets(&element, limits.max_string_bytes, budget)?;
            if bytes.len() != 8 {
                return Err(ProtocolError::InvalidMms("UtcTime requires eight octets"));
            }
            let mut raw = [0; 8];
            raw.copy_from_slice(&bytes);
            Ok(Data::UtcTime(raw))
        }
        0 => Err(ProtocolError::InvalidMms(
            "failure tag belongs to AccessResult, not Data",
        )),
        3 | 5 | 6 | 15 => Err(ProtocolError::InvalidMms(
            "scalar Data has a constructed tag",
        )),
        _ => Err(ProtocolError::UnsupportedMms {
            kind: "Data",
            tag: number,
        }),
    }
}
pub(crate) fn text<'a>(
    element: &Element<'a>,
    unicode: bool,
    max: usize,
    budget: &mut DecodeBudget,
) -> Result<Cow<'a, str>, ProtocolError> {
    let bytes = string_octets(element, max, budget)?;
    budget.work(bytes.len())?;
    if !unicode && bytes.iter().any(|byte| !(0x20..=0x7e).contains(byte)) {
        return Err(ProtocolError::InvalidMms(
            "VisibleString contains a non-visible ASCII octet",
        ));
    }
    match bytes {
        Cow::Borrowed(bytes) => std::str::from_utf8(bytes)
            .map(Cow::Borrowed)
            .map_err(|_| ProtocolError::InvalidMms("MMSString is not valid UTF-8")),
        Cow::Owned(bytes) => String::from_utf8(bytes)
            .map(Cow::Owned)
            .map_err(|_| ProtocolError::InvalidMms("MMSString is not valid UTF-8")),
    }
}
/// Decode one read-result item; a failure does not discard successful siblings.
pub fn decode_access_result<'a>(
    element: Element<'a>,
    limits: Limits,
    budget: &mut DecodeBudget,
) -> Result<AccessResult<'a>, ProtocolError> {
    if element.tag == context(0, false) {
        budget.work(1)?;
        Ok(AccessResult::Failure(element.integer_i128()?.into()))
    } else {
        decode_element(element, limits, budget).map(AccessResult::Success)
    }
}
pub(crate) fn write(writer: &mut Writer, value: &Data<'_>) -> Result<(), ProtocolError> {
    match value {
        Data::Array(children) | Data::Structure(children) => writer.constructed(
            context(
                if matches!(value, Data::Array(_)) {
                    1
                } else {
                    2
                },
                true,
            ),
            LengthForm::Definite,
            |writer| {
                for child in children {
                    write(writer, child)?;
                }
                Ok(())
            },
        ),
        Data::Boolean(value) => writer.boolean(context(3, false), *value),
        Data::BitString(bits) | Data::BooleanArray(bits) => writer.bit_string(
            context(
                if matches!(value, Data::BitString(_)) {
                    4
                } else {
                    14
                },
                false,
            ),
            bits.as_bits()?,
        ),
        Data::Integer(value) => writer.integer_i128(context(5, false), *value),
        Data::Unsigned(value) => writer.unsigned_u128(context(6, false), *value),
        Data::Float(FloatingPoint::Binary32(bits)) => {
            let mut bytes = [0; 5];
            bytes[0] = 8;
            bytes[1..].copy_from_slice(&bits.to_be_bytes());
            writer.primitive(context(7, false), &bytes)
        }
        Data::Float(FloatingPoint::Binary64(bits)) => {
            let mut bytes = [0; 9];
            bytes[0] = 11;
            bytes[1..].copy_from_slice(&bits.to_be_bytes());
            writer.primitive(context(7, false), &bytes)
        }
        Data::OctetString(bytes) => writer.primitive(context(9, false), bytes),
        Data::VisibleString(text) => writer.primitive(context(10, false), text.as_bytes()),
        Data::BinaryTime(BinaryTime::TimeOnly(bytes)) => {
            writer.primitive(context(12, false), bytes)
        }
        Data::BinaryTime(BinaryTime::TimeAndDate(bytes)) => {
            writer.primitive(context(12, false), bytes)
        }
        Data::ObjectIdentifier(oid) => writer.primitive(context(15, false), oid.contents()),
        Data::MmsString(text) => writer.primitive(context(16, false), text.as_bytes()),
        Data::UtcTime(bytes) => writer.primitive(context(17, false), bytes),
    }
}
/// Validate the typed representation and every output quota before returning bytes.
pub fn encode(
    value: &Data<'_>,
    limits: Limits,
    encoding: EncodeLimits,
    validation: &mut DecodeBudget,
) -> Result<Bytes, ProtocolError> {
    let mut writer = Writer::new(encoding)?;
    write(&mut writer, value)?;
    let bytes = writer.finish()?;
    decode(&bytes, limits, validation)?;
    Ok(bytes)
}
