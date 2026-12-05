//! Account for the existing allocation graph before a variable mutation enters the writer.

use super::WriteAdmission;
use ng_gateway_domain::{error::storage::WriterError, json_bound::owned_value_bound};
use serde_json::Value;
/// Clone only opaque Number backing before transferring external values into the admitted owner.
/// Number's native Clone preserves the token, even when the legal feature graph uses arbitrary precision.
pub(crate) fn compact_numbers(value: &mut Value) {
    match value {
        Value::Number(number) => *number = number.clone(),
        Value::Array(items) => items.iter_mut().for_each(compact_numbers),
        Value::Object(map) => map.values_mut().for_each(compact_numbers),
        _ => {}
    }
}

impl WriteAdmission {
    pub(crate) fn charge_bytes(&mut self, bytes: usize) -> Result<(), WriterError> {
        self.bytes = self.bytes.checked_add(bytes).ok_or(WriterError::TooLarge)?;
        Ok(())
    }

    /// Measure allocated string and array capacity, map nodes and visited values without copying JSON.
    pub(crate) fn charge_json(
        &mut self,
        value: &Value,
        work_limit: usize,
    ) -> Result<(), WriterError> {
        let (bytes, work) = owned_value_bound(value, work_limit.saturating_sub(self.work))
            .map_err(|_| WriterError::TooLarge)?;
        self.charge_bytes(bytes)?;
        self.work += work;
        Ok(())
    }
}
