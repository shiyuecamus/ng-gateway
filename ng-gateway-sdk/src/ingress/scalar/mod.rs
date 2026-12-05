//! Admit the actual scalar backing before a host caller can receive it.

use crate::{
    admission::{ByteBudget, ByteLease},
    allocation::BackingOwner,
};
use ng_gateway_models::value::{data_type::DataType, NGValue};
use serde_json::Value;
use std::io::{ErrorKind as StdErrorKind, Result as StdResult};

/// One JSON scalar and its declared logical type.
pub struct JsonScalar<'a> {
    expected: DataType,
    source: &'a Value,
}

impl<'a> JsonScalar<'a> {
    /// Bind the encoded input to its declared point or parameter type.
    pub const fn new(expected: DataType, source: &'a Value) -> Self {
        Self { expected, source }
    }

    /// Admit the decoded backing and carry its receipt to the last owner.
    pub fn receive(
        self,
        original: &ByteBudget,
    ) -> StdResult<Option<BackingOwner<NGValue, ByteLease>>> {
        let mut output = ByteLease::new(original.clone());
        let value = self.receive_into(original, &mut output)?;
        Ok(value.map(|value| BackingOwner::new(value, output)))
    }

    /// Extend the caller's existing receipt with the retained decoded bytes.
    pub fn receive_into(
        self,
        original: &ByteBudget,
        output: &mut ByteLease,
    ) -> StdResult<Option<NGValue>> {
        if !output.is_admitted_by(original) {
            return Err(StdErrorKind::InvalidInput.into());
        }
        self.receive_with(
            |peak| {
                original
                    .reserve(peak)
                    .ok_or(StdErrorKind::OutOfMemory.into())
            },
            |backing, retained| backing.shrink_to(retained) && output.merge(backing),
        )
    }

    /// Decode under a staged receipt supplied by the receiving storage owner.
    /// Commit only the retained backing after a successful conversion.
    pub fn receive_with<Credit>(
        self,
        reserve: impl FnOnce(usize) -> StdResult<Credit>,
        commit: impl FnOnce(&mut Credit, usize) -> bool,
    ) -> StdResult<Option<NGValue>> {
        let capacity = match (self.expected, self.source.as_str()) {
            (DataType::String, Some(text)) => text.len(),
            (DataType::Binary, Some(text)) => {
                let text = text.trim();
                if text.starts_with("0x") || text.starts_with("0X") {
                    text.len().saturating_sub(2) / 2
                } else {
                    text.len()
                        .checked_add(3)
                        .and_then(|length| (length / 4).checked_mul(3))
                        .ok_or(StdErrorKind::OutOfMemory)?
                }
            }
            _ => 0,
        };
        // The decoded Vec can coexist with the exact-size allocation during shrink.
        let peak = if self.expected == DataType::Binary {
            capacity.checked_mul(2).ok_or(StdErrorKind::OutOfMemory)?
        } else {
            capacity
        };
        let mut backing = reserve(peak)?;
        let Some(value) = NGValue::try_from_json_scalar(self.expected, self.source) else {
            return Ok(None);
        };
        let retained = match &value {
            NGValue::String(text) => text.len(),
            NGValue::Binary(binary) => binary.len(),
            _ => 0,
        };
        if !commit(&mut backing, retained) {
            drop(value);
            return Err(StdErrorKind::OutOfMemory.into());
        }
        Ok(Some(value))
    }
}

#[cfg(test)]
#[path = "../../../tests/unit/ingress/scalar.rs"]
mod tests;
