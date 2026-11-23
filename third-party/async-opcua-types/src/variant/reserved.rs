//! Forward-compatible binary Variant identities required by OPC UA Part6 5.2.2.16.

use crate::{
    admission::{cloning::AdmittedClone, shared::SharedDecoded, DecodeScope},
    array::{values::Values, Array},
    BinaryDecodable, BinaryEncodable, ByteString, Context, EncodingMask, EncodingResult, Error,
    StatusCode, VariantScalarTypeId,
};
use std::io::Read;

/// An unassigned Variant built-in ID; it is not an OPC UA DataType NodeId.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct ReservedTypeId(u8);

impl TryFrom<u8> for ReservedTypeId {
    type Error = StatusCode;

    fn try_from(value: u8) -> Result<Self, Self::Error> {
        if (26..=31).contains(&value) {
            Ok(Self(value))
        } else {
            Err(StatusCode::BadDecodingError)
        }
    }
}

impl From<ReservedTypeId> for u8 {
    fn from(value: ReservedTypeId) -> Self {
        value.0
    }
}

/// The bounded representation prescribed for an unassigned built-in type.
#[derive(Clone, Debug, PartialEq)]
pub enum ReservedValue {
    /// A ByteString keeps null distinct from an empty or nonempty octet sequence.
    Scalar(ByteString),
    /// Homogeneous ByteStrings retain their native matrix shape and original null-array fact.
    Array {
        /// Actual typed element storage and checked optional dimensions.
        value: Array,
        /// The original ArrayLength was minus one, rather than zero.
        is_null: bool,
    },
}

/// A received reserved ID and its actual payload; applications cannot fabricate this identity.
/// Encoders must reject it rather than emitting an unassigned ID or changing it to ByteString.
#[derive(Clone, Debug)]
pub struct ReservedVariant {
    identity: ReservedTypeId,
    value: SharedDecoded<ReservedValue>,
}

impl ReservedVariant {
    /// Borrow the original unassigned built-in ID without interpreting it as a DataType NodeId.
    pub fn identity(&self) -> ReservedTypeId {
        self.identity
    }

    /// Inspect received bytes and shape without losing the original reserved identity.
    pub fn value(&self) -> &ReservedValue {
        &self.value
    }

    /// Optional dimensions exist only for a checked multidimensional array.
    pub(crate) fn dimensions(&self) -> Option<&[u32]> {
        match self.value.as_ref() {
            ReservedValue::Scalar(_) => None,
            ReservedValue::Array { value, .. } => value.dimensions(),
        }
    }

    /// A null or empty array remains an array, never a scalar null Variant.
    pub(crate) fn is_array(&self) -> bool {
        matches!(self.value.as_ref(), ReservedValue::Array { .. })
    }

    /// Measure the received representation without granting permission to emit its reserved ID.
    pub(crate) fn received_body_bytes(&self, context: &Context<'_>) -> usize {
        match self.value.as_ref() {
            ReservedValue::Scalar(value) => value.byte_len(context),
            ReservedValue::Array { value, .. } => {
                4 + value.values().byte_len(context)
                    + value.dimensions().map_or(0, |shape| 4 + shape.len() * 4)
            }
        }
    }

    /// Decode exactly the reserved body's prescribed wire form under the caller's original policy.
    pub(crate) fn decode<S: Read + ?Sized>(
        stream: &mut S,
        mask: u8,
        context: &Context<'_>,
    ) -> EncodingResult<Self> {
        let identity = ReservedTypeId::try_from(mask & !EncodingMask::ARRAY_MASK)?;
        let value = SharedDecoded::build(context.allocation_scope()?, |scope| {
            let scoped_context = context.with_decode_scope(scope);
            let context = &scoped_context;
            let array = mask & EncodingMask::ARRAY_VALUES_BIT != 0;
            let dimensions = mask & EncodingMask::ARRAY_DIMENSIONS_BIT != 0;
            let value = if array {
                let length = i32::decode(stream, context)?;
                if length < -1 || length <= 0 && dimensions {
                    return Err(Error::decoding(
                        "invalid reserved Variant array length or dimensions",
                    ));
                }
                let values = Values::decode(
                    VariantScalarTypeId::ByteString,
                    usize::try_from(length.max(0)).map_err(Error::decoding)?,
                    stream,
                    context,
                )?;
                let value = if dimensions {
                    let shape = <Option<Vec<u32>>>::decode(stream, context)?
                        .ok_or_else(|| Error::decoding("missing reserved Variant dimensions"))?;
                    Array::try_from((values, shape)).map_err(Error::decoding)?
                } else {
                    Array::from(values)
                };
                ReservedValue::Array {
                    value,
                    is_null: length == -1,
                }
            } else {
                if dimensions {
                    return Err(Error::decoding(
                        "reserved scalar Variant cannot carry array dimensions",
                    ));
                }
                ReservedValue::Scalar(ByteString::decode(stream, context)?)
            };
            Ok(value)
        })?;
        Ok(Self { identity, value })
    }
}

impl PartialEq for ReservedVariant {
    fn eq(&self, other: &Self) -> bool {
        self.identity == other.identity && self.value.as_ref() == other.value.as_ref()
    }
}

impl AdmittedClone for ReservedVariant {
    fn try_clone(&self, scope: &DecodeScope) -> EncodingResult<Self> {
        let receiving = scope.allocation_lease()?;
        if !self.value.is_admitted_by(receiving.budget()) {
            return Err(Error::new(
                StatusCode::BadInvalidArgument,
                "Reserved Variant belongs to another original allocation domain",
            ));
        }
        Ok(self.clone())
    }
}
