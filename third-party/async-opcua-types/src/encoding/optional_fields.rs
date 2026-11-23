//! Bounded OPC UA Binary StructureWithOptionalFields masks (Part6,5.2.7).

use std::{error::Error, fmt};

/// An invalid count, unassigned wire bit, or field index in a Binary optional structure.
///
/// This zero-sized source carries no wire material or dynamically formatted text.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct OptionalFieldMaskError;
impl fmt::Display for OptionalFieldMaskError {
    fn fmt(&self, output: &mut fmt::Formatter<'_>) -> fmt::Result {
        output.write_str("invalid Binary optional-field encoding mask")
    }
}
impl Error for OptionalFieldMaskError {}

/// A wire mask constrained by the original, at-most32 assigned fields.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct OptionalFieldMask {
    bits: u32,
    assigned: u32,
}
impl TryFrom<(u32, usize)> for OptionalFieldMask {
    type Error = OptionalFieldMaskError;
    fn try_from((bits, fields): (u32, usize)) -> Result<Self, Self::Error> {
        let assigned = match fields {
            0 => 0,
            1..=31 => (1u32 << fields) - 1,
            32 => u32::MAX,
            _ => return Err(OptionalFieldMaskError),
        };
        Self { bits: 0, assigned }.with_bits(bits)
    }
}
impl From<OptionalFieldMask> for u32 {
    fn from(value: OptionalFieldMask) -> Self {
        value.bits
    }
}
impl OptionalFieldMask {
    /// Validate new wire bits against this original assigned-field layout.
    pub fn with_bits(self, bits: u32) -> Result<Self, OptionalFieldMaskError> {
        if bits & !self.assigned != 0 {
            return Err(OptionalFieldMaskError);
        }
        Ok(Self { bits, ..self })
    }
    fn bit(self, field: usize) -> Result<u32, OptionalFieldMaskError> {
        let field = u32::try_from(field).map_err(|_| OptionalFieldMaskError)?;
        let bit = 1u32.checked_shl(field).ok_or(OptionalFieldMaskError)?;
        if bit & self.assigned == 0 {
            return Err(OptionalFieldMaskError);
        }
        Ok(bit)
    }
    /// Mark one assigned optional field as present without an unchecked shift.
    pub fn insert(&mut self, field: usize) -> Result<(), OptionalFieldMaskError> {
        self.bits |= self.bit(field)?;
        Ok(())
    }
    /// Test one assigned optional field without an unchecked shift.
    pub fn contains(self, field: usize) -> Result<bool, OptionalFieldMaskError> {
        Ok(self.bits & self.bit(field)? != 0)
    }
}
