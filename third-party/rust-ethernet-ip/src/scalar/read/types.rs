//! Declared native storage kinds, independent of SDK logical conversions.

use super::super::{invalid, ScalarAddress, ScalarType};
use crate::error::Result;
use std::ops::BitOr;

/// Exact accepted physical scalar representations for one original observation.
/// Aliases combine these masks before transport or session partitioning.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ReadTypes(u16);

impl From<ScalarType> for ReadTypes {
    fn from(kind: ScalarType) -> Self {
        Self(bit(kind))
    }
}

impl BitOr for ReadTypes {
    type Output = Self;
    fn bitor(self, other: Self) -> Self {
        Self(self.0 | other.0)
    }
}

impl ReadTypes {
    /// Check the original declared mask before allocating any owned native value.
    pub fn accepts(self, kind: ScalarType) -> bool {
        self.0 & bit(kind) != 0
    }

    /// Distinguish variable text from bounded inline atomic storage.
    pub(crate) fn has_text(self) -> bool {
        self.accepts(ScalarType::String)
            || self.accepts(ScalarType::ShortString)
            || self.accepts(ScalarType::AbbreviatedStructure)
    }

    /// A diagnostic records the actual original native mask, not an SDK type alias.
    pub(crate) fn bits(self) -> u16 {
        self.0
    }

    /// Bounds of accepted inline widths. Aggregation reserves the upper bound;
    /// a receiver-bounded bare read can still admit an actual narrower kind.
    pub(crate) fn fixed_byte_bounds(self) -> Result<std::ops::RangeInclusive<usize>> {
        if self.0 == 0 || self.has_text() {
            return Err(invalid("read storage has no fixed atomic bound"));
        }
        let mut minimum = usize::MAX;
        let mut maximum = 0;
        for (_, width) in ATOMIC.iter().filter(|(kind, _)| self.accepts(*kind)) {
            minimum = minimum.min(*width);
            maximum = maximum.max(*width);
        }
        if maximum == 0 {
            return Err(invalid("declared atomic storage has no native width"));
        }
        Ok(minimum..=maximum)
    }
}

impl ScalarAddress {
    /// A logical bit selection reads its whole native integer owner.
    /// Packed BOOL storage remains exactly DWORD; arbitrary bit selectors keep
    /// only integer widths that can actually contain the requested bit.
    pub fn read_storage_types(&self, selected: ReadTypes) -> Result<ReadTypes> {
        let Some(index) = self.bit_index() else {
            return Ok(selected);
        };
        if selected != ReadTypes::from(ScalarType::Bool) {
            return Err(invalid(
                "a bit selector requires a Boolean declared wire type",
            ));
        }
        if let Some(kind) = self.expected_type {
            return Ok(kind.into());
        }
        let mut storage = ReadTypes::default();
        for (kind, bytes) in ATOMIC {
            if !matches!(
                kind,
                ScalarType::Bool | ScalarType::Real | ScalarType::Lreal
            ) && usize::from(index) < bytes * 8
            {
                storage = storage | kind.into();
            }
        }
        if storage.0 == 0 {
            return Err(invalid(
                "bit selector exceeds every supported native integer",
            ));
        }
        Ok(storage)
    }
}

/// One distinct physical read target borrows its immutable compiled address.
#[derive(Clone, Copy)]
pub struct ReadTarget<'a> {
    /// Compiled physical request; logical selectors are projected by the caller.
    pub(crate) address: &'a ScalarAddress,
    /// Union of admitted storage representations across all logical aliases.
    pub(crate) types: ReadTypes,
}

impl<'a> ReadTarget<'a> {
    /// Reject empty declarations before creating any native request or result.
    pub fn new(address: &'a ScalarAddress, storage: ReadTypes) -> Result<Self> {
        if storage.0 == 0 {
            return Err(invalid(
                "physical read target has no declared storage kinds",
            ));
        }
        address.validate_read_capacity()?;
        Ok(Self {
            address,
            types: storage,
        })
    }
}

/// Native type widths exclude descriptor and service-reply framing octets.
const ATOMIC: [(ScalarType, usize); 12] = [
    (ScalarType::Bool, 1),
    (ScalarType::Sint, 1),
    (ScalarType::Int, 2),
    (ScalarType::Dint, 4),
    (ScalarType::Lint, 8),
    (ScalarType::Usint, 1),
    (ScalarType::Uint, 2),
    (ScalarType::Udint, 4),
    (ScalarType::Ulint, 8),
    (ScalarType::Real, 4),
    (ScalarType::Lreal, 8),
    (ScalarType::Dword, 4),
];

/// A small Copy set avoids heap ownership for fixed native identifiers.
fn bit(kind: ScalarType) -> u16 {
    1 << match kind {
        ScalarType::Bool => 0,
        ScalarType::Sint => 1,
        ScalarType::Int => 2,
        ScalarType::Dint => 3,
        ScalarType::Lint => 4,
        ScalarType::Usint => 5,
        ScalarType::Uint => 6,
        ScalarType::Udint => 7,
        ScalarType::Ulint => 8,
        ScalarType::Real => 9,
        ScalarType::Lreal => 10,
        ScalarType::Dword => 11,
        ScalarType::String => 12,
        ScalarType::ShortString => 13,
        ScalarType::AbbreviatedStructure => 14,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::scalar::AddressKind;
    use crate::tag_path::TagPath;

    #[test]
    fn bit_storage_admission_preserves_native_width_and_explicit_packed_layout() -> Result<()> {
        let high: ScalarAddress = "Word.63".parse()?;
        let kinds = high.read_storage_types(ScalarType::Bool.into())?;
        assert!(kinds.accepts(ScalarType::Lint));
        assert!(kinds.accepts(ScalarType::Ulint));
        assert!(!kinds.accepts(ScalarType::Dword));
        assert!(!kinds.accepts(ScalarType::Lreal));
        assert!(!kinds.accepts(ScalarType::String));
        assert!(high.read_storage_types(ScalarType::Dint.into()).is_err());
        let parsed = TagPath::parse("Flags[32]")?;
        let packed = ScalarAddress::try_from((&parsed, AddressKind::PackedBooleanElement))?;
        let storage = packed.read_storage_types(ScalarType::Bool.into())?;
        assert_eq!(storage, ScalarType::Dword.into());
        assert!(!storage.accepts(ScalarType::Udint));
        Ok(())
    }
}
