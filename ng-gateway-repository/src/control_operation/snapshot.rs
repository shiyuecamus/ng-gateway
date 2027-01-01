//! Bounded serialization for closed control documents, retaining the original SQL backing.

use super::{invalid, ControlError, JsonLimits};
use ng_gateway_domain::domain::control::{intent::Structure, target::RegisteredTarget};
use ng_gateway_runtime::{
    admission::{ByteBudget, ByteLease},
    allocation::BackingOwner,
};
use serde::Serialize;
use std::io::{ErrorKind as StdErrorKind, Result as StdResult, Write};

struct Encoder<'a> {
    data: Vec<u8>,
    credit: ByteLease,
    limits: &'a JsonLimits,
    structure: Structure,
    refused: bool,
}

impl Write for Encoder<'_> {
    fn write(&mut self, bytes: &[u8]) -> StdResult<usize> {
        let Some(required) = self.data.len().checked_add(bytes.len()) else {
            return Err(StdErrorKind::InvalidData.into());
        };
        if required as u64 > self.limits.max_bytes
            || !self
                .structure
                .observe(bytes, self.limits.max_depth, self.limits.max_nodes)
        {
            return Err(StdErrorKind::InvalidData.into());
        }
        if required > self.data.capacity() {
            let next = required
                .max(self.data.capacity().saturating_mul(2))
                .max(64)
                .min(usize::try_from(self.limits.max_bytes).unwrap_or(usize::MAX));
            if !self.credit.grow(next)
                || self.data.try_reserve_exact(next - self.data.len()).is_err()
                || !self.credit.shrink_to(self.data.capacity())
            {
                self.refused = true;
                return Err(StdErrorKind::OutOfMemory.into());
            }
        }
        self.data.extend_from_slice(bytes);
        Ok(bytes.len())
    }
    fn flush(&mut self) -> StdResult<()> {
        Ok(())
    }
}

/// Original backing moves into SQLite's native argument owner.
pub(super) fn encode(
    document: &impl Serialize,
    limits: &JsonLimits,
    budget: &ByteBudget,
) -> Result<(BackingOwner<String, ByteLease>, usize), ControlError> {
    let mut encoder = Encoder {
        data: Vec::new(),
        credit: ByteLease::new(budget.clone()),
        structure: Structure::default(),
        limits,
        refused: false,
    };
    serde_json::to_writer(&mut encoder, document).map_err(|_| {
        if encoder.refused {
            ControlError::ReceivingCapacity
        } else {
            invalid("control document exceeds the encoded bytes, depth or node limit")
        }
    })?;
    let text = String::from_utf8(encoder.data)
        .map_err(|_| invalid("invalid control document encoding"))?;
    Ok((
        BackingOwner::new(text, encoder.credit),
        encoder.structure.nodes(),
    ))
}

/// The original row owns the text. No intermediate Value graph is materialized.
/// The closed target's nonempty collections have a mandatory per-item field set.
/// Reserve parser scratch, typed vectors and transient scalar text before decoding.
pub(super) fn read(
    text: &str,
    output: &mut ByteLease,
    budget: &ByteBudget,
) -> Result<RegisteredTarget, ControlError> {
    let mut structure = Structure::default();
    if !structure.observe(text.as_bytes(), 64, usize::MAX) {
        return Err(invalid("invalid control target structure"));
    }
    let peak = text
        .len()
        .checked_mul(8)
        .and_then(|n| n.checked_add(structure.nodes().checked_mul(256)?))
        .and_then(|n| n.checked_add(4096))
        .ok_or(ControlError::ReceivingCapacity)?;
    let mut work = budget
        .reserve(peak)
        .ok_or(ControlError::ReceivingCapacity)?;
    let target: RegisteredTarget = serde_json::from_str(text)?;
    let backing = target
        .resolution
        .backing()
        .ok_or(ControlError::ReceivingCapacity)?;
    if !work.shrink_to(backing) || !output.merge(&mut work) {
        return Err(ControlError::ReceivingCapacity);
    }
    Ok(target)
}

#[cfg(test)]
mod tests {
    use super::Structure;
    #[test]
    fn structural_limits_include_escaped_values_across_writes() {
        let wire = br#"{"x":[[],{},7,{"value":"\",:]"}]}"#;
        for split in 0..=wire.len() {
            let mut structure = Structure::default();
            assert!(structure.observe(&wire[..split], 4, 7));
            assert!(structure.observe(&wire[split..], 4, 7));
            assert_eq!(structure.nodes(), 7);
            assert!(structure.complete());
        }
        assert!(!Structure::default().observe(wire, 3, 7));
        assert!(!Structure::default().observe(wire, 4, 6));
    }
}
