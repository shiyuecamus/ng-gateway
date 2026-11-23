//! Admitted NodeSet-local namespace-index remapping.

use super::BASE_URI;
use crate::namespaces::NamespaceMap;
use crate::{EncodingResult, Error, StatusCode};
use ng_gateway_runtime::admission::ByteLease;
use std::alloc::Layout;

/// NodeSet-local indexes remain admitted while their decoding mapper is alive.
pub struct NodeSetNamespaceMapper<'a> {
    /// Actual target table, retaining its original aggregate domain.
    namespaces: &'a mut NamespaceMap,
    /// Sorted document-to-server indexes; namespace zero is implicit.
    index_map: Vec<(u16, u16)>,
    /// Last field retires index backing before its original credit.
    lease: ByteLease,
}

/// A NodeSet index not registered by its importer.
#[derive(Debug)]
pub struct UninitializedIndex(pub u16);

impl<'a> NodeSetNamespaceMapper<'a> {
    /// Bind the target table without allocating unused remapping slots.
    pub fn new(namespaces: &'a mut NamespaceMap) -> Self {
        let lease = ByteLease::new(namespaces.allocation_budget().clone());
        Self {
            namespaces,
            index_map: Vec::new(),
            lease,
        }
    }

    /// Register a document index only after admitting its slot and namespace backing.
    pub fn add_namespace(&mut self, namespace: &str, index_in_node_set: u16) -> EncodingResult<()> {
        if index_in_node_set == 0 {
            return if namespace == BASE_URI {
                Ok(())
            } else {
                Err(Error::new(
                    StatusCode::BadInvalidArgument,
                    "NodeSet namespace zero must be standard",
                ))
            };
        }
        if let Ok(position) = self
            .index_map
            .binary_search_by_key(&index_in_node_set, |entry| entry.0)
        {
            return if self.namespaces.get_index(namespace) == Some(self.index_map[position].1) {
                Ok(())
            } else {
                Err(Error::new(
                    StatusCode::BadInvalidArgument,
                    "NodeSet index has conflicting URI",
                ))
            };
        }
        if self.index_map.len() == self.index_map.capacity() {
            let capacity = self
                .index_map
                .capacity()
                .max(1)
                .checked_mul(2)
                .ok_or_else(|| {
                    Error::new(
                        StatusCode::BadEncodingLimitsExceeded,
                        "namespace remap count overflow",
                    )
                })?;
            let bytes = Layout::array::<(u16, u16)>(capacity)
                .map_err(|_| {
                    Error::new(
                        StatusCode::BadEncodingLimitsExceeded,
                        "namespace remap layout overflow",
                    )
                })?
                .size();
            let old = self.lease.bytes();
            if !self.lease.grow(bytes) {
                return Err(Error::new(
                    StatusCode::BadEncodingLimitsExceeded,
                    "aggregate namespace remap bytes exhausted",
                ));
            }
            if self
                .index_map
                .try_reserve_exact(capacity - self.index_map.len())
                .is_err()
            {
                let _ = self.lease.shrink_to(old);
                return Err(Error::new(
                    StatusCode::BadOutOfMemory,
                    "namespace remap allocation failed",
                ));
            }
            if self.index_map.capacity() != capacity || !self.lease.shrink_to(bytes) {
                return Err(Error::new(
                    StatusCode::BadInternalError,
                    "namespace remap capacity differs from admitted plan",
                ));
            }
        }
        let index = self.namespaces.add_namespace(namespace)?;
        let position = self
            .index_map
            .partition_point(|entry| entry.0 < index_in_node_set);
        self.index_map.insert(position, (index_in_node_set, index));
        Ok(())
    }

    /// Resolve a registered document index without allocating or copying.
    pub fn get_index(&self, index_in_node_set: u16) -> Result<u16, UninitializedIndex> {
        if index_in_node_set == 0 {
            return Ok(0);
        }
        self.index_map
            .binary_search_by_key(&index_in_node_set, |entry| entry.0)
            .map(|position| self.index_map[position].1)
            .map_err(|_| UninitializedIndex(index_in_node_set))
    }

    /// Borrow the canonical target declarations.
    pub fn namespaces(&self) -> &NamespaceMap {
        self.namespaces
    }

    /// Borrow the admitted sorted index pairs used by XML decoding.
    pub fn index_map(&self) -> &[(u16, u16)] {
        &self.index_map
    }
}
