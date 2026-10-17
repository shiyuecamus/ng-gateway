//! Declared scalar-read work scopes and response-qualified physical messages.

pub(crate) mod session;
pub(crate) mod shape;
pub mod types;
pub(crate) mod wire;

use super::{
    invalid,
    msp::{HEADER_BYTES, OFFSET_BYTES},
    ScalarAddress, MAX_UNCONNECTED_REQUEST_BYTES,
};
use crate::error::Result;
use std::{collections::HashSet, ops::Range, vec::IntoIter};

/// One nonempty declared work scope whose physical replies are planned after qualification.
/// Logical aliases are projected from its one physical observation by ScalarAddress.
pub struct ReadBatch<'a> {
    pub(crate) targets: Vec<types::ReadTarget<'a>>,
    input_range: Range<usize>,
}

impl<'a> ReadBatch<'a> {
    /// Positions in the original ordered list of distinct physical targets.
    pub fn input_range(&self) -> Range<usize> {
        self.input_range.clone()
    }

    fn new(targets: &[types::ReadTarget<'a>], input_range: Range<usize>) -> Self {
        Self {
            targets: targets.to_vec(),
            input_range,
        }
    }
}

/// Native-owned count and request bounds, completed before a client enters I/O.
/// Variable response layouts are established by the session before data batching.
pub struct ReadPlan<'a> {
    batches: Vec<ReadBatch<'a>>,
}

impl<'a> ReadPlan<'a> {
    /// Plan distinct physical targets without reparsing symbolic names.
    /// Duplicate paths are rejected so a response can never expand into unbounded
    /// owned alias copies; callers retain their logical projection relationships.
    pub fn new(targets: &[types::ReadTarget<'a>], max_services: u16) -> Result<Self> {
        if targets.is_empty() || max_services == 0 {
            return Err(invalid("empty scalar read plan or zero service capacity"));
        }
        let mut identities = HashSet::with_capacity(targets.len());
        let mut batches = Vec::new();
        let mut start = 0;
        let mut bytes = HEADER_BYTES;
        for (index, target) in targets.iter().enumerate() {
            let address = target.address;
            address.validate_read_capacity()?;
            if !identities.insert(address.read_path()) {
                return Err(invalid("duplicate physical scalar read; retain logical aliases outside the native batch"));
            }
            let additional = address.read_request_bytes() + OFFSET_BYTES;
            if index > start
                && (index - start >= usize::from(max_services)
                    || bytes + additional > MAX_UNCONNECTED_REQUEST_BYTES)
            {
                batches.push(ReadBatch::new(&targets[start..index], start..index));
                start = index;
                bytes = HEADER_BYTES;
            }
            bytes += additional;
        }
        batches.push(ReadBatch::new(&targets[start..], start..targets.len()));
        Ok(Self { batches })
    }
}

impl<'a> IntoIterator for ReadPlan<'a> {
    type Item = ReadBatch<'a>;
    type IntoIter = IntoIter<ReadBatch<'a>>;

    fn into_iter(self) -> Self::IntoIter {
        self.batches.into_iter()
    }
}

impl ScalarAddress {
    /// Validate that one bare physical read fits the declared unconnected profile.
    pub fn validate_read_capacity(&self) -> Result<()> {
        if self.read_request_bytes() > MAX_UNCONNECTED_REQUEST_BYTES {
            return Err(invalid("one scalar path exceeds native request capacity"));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::types::ReadTarget;
    use super::*;
    use crate::scalar::{ScalarAddress, ScalarType};

    #[test]
    fn count_and_request_partitioning_preserve_original_positions() -> Result<()> {
        let maximum: ScalarAddress = format!("{}.{}", "A".repeat(254), "B".repeat(231)).parse()?;
        let short: ScalarAddress = "T".parse()?;
        let targets = [
            ReadTarget::new(&maximum, ScalarType::Dint.into())?,
            ReadTarget::new(&short, ScalarType::Dint.into())?,
        ];
        let batches: Vec<_> = ReadPlan::new(&targets, u16::MAX)?.into_iter().collect();
        assert_eq!(batches.len(), 2);
        assert_eq!(batches[0].input_range(), 0..1);
        assert_eq!(batches[1].input_range(), 1..2);
        assert_eq!(ReadPlan::new(&targets, 1)?.into_iter().count(), 2);
        Ok(())
    }

    #[test]
    fn duplicate_physical_paths_and_empty_declarations_fail_before_io() -> Result<()> {
        let whole: ScalarAddress = "Word".parse()?;
        let bit: ScalarAddress = "Word.31".parse()?;
        let targets = [
            ReadTarget::new(&whole, ScalarType::Dint.into())?,
            ReadTarget::new(&bit, ScalarType::Dint.into())?,
        ];
        assert!(ReadPlan::new(&targets, 2).is_err());
        assert!(ReadPlan::new(&[], 1).is_err());
        assert!(ReadPlan::new(&targets[..1], 0).is_err());
        assert!(ReadTarget::new(&whole, types::ReadTypes::default()).is_err());
        Ok(())
    }
}
