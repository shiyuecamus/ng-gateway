//! Original-domain ownership for browser data and logical hash-index slots.

use hashbrown::{HashSet, HashTable};
use ng_gateway_runtime::admission::{ByteBudget, ByteLease};
use opcua_types::{EncodingResult, Error, StatusCode};
use std::{alloc::Layout, collections::VecDeque, hash::Hash};

/// Container backing remains charged independently of its element-owned payloads.
pub(super) struct Storage {
    /// Pending request ring backing.
    pub(super) pending: ByteLease,
    /// Output ring backing.
    pub(super) outputs: ByteLease,
    /// Visited-node hash backing.
    pub(super) visited: ByteLease,
    /// Continuation cleanup hash backing.
    pub(super) continuations: ByteLease,
}

impl Storage {
    /// Bind every browser container to one original domain before allocating any slots.
    pub(super) fn new(budget: &ByteBudget) -> Self {
        Self {
            pending: ByteLease::new(budget.clone()),
            outputs: ByteLease::new(budget.clone()),
            visited: ByteLease::new(budget.clone()),
            continuations: ByteLease::new(budget.clone()),
        }
    }
}

/// Admit both old and new ring allocations before a fallible growth operation.
pub(super) fn reserve_queue<T>(
    queue: &mut VecDeque<T>,
    lease: &mut ByteLease,
    additional: usize,
) -> EncodingResult<()> {
    let required = queue.len().checked_add(additional).ok_or_else(|| {
        Error::new(
            StatusCode::BadEncodingLimitsExceeded,
            "browser queue count overflow",
        )
    })?;
    if required <= queue.capacity() {
        return Ok(());
    }
    let capacity = queue
        .capacity()
        .max(1)
        .checked_mul(2)
        .map(|capacity| capacity.max(required))
        .ok_or_else(|| {
            Error::new(
                StatusCode::BadEncodingLimitsExceeded,
                "browser queue capacity overflow",
            )
        })?;
    let bytes = Layout::array::<T>(capacity)
        .map_err(|_| {
            Error::new(
                StatusCode::BadEncodingLimitsExceeded,
                "browser queue layout overflow",
            )
        })?
        .size();
    let old = lease.bytes();
    if !lease.grow(bytes) {
        return Err(Error::new(
            StatusCode::BadEncodingLimitsExceeded,
            "aggregate browser queue bytes exhausted",
        ));
    }
    if queue.try_reserve_exact(capacity - queue.len()).is_err() {
        let _ = lease.shrink_to(old);
        return Err(Error::new(
            StatusCode::BadOutOfMemory,
            "browser queue allocation failed",
        ));
    }
    if queue.capacity() != capacity || !lease.shrink_to(bytes) {
        return Err(Error::new(
            StatusCode::BadInternalError,
            "browser queue capacity differs from admitted plan",
        ));
    }
    Ok(())
}

/// Admit logical visited-key slots before insertion, excluding private bucket/control bytes.
pub(super) fn reserve_set<T: Eq + Hash>(
    set: &mut HashSet<T>,
    lease: &mut ByteLease,
    additional: usize,
) -> EncodingResult<()> {
    let required = set.len().checked_add(additional).ok_or_else(|| {
        Error::new(
            StatusCode::BadEncodingLimitsExceeded,
            "browser hash count overflow",
        )
    })?;
    let old = lease.bytes();
    let bytes = Layout::array::<T>(required)
        .map_err(|_| {
            Error::new(
                StatusCode::BadEncodingLimitsExceeded,
                "browser hash data-slot overflow",
            )
        })?
        .size()
        .max(old);
    if !lease.grow(bytes - old) {
        return Err(Error::new(
            StatusCode::BadEncodingLimitsExceeded,
            "aggregate browser hash data slots exhausted",
        ));
    }
    if set.try_reserve(additional).is_err() {
        if !lease.shrink_to(old) {
            return Err(Error::new(
                StatusCode::BadInternalError,
                "browser hash data-slot rollback is inconsistent",
            ));
        }
        return Err(Error::new(
            StatusCode::BadOutOfMemory,
            "browser hash allocation failed",
        ));
    }
    Ok(())
}

/// Admit old and new arena backing simultaneously before an exact fallible growth.
pub(super) fn reserve_vector<T>(
    values: &mut Vec<T>,
    lease: &mut ByteLease,
    additional: usize,
) -> EncodingResult<()> {
    let required = values.len().checked_add(additional).ok_or_else(|| {
        Error::new(
            StatusCode::BadEncodingLimitsExceeded,
            "browser arena count overflow",
        )
    })?;
    if required <= values.capacity() {
        return Ok(());
    }
    let capacity = values
        .capacity()
        .max(1)
        .checked_mul(2)
        .map(|n| n.max(required))
        .ok_or_else(|| {
            Error::new(
                StatusCode::BadEncodingLimitsExceeded,
                "browser arena capacity overflow",
            )
        })?;
    let bytes = Layout::array::<T>(capacity)
        .map_err(|_| {
            Error::new(
                StatusCode::BadEncodingLimitsExceeded,
                "browser arena layout overflow",
            )
        })?
        .size();
    let old = lease.bytes();
    if !lease.grow(bytes) {
        return Err(Error::new(
            StatusCode::BadEncodingLimitsExceeded,
            "aggregate browser arena bytes exhausted",
        ));
    }
    if values.try_reserve_exact(capacity - values.len()).is_err() {
        let _ = lease.shrink_to(old);
        return Err(Error::new(
            StatusCode::BadOutOfMemory,
            "browser arena allocation failed",
        ));
    }
    if values.capacity() != capacity || !lease.shrink_to(bytes) {
        return Err(Error::new(
            StatusCode::BadInternalError,
            "browser arena differs from admission",
        ));
    }
    Ok(())
}

/// Admit logical Copy index slots while their referenced payloads retain their own owners.
pub(super) fn reserve_table<T: Copy>(
    table: &mut HashTable<T>,
    lease: &mut ByteLease,
    additional: usize,
    hasher: impl Fn(&T) -> u64,
) -> EncodingResult<()> {
    let required = table.len().checked_add(additional).ok_or_else(|| {
        Error::new(
            StatusCode::BadEncodingLimitsExceeded,
            "browser index count overflow",
        )
    })?;
    let old = lease.bytes();
    let bytes = Layout::array::<T>(required)
        .map_err(|_| {
            Error::new(
                StatusCode::BadEncodingLimitsExceeded,
                "browser index data-slot overflow",
            )
        })?
        .size()
        .max(old);
    if !lease.grow(bytes - old) {
        return Err(Error::new(
            StatusCode::BadEncodingLimitsExceeded,
            "aggregate browser index data slots exhausted",
        ));
    }
    if table.try_reserve(additional, hasher).is_err() {
        if !lease.shrink_to(old) {
            return Err(Error::new(
                StatusCode::BadInternalError,
                "browser index data-slot rollback is inconsistent",
            ));
        }
        return Err(Error::new(
            StatusCode::BadOutOfMemory,
            "browser index allocation failed",
        ));
    }
    Ok(())
}
