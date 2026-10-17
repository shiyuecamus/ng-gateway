//! Caller-controlled construction work; no clocks, runtime or cancellation owner live here.

use crate::error::ProtocolError;

/// One cumulative traversal budget shared by source relationships, types and selectors.
pub struct Work<'a> {
    /// Unconsumed traversal allowance; it is never replenished between roots.
    remaining: usize,
    /// Original configured ceiling retained for quota diagnostics.
    maximum: usize,
    /// Caller-owned interruption authority; the protocol never reads a clock itself.
    checkpoint: &'a mut dyn FnMut() -> Result<(), ProtocolError>,
}

impl<'a> Work<'a> {
    /// Report cumulative consumed authority so joined stages cannot replenish the same allowance.
    pub(crate) fn consumed(&self) -> usize {
        self.maximum - self.remaining
    }
    /// Check caller authority before allocating or visiting the first model item.
    pub fn new(
        maximum: usize,
        checkpoint: &'a mut dyn FnMut() -> Result<(), ProtocolError>,
    ) -> Result<Self, ProtocolError> {
        if maximum == 0 {
            return Err(ProtocolError::InvalidConfiguration(
                "engineering construction work",
            ));
        }
        checkpoint()?;
        Ok(Self {
            remaining: maximum,
            maximum,
            checkpoint,
        })
    }

    /// Admit a bounded traversal before performing it, including every type-tree node.
    pub fn visit(&mut self, count: usize) -> Result<(), ProtocolError> {
        (self.checkpoint)()?;
        self.remaining = self
            .remaining
            .checked_sub(count)
            .ok_or(ProtocolError::LimitExceeded {
                resource: "engineering construction work",
                limit: self.maximum,
            })?;
        Ok(())
    }

    /// Check once more before returning a complete plan to its caller.
    pub(crate) fn finish(&mut self) -> Result<(), ProtocolError> {
        (self.checkpoint)()
    }

    /// Charge the upper comparison count of an immutable binary-search name index.
    pub(crate) fn index(&mut self, count: usize) -> Result<(), ProtocolError> {
        self.visit((usize::BITS - count.leading_zeros()) as usize)
    }

    /// Charge every possible compared byte in one immutable binary-search name lookup.
    pub(crate) fn named_index(&mut self, count: usize, name: &str) -> Result<(), ProtocolError> {
        self.visit(
            name.len()
                .saturating_mul((usize::BITS - count.leading_zeros()) as usize)
                .saturating_add(1),
        )
    }
}
