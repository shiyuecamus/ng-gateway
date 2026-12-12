//! Encode native requests and replies in the host's original byte domain.

use bytes::Bytes;
use ng_gateway_runtime::{
    admission::ByteBudget,
    allocation::{mutable::Mutable, BackingOwner},
};
use ng_gateway_sdk::{
    delivery_view::DeliveryView,
    ffi::{
        northward_binary::{self, BinaryFrameError},
        wire::encode_into,
    },
};
use serde::Serialize;
use std::io::{Error as IoError, ErrorKind as StdErrorKind, Result as StdResult};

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

/// Encode [`DeliveryView`] using the ABI v3 fixed-stride canonical binary framing under `budget`.
pub(crate) fn bounded_northward_binary(
    budget: &ByteBudget,
    limit: usize,
    view: DeliveryView<'_>,
) -> StdResult<Bytes> {
    let exact = northward_binary::encoded_len(view, limit).map_err(map_binary_error)?;
    let lease = budget
        .reserve(exact)
        .ok_or_else(|| IoError::from(StdErrorKind::OutOfMemory))?;
    let mut buffer = Vec::new();
    buffer
        .try_reserve_exact(exact)
        .map_err(|_| IoError::from(StdErrorKind::OutOfMemory))?;
    northward_binary::encode_into(view, exact, &mut buffer).map_err(map_binary_error)?;
    let owner = BackingOwner::new(buffer.into_boxed_slice(), lease);
    Ok(Bytes::from_owner(owner))
}

fn map_binary_error(error: BinaryFrameError) -> IoError {
    match error {
        BinaryFrameError::LimitExceeded => {
            IoError::new(StdErrorKind::FileTooLarge, error.to_string())
        }
        BinaryFrameError::Truncated
        | BinaryFrameError::InvalidFormat(_)
        | BinaryFrameError::NestedJson(_) => {
            IoError::new(StdErrorKind::InvalidData, error.to_string())
        }
    }
}
