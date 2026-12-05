//! Encode native requests and replies in the host's original byte domain.

use bytes::Bytes;
use ng_gateway_runtime::{admission::ByteBudget, allocation::mutable::Mutable};
use ng_gateway_sdk::ffi::wire::encode_into;
use serde::Serialize;
use std::io::Result as StdResult;

pub(crate) fn json(budget: &ByteBudget, value: &impl Serialize) -> StdResult<Bytes> {
    bounded_json(budget, budget.limit(), value)
}

pub(crate) fn bounded_json(
    budget: &ByteBudget,
    limit: usize,
    value: &impl Serialize,
) -> StdResult<Bytes> {
    let mut bytes = Mutable::with_capacity(budget, 0)?;
    encode_into(&mut bytes, limit, value)?;
    Ok(bytes.freeze())
}
