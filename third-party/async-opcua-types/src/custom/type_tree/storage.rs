//! Original-domain data-slot reservations for native type metadata.

use crate::{EncodingResult, Error, StatusCode};
use hashbrown::{HashMap, HashTable};
use ng_gateway_runtime::admission::ByteLease;
use std::{alloc::Layout, hash::Hash};

/// Admit logical key/value slots before native insertion; payload owners remain independent.
/// Private buckets, control bytes and internal rehash peaks are outside this measure.
pub(super) fn reserve_map<K: Eq + Hash, V>(
    map: &mut HashMap<K, V>,
    lease: &mut ByteLease,
    additional: usize,
) -> EncodingResult<()> {
    let required = map.len().checked_add(additional).ok_or_else(|| {
        Error::new(
            StatusCode::BadEncodingLimitsExceeded,
            "type map count overflow",
        )
    })?;
    let old = lease.bytes();
    let bytes = Layout::array::<(K, V)>(required)
        .map_err(|_| {
            Error::new(
                StatusCode::BadEncodingLimitsExceeded,
                "type map data-slot overflow",
            )
        })?
        .size()
        .max(old);
    if !lease.grow(bytes - old) {
        return Err(Error::new(
            StatusCode::BadEncodingLimitsExceeded,
            "aggregate type map data slots exhausted",
        ));
    }
    if map.try_reserve(additional).is_err() {
        if !lease.shrink_to(old) {
            return Err(Error::new(
                StatusCode::BadInternalError,
                "type map data-slot rollback is inconsistent",
            ));
        }
        return Err(Error::new(
            StatusCode::BadOutOfMemory,
            "type map allocation failed",
        ));
    }
    Ok(())
}

/// Admit field-index backing whose Copy entries borrow names from the owned field vector.
pub(super) fn reserve_table<T: Copy>(
    table: &mut HashTable<T>,
    lease: &mut ByteLease,
    additional: usize,
    hasher: impl Fn(&T) -> u64,
) -> EncodingResult<()> {
    let required = table.len().checked_add(additional).ok_or_else(|| {
        Error::new(
            StatusCode::BadEncodingLimitsExceeded,
            "type field index count overflow",
        )
    })?;
    let old = lease.bytes();
    let bytes = Layout::array::<T>(required)
        .map_err(|_| {
            Error::new(
                StatusCode::BadEncodingLimitsExceeded,
                "type field index data-slot overflow",
            )
        })?
        .size()
        .max(old);
    if !lease.grow(bytes - old) {
        return Err(Error::new(
            StatusCode::BadEncodingLimitsExceeded,
            "aggregate type field index data slots exhausted",
        ));
    }
    if table.try_reserve(additional, hasher).is_err() {
        if !lease.shrink_to(old) {
            return Err(Error::new(
                StatusCode::BadInternalError,
                "type field index data-slot rollback is inconsistent",
            ));
        }
        return Err(Error::new(
            StatusCode::BadOutOfMemory,
            "type field index allocation failed",
        ));
    }
    Ok(())
}
