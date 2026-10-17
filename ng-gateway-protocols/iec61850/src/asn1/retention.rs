//! Explicit ownership-transfer quotas, separate from a transient BER decode budget.

use crate::error::ProtocolError;
use std::{
    borrow::Cow,
    mem::size_of,
    sync::{
        atomic::{AtomicUsize, Ordering},
        Arc,
    },
};

/// Per-transfer policy; a runtime separately leases aggregate live payload storage.
#[derive(Clone, Copy, Debug)]
pub struct Limits {
    /// Maximum recursive aggregate depth, with the root at zero.
    pub max_depth: usize,
    /// Maximum retained value descriptors examined by this transfer.
    pub max_nodes: usize,
    /// Logical storage capacity admitted before allocating or moving owned buffers.
    pub max_bytes: usize,
}

/// Cumulative transfer accounting; failed work stays charged to this operation.
pub struct Budget {
    limits: Limits,
    nodes: usize,
    bytes: usize,
    lease: Option<Lease>,
}

/// Shared logical byte admission for simultaneously retained protocol baselines.
/// Owners keep their charge until their complete values have been destroyed.
pub struct Pool {
    limit: usize,
    used: AtomicUsize,
}

impl Pool {
    /// Create a bounded storage domain, shared explicitly by its source owners.
    pub fn new(limit: usize) -> Result<Arc<Self>, ProtocolError> {
        if limit == 0 {
            return Err(ProtocolError::InvalidConfiguration(
                "ASN.1 retained storage pool",
            ));
        }
        Ok(Arc::new(Self {
            limit,
            used: AtomicUsize::new(0),
        }))
    }

    /// Current logical descriptor/buffer charge, including pending candidates.
    pub fn used_bytes(&self) -> usize {
        self.used.load(Ordering::Acquire)
    }

    /// The explicit maximum for all live owners in this storage domain.
    pub const fn limit(&self) -> usize {
        self.limit
    }

    pub(crate) fn budget(self: &Arc<Self>, limits: Limits) -> Result<Budget, ProtocolError> {
        let mut budget = Budget::new(limits)?;
        budget.lease = Some(Lease {
            pool: Arc::clone(self),
            bytes: 0,
        });
        Ok(budget)
    }
}

struct Lease {
    pool: Arc<Pool>,
    bytes: usize,
}

impl Lease {
    fn grow(&mut self, additional: usize) -> Result<(), ProtocolError> {
        let next = self
            .bytes
            .checked_add(additional)
            .ok_or(ProtocolError::AllocationFailed)?;
        self.pool
            .used
            .fetch_update(Ordering::AcqRel, Ordering::Acquire, |used| {
                used.checked_add(additional)
                    .filter(|next| *next <= self.pool.limit)
            })
            .map_err(|_| ProtocolError::LimitExceeded {
                resource: "ASN.1 retained storage pool bytes",
                limit: self.pool.limit,
            })?;
        self.bytes = next;
        Ok(())
    }
}

impl Drop for Lease {
    fn drop(&mut self) {
        self.pool.used.fetch_sub(self.bytes, Ordering::AcqRel);
    }
}

impl Budget {
    /// Validate the local transfer quota before borrowing/copying any payload.
    pub fn new(limits: Limits) -> Result<Self, ProtocolError> {
        if limits.max_depth > 64 || limits.max_nodes == 0 || limits.max_bytes == 0 {
            return Err(ProtocolError::InvalidConfiguration(
                "ASN.1 retained value policy",
            ));
        }
        Ok(Self {
            limits,
            nodes: 0,
            bytes: 0,
            lease: None,
        })
    }

    /// Logical descriptor/buffer charge for the actual retained result.
    /// This is not a process RSS measure or a substitute for runtime live leases.
    pub fn used_bytes(&self) -> usize {
        self.bytes
    }

    pub(crate) fn node(&mut self, depth: usize) -> Result<(), ProtocolError> {
        if depth > self.limits.max_depth {
            return Err(ProtocolError::LimitExceeded {
                resource: "ASN.1 retained value depth",
                limit: self.limits.max_depth,
            });
        }
        self.nodes = self
            .nodes
            .checked_add(1)
            .filter(|count| *count <= self.limits.max_nodes)
            .ok_or(ProtocolError::LimitExceeded {
                resource: "ASN.1 retained value nodes",
                limit: self.limits.max_nodes,
            })?;
        Ok(())
    }

    pub(crate) fn allocation(&mut self, bytes: usize) -> Result<(), ProtocolError> {
        let next = self
            .bytes
            .checked_add(bytes)
            .filter(|total| *total <= self.limits.max_bytes)
            .ok_or(ProtocolError::LimitExceeded {
                resource: "ASN.1 retained value bytes",
                limit: self.limits.max_bytes,
            })?;
        if let Some(lease) = &mut self.lease {
            lease.grow(bytes)?;
        }
        self.bytes = next;
        Ok(())
    }

    pub(crate) fn vector<T>(&mut self, count: usize) -> Result<Vec<T>, ProtocolError> {
        self.allocation(
            count
                .checked_mul(size_of::<T>())
                .ok_or(ProtocolError::AllocationFailed)?,
        )?;
        let mut vector = Vec::new();
        vector
            .try_reserve_exact(count)
            .map_err(|_| ProtocolError::AllocationFailed)?;
        if vector.capacity() > count {
            self.allocation(
                (vector.capacity() - count)
                    .checked_mul(size_of::<T>())
                    .ok_or(ProtocolError::AllocationFailed)?,
            )?;
        }
        Ok(vector)
    }

    pub(crate) fn bytes(
        &mut self,
        value: Cow<'_, [u8]>,
    ) -> Result<Cow<'static, [u8]>, ProtocolError> {
        match value {
            Cow::Borrowed(bytes) => {
                let mut owned = self.vector::<u8>(bytes.len())?;
                owned.extend_from_slice(bytes);
                Ok(Cow::Owned(owned))
            }
            Cow::Owned(owned) => {
                self.allocation(owned.capacity())?;
                Ok(Cow::Owned(owned))
            }
        }
    }

    pub(crate) fn text(&mut self, value: Cow<'_, str>) -> Result<Cow<'static, str>, ProtocolError> {
        match value {
            Cow::Borrowed(text) => {
                self.allocation(text.len())?;
                let mut owned = String::new();
                owned
                    .try_reserve_exact(text.len())
                    .map_err(|_| ProtocolError::AllocationFailed)?;
                if owned.capacity() > text.len() {
                    self.allocation(owned.capacity() - text.len())?;
                }
                owned.push_str(text);
                Ok(Cow::Owned(owned))
            }
            Cow::Owned(owned) => {
                self.allocation(owned.capacity())?;
                Ok(Cow::Owned(owned))
            }
        }
    }
}
