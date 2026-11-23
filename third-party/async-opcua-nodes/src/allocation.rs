//! A concrete admitted node allocation retires before its original Box credit.

/// Shared admitted backing for resident node and reference indexes.
pub mod table;

use crate::Node;
use ng_gateway_runtime::admission::{ByteBudget, ByteLease};
use opcua_types::{EncodingResult, Error, StatusCode};
use std::{
    alloc::Layout,
    fmt,
    ops::{Deref, DerefMut},
};

/// The actual concrete node Box, constructed only by the checked `NodeType` boundary.
/// Every variable field in a stored node retains its own independent allocation owner.
/// Safe external callers can obtain this owner only for the eight actual node classes.
pub struct NodeAllocation<T: Node> {
    /// The complete node and all of its field owners retire before the Box fee.
    value: Box<T>,
    /// This lease accounts for the actual concrete Box allocation in the original domain.
    lease: ByteLease,
}

impl<T: Node> NodeAllocation<T> {
    pub(crate) fn new(value: T) -> EncodingResult<Self> {
        let mut lease = ByteLease::new(value.allocation_budget().clone());
        if !lease.grow(Layout::new::<T>().size()) {
            return Err(Error::new(
                StatusCode::BadEncodingLimitsExceeded,
                "Node Box exceeds original byte admission",
            ));
        }
        Ok(Self {
            value: Box::new(value),
            lease,
        })
    }

    /// Borrow the authority held by this actual concrete Box allocation.
    pub fn allocation_budget(&self) -> &ByteBudget {
        self.lease.budget()
    }
}

impl<T: Node> Deref for NodeAllocation<T> {
    type Target = T;

    fn deref(&self) -> &T {
        &self.value
    }
}

impl<T: Node> DerefMut for NodeAllocation<T> {
    fn deref_mut(&mut self) -> &mut T {
        // Concrete stored node fields are private and replace their own admitted owners.
        // This never exposes a generic mutable Decoded container or raw Box/lease pair.
        &mut self.value
    }
}

impl<T: Node> AsRef<T> for NodeAllocation<T> {
    fn as_ref(&self) -> &T {
        &self.value
    }
}

impl<T: Node> AsMut<T> for NodeAllocation<T> {
    fn as_mut(&mut self) -> &mut T {
        &mut self.value
    }
}

impl<T: Node> fmt::Debug for NodeAllocation<T> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("NodeAllocation")
            .field("allocated_bytes", &self.lease.bytes())
            .finish_non_exhaustive()
    }
}
