//! Native successful-value layout bounds established before physical batching.

use super::types::ReadTypes;
use crate::{
    error::Result,
    logix::StringTemplate,
    scalar::{invalid, text::ScalarProfile, ScalarType},
};

/// Fixed declared storage or an association-qualified text representation.
#[derive(Clone, Copy)]
pub(crate) enum ReadShape {
    /// Every admitted kind is an inline scalar of a bounded known width.
    Fixed(ReadTypes),
    /// A correlated probe or model established this connection's actual kind.
    Learned(ScalarType),
    /// Actual Symbol/Template metadata established the complete storage shape.
    Logix(StringTemplate),
}

impl ReadShape {
    /// A type change cannot inherit a reply bound established for another layout.
    pub fn accepts(self, kind: ScalarType) -> bool {
        match self {
            Self::Fixed(types) => types.accepts(kind),
            Self::Learned(expected) => expected == kind,
            Self::Logix(_) => kind == ScalarType::AbbreviatedStructure,
        }
    }

    /// Return only a real qualified structure descriptor to the decoder.
    pub fn template(self) -> Option<StringTemplate> {
        match self {
            Self::Logix(template) => Some(template),
            _ => None,
        }
    }

    /// A variable counted string may be shorter than its configured upper bound.
    /// A bare read admits such a value under the original receiver byte limit;
    /// an oversized peer reply still retires the connection before allocation.
    pub fn minimum_reply_bytes(self, profile: ScalarProfile) -> Result<usize> {
        match self {
            Self::Fixed(types) => types.fixed_byte_bounds().map(|bounds| *bounds.start() + 6),
            Self::Learned(ScalarType::String) => Ok(8),
            Self::Learned(ScalarType::ShortString) => Ok(7),
            _ => self.reply_bytes(profile),
        }
    }

    /// Exact maximum successful service reply under the admitted local text policy.
    /// Framing includes service header and datatype descriptor, excluding MSP/CPF.
    pub fn reply_bytes(self, profile: ScalarProfile) -> Result<usize> {
        let value = match self {
            Self::Fixed(types) => {
                return types.fixed_byte_bounds().and_then(|bounds| {
                    let bytes = *bounds.end();
                    bytes
                        .checked_add(6)
                        .ok_or_else(|| invalid("fixed reply size overflow"))
                })
            }
            Self::Learned(ScalarType::String) => profile.max_encoded_bytes().checked_add(4),
            Self::Learned(ScalarType::ShortString) => {
                profile.max_encoded_bytes().min(255).checked_add(3)
            }
            Self::Learned(ScalarType::AbbreviatedStructure) => {
                return Err(invalid("structure reply has no qualified Template"))
            }
            Self::Learned(kind) => {
                return ReadTypes::from(kind)
                    .fixed_byte_bounds()
                    .and_then(|bounds| {
                        let bytes = *bounds.end();
                        bytes
                            .checked_add(6)
                            .ok_or_else(|| invalid("atomic reply size overflow"))
                    })
            }
            Self::Logix(template) => template.structure_bytes.checked_add(4),
        }
        .ok_or_else(|| invalid("native value size overflow"))?;
        value
            .checked_add(4)
            .ok_or_else(|| invalid("native service reply size overflow"))
    }
}
