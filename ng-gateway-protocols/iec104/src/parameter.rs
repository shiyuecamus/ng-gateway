//! Parameter objects retain original qualifiers and numeric bits without granting parameter-loading permission.
use crate::{
    asdu::{
        Address, Elements, Error as AsduError, FixedPayload, Identifier, TypeId, IDENTIFIER_BYTES,
    },
    information::NormalizedValue,
};
use bitfield_struct::bitfield;
use std::iter::FusedIterator;

/// Parameter layout failures never substitute another ASDU or silently truncate its values.
#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum Error {
    #[error("IEC104 type {0:?} is not a parameter object")]
    Type(TypeId),
    #[error(transparent)]
    Asdu(#[from] AsduError),
    #[error("IEC104 parameter value does not match {0:?}")]
    Object(TypeId),
    #[error("IEC104 output requires {required} bytes but only {available} are available")]
    Buffer { required: usize, available: usize },
}

/// QPM retains the complete source octet without admitting a parameter-loading request.
#[bitfield(u8, order = Lsb, new = false, default = false, conversion = false, debug = false)]
#[derive(Debug, PartialEq, Eq)]
pub struct Qualifier {
    /// KPA excludes both local-change and not-in-operation flags.
    #[bits(6, access = RO)]
    pub kind: u8,
    /// LPC is independent of KPA.
    #[bits(1, access = RO)]
    pub locally_changed: bool,
    /// POP1 explicitly means not in operation.
    #[bits(1, access = RO)]
    not_in_operation: bool,
}

impl Qualifier {
    /// POP is the inverse of the semantic in-operation predicate.
    pub fn in_operation(self) -> bool {
        !self.not_in_operation()
    }
}

/// NVA units and short-float bits retain the same semantics as process values.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Value {
    Normalized {
        value: NormalizedValue,
        qualifier: Qualifier,
    },
    Scaled {
        value: i16,
        qualifier: Qualifier,
    },
    ShortFloat {
        bits: u32,
        qualifier: Qualifier,
    },
    /// QPA remains its original octet; no activation permission is inferred from receipt.
    Activation(u8),
}

/// One parameter value has an exact information object address.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Object {
    pub address: Address,
    pub value: Value,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Format {
    Normalized,
    Scaled,
    ShortFloat,
    Activation,
}
impl TryFrom<TypeId> for Format {
    type Error = Error;
    fn try_from(value: TypeId) -> Result<Self, Self::Error> {
        match value {
            TypeId::P_ME_NA_1 => Ok(Self::Normalized),
            TypeId::P_ME_NB_1 => Ok(Self::Scaled),
            TypeId::P_ME_NC_1 => Ok(Self::ShortFloat),
            TypeId::P_AC_NA_1 => Ok(Self::Activation),
            _ => Err(Error::Type(value)),
        }
    }
}
impl Format {
    pub(crate) fn bytes(self) -> usize {
        match self {
            Self::Normalized | Self::Scaled => 3,
            Self::ShortFloat => 5,
            Self::Activation => 1,
        }
    }
    fn decode(self, data: &[u8]) -> Value {
        let word = || i16::from_le_bytes([data[0], data[1]]);
        match self {
            Self::Normalized => Value::Normalized {
                value: NormalizedValue::from(word()),
                qualifier: Qualifier::from(data[2]),
            },
            Self::Scaled => Value::Scaled {
                value: word(),
                qualifier: Qualifier::from(data[2]),
            },
            Self::ShortFloat => Value::ShortFloat {
                bits: u32::from_le_bytes([data[0], data[1], data[2], data[3]]),
                qualifier: Qualifier::from(data[4]),
            },
            Self::Activation => Value::Activation(data[0]),
        }
    }
}
impl Value {
    fn format(self) -> Format {
        match self {
            Self::Normalized { .. } => Format::Normalized,
            Self::Scaled { .. } => Format::Scaled,
            Self::ShortFloat { .. } => Format::ShortFloat,
            Self::Activation(_) => Format::Activation,
        }
    }
    fn write(self, output: &mut [u8]) {
        match self {
            Self::Normalized { value, qualifier } => {
                output[..2].copy_from_slice(&i16::from(value).to_le_bytes());
                output[2] = u8::from(qualifier);
            }
            Self::Scaled { value, qualifier } => {
                output[..2].copy_from_slice(&value.to_le_bytes());
                output[2] = u8::from(qualifier);
            }
            Self::ShortFloat { bits, qualifier } => {
                output[..4].copy_from_slice(&bits.to_le_bytes());
                output[4] = u8::from(qualifier);
            }
            Self::Activation(value) => output[0] = value,
        }
    }
}

/// Native parameter decoding borrows an admitted whole ASDU, without an intermediate object buffer.
#[derive(Clone, Copy, Debug)]
pub struct Message<'a> {
    payload: FixedPayload<'a>,
    format: Format,
}
impl<'a> TryFrom<(Identifier, &'a [u8])> for Message<'a> {
    type Error = Error;
    fn try_from((identifier, payload): (Identifier, &'a [u8])) -> Result<Self, Self::Error> {
        Ok(Self {
            format: Format::try_from(identifier.type_id)?,
            payload: FixedPayload::try_from((identifier, payload))?,
        })
    }
}
impl Message<'_> {
    /// Return the original immutable ASDU identity without granting a service operation.
    pub fn identifier(self) -> Identifier {
        self.payload.identifier()
    }
}

/// Decoding transforms bounded native bytes into their parameter value domain.
pub struct Objects<'a> {
    elements: Elements<'a>,
    format: Format,
}
impl<'a> IntoIterator for Message<'a> {
    type Item = Object;
    type IntoIter = Objects<'a>;
    fn into_iter(self) -> Self::IntoIter {
        Objects {
            elements: self.payload.into_iter(),
            format: self.format,
        }
    }
}
impl Iterator for Objects<'_> {
    type Item = Object;
    fn next(&mut self) -> Option<Object> {
        self.elements.next().map(|e| Object {
            address: e.address,
            value: self.format.decode(e.data),
        })
    }
    fn size_hint(&self) -> (usize, Option<usize>) {
        self.elements.size_hint()
    }
}
impl ExactSizeIterator for Objects<'_> {}
impl FusedIterator for Objects<'_> {}

/// Fact serialization performs complete count/address/value/capacity admission before output mutation.
pub struct Encoding<'a> {
    pub identifier: Identifier,
    pub objects: &'a [Object],
}
impl Encoding<'_> {
    /// Admit the complete addressed native values before mutating any output byte.
    pub fn write(self, output: &mut [u8]) -> Result<usize, Error> {
        let format = Format::try_from(self.identifier.type_id)?;
        self.identifier
            .variable
            .validate_addresses(self.objects.iter().map(|o| o.address))?;
        let required = IDENTIFIER_BYTES + self.identifier.payload_bytes()?;
        if self.objects.iter().any(|o| o.value.format() != format) {
            return Err(Error::Object(self.identifier.type_id));
        }
        if output.len() < required {
            return Err(Error::Buffer {
                required,
                available: output.len(),
            });
        }
        output[..IDENTIFIER_BYTES]
            .copy_from_slice(&<[u8; IDENTIFIER_BYTES]>::from(self.identifier));
        let mut offset = IDENTIFIER_BYTES;
        for (index, o) in self.objects.iter().enumerate() {
            if !self.identifier.variable.sequence() || index == 0 {
                output[offset..offset + 3].copy_from_slice(&<[u8; 3]>::from(o.address));
                offset += 3;
            }
            o.value.write(&mut output[offset..offset + format.bytes()]);
            offset += format.bytes();
        }
        Ok(required)
    }
}
