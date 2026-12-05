//! Received security statistics are facts, not authentication grants or a security state machine.
use crate::{
    asdu::{
        Address, Elements, Error as AsduError, FixedPayload, Identifier, TypeId, IDENTIFIER_BYTES,
    },
    information::CounterReading,
    time::Full,
};
use std::iter::FusedIterator;

/// Security statistic layout admission is distinct from validating credentials or cryptographic messages.
#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum Error {
    #[error("IEC104 type {0:?} is not security statistics")]
    Type(TypeId),
    #[error(transparent)]
    Asdu(#[from] AsduError),
    #[error("IEC104 output requires {required} bytes but only {available} are available")]
    Buffer { required: usize, available: usize },
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct Format;
impl TryFrom<TypeId> for Format {
    type Error = Error;
    fn try_from(value: TypeId) -> Result<Self, Self::Error> {
        if value == TypeId::S_IT_TC_1 {
            Ok(Self)
        } else {
            Err(Error::Type(value))
        }
    }
}
impl Format {
    pub(crate) fn bytes(self) -> usize {
        14
    }
}

/// AID, original BCR and CP56 stay independent of the IOA and application cause.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Object {
    pub address: Address,
    pub association_id: u16,
    pub counter: CounterReading,
    pub time: Full,
}

/// A full admitted ASDU is borrowed before any security statistic is yielded.
#[derive(Clone, Copy, Debug)]
pub struct Message<'a> {
    payload: FixedPayload<'a>,
}
impl<'a> TryFrom<(Identifier, &'a [u8])> for Message<'a> {
    type Error = Error;
    fn try_from((identifier, payload): (Identifier, &'a [u8])) -> Result<Self, Self::Error> {
        Format::try_from(identifier.type_id)?;
        Ok(Self {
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

/// Only admitted fixed elements can be decoded, so no partial statistics escape truncation.
pub struct Objects<'a> {
    elements: Elements<'a>,
}
impl<'a> IntoIterator for Message<'a> {
    type Item = Object;
    type IntoIter = Objects<'a>;
    fn into_iter(self) -> Self::IntoIter {
        Objects {
            elements: self.payload.into_iter(),
        }
    }
}
impl Iterator for Objects<'_> {
    type Item = Object;
    fn next(&mut self) -> Option<Object> {
        self.elements.next().map(|e| {
            let d = e.data;
            Object {
                address: e.address,
                association_id: u16::from_le_bytes([d[0], d[1]]),
                counter: CounterReading::from([d[2], d[3], d[4], d[5], d[6]]),
                time: Full::from([d[7], d[8], d[9], d[10], d[11], d[12], d[13]]),
            }
        })
    }
    fn size_hint(&self) -> (usize, Option<usize>) {
        self.elements.size_hint()
    }
}
impl ExactSizeIterator for Objects<'_> {}
impl FusedIterator for Objects<'_> {}

/// Serialize original native statistics after complete identifier, address and capacity admission.
pub struct Encoding<'a> {
    pub identifier: Identifier,
    pub objects: &'a [Object],
}
impl Encoding<'_> {
    /// Admit the complete addressed native values before mutating any output byte.
    pub fn write(self, output: &mut [u8]) -> Result<usize, Error> {
        Format::try_from(self.identifier.type_id)?;
        self.identifier
            .variable
            .validate_addresses(self.objects.iter().map(|o| o.address))?;
        let required = IDENTIFIER_BYTES + self.identifier.payload_bytes()?;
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
            output[offset..offset + 2].copy_from_slice(&o.association_id.to_le_bytes());
            output[offset + 2..offset + 7].copy_from_slice(&<[u8; 5]>::from(o.counter));
            output[offset + 7..offset + 14].copy_from_slice(&<[u8; 7]>::from(o.time));
            offset += 14;
        }
        Ok(required)
    }
}
