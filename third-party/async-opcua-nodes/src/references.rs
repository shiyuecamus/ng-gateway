//! Both reference directions retain identifier payload owners and resident data-slot reservations.

use hashbrown::{DefaultHashBuilder, Equivalent};
use ng_gateway_runtime::admission::ByteBudget;
use opcua_types::{
    admission::{DecodeScope, Decoded},
    node_id::id_ref::{IdentifierRef, IntoNodeIdRef, NodeIdRef},
    BrowseDirection, EncodingResult, Error, NodeId, StatusCode,
};
use std::hash::BuildHasher;

use crate::{allocation::table::AdmittedTable, ReferenceDirection, TypeTree};

#[derive(Debug)]
struct StoredReference {
    reference_type: Decoded<NodeId>,
    target_node: Decoded<NodeId>,
}

impl StoredReference {
    fn copy(reference_type: &NodeId, target: &NodeId, budget: &ByteBudget) -> EncodingResult<Self> {
        Ok(Self {
            reference_type: Decoded::cloned(reference_type, DecodeScope::new(budget))?,
            target_node: Decoded::cloned(target, DecodeScope::new(budget))?,
        })
    }

    fn hash(&self, hasher: &DefaultHashBuilder) -> u64 {
        hasher.hash_one((self.reference_type.as_ref(), self.target_node.as_ref()))
    }
}

#[derive(Debug)]
struct IndexEntry {
    node_id: Decoded<NodeId>,
    references: AdmittedTable<StoredReference>,
}

#[derive(PartialEq, Eq, Clone, Copy, Debug, Hash)]
/// A reference view borrows identifiers from the actual resident owner.
pub struct ReferenceRef<'a> {
    /// Reference type ID.
    pub reference_type: &'a NodeId,
    /// Target node ID.
    pub target_node: &'a NodeId,
    /// Reference direction.
    pub direction: ReferenceDirection,
}

#[derive(Debug)]
/// In-memory reference indexes share the address space's original aggregate domain.
pub struct References {
    by_source: AdmittedTable<IndexEntry>,
    by_target: AdmittedTable<IndexEntry>,
    hasher: DefaultHashBuilder,
}

impl References {
    /// Bind an empty graph without creating a new pool or unused index backing.
    pub fn new(budget: &ByteBudget) -> Self {
        Self {
            by_source: AdmittedTable::new(budget),
            by_target: AdmittedTable::new(budget),
            hasher: DefaultHashBuilder::default(),
        }
    }

    /// Fork the complete graph in its original domain before a multi-edge transaction.
    /// Both directions, including intentionally dangling halves, retain their exact semantics.
    pub fn try_clone(&self) -> EncodingResult<Self> {
        fn copy_index(
            input: &AdmittedTable<IndexEntry>,
            hasher: &DefaultHashBuilder,
        ) -> EncodingResult<AdmittedTable<IndexEntry>> {
            let budget = input.allocation_budget();
            let mut output = AdmittedTable::new(budget);
            output.reserve(input.len(), |entry: &IndexEntry| {
                hasher.hash_one(entry.node_id.as_ref())
            })?;
            for entry in input.iter() {
                let node_id = Decoded::cloned(entry.node_id.as_ref(), DecodeScope::new(budget))?;
                let mut references = AdmittedTable::new(budget);
                references.reserve(entry.references.len(), |edge: &StoredReference| {
                    edge.hash(hasher)
                })?;
                for edge in entry.references.iter() {
                    let copy = StoredReference::copy(
                        edge.reference_type.as_ref(),
                        edge.target_node.as_ref(),
                        budget,
                    )?;
                    references.insert_with(
                        copy.hash(hasher),
                        |edge| edge.hash(hasher),
                        || Ok(copy),
                    )?;
                }
                output.insert_with(
                    hasher.hash_one(node_id.as_ref()),
                    |entry| hasher.hash_one(entry.node_id.as_ref()),
                    || {
                        Ok(IndexEntry {
                            node_id,
                            references,
                        })
                    },
                )?;
            }
            Ok(output)
        }
        let hasher = self.hasher;
        Ok(Self {
            by_source: copy_index(&self.by_source, &hasher)?,
            by_target: copy_index(&self.by_target, &hasher)?,
            hasher,
        })
    }

    fn entry<'a, R: IdentifierRef>(
        index: &'a AdmittedTable<IndexEntry>,
        node: NodeIdRef<R>,
        hasher: &DefaultHashBuilder,
    ) -> Option<&'a IndexEntry> {
        index.table.find(hasher.hash_one(&node), |entry| {
            node.equivalent(entry.node_id.as_ref())
        })
    }

    fn contains<R: IdentifierRef, S: IdentifierRef>(
        entry: &IndexEntry,
        target: NodeIdRef<R>,
        reference_type: NodeIdRef<S>,
        hasher: &DefaultHashBuilder,
    ) -> bool {
        entry
            .references
            .table
            .find(hasher.hash_one((&reference_type, &target)), |edge| {
                reference_type.equivalent(edge.reference_type.as_ref())
                    && target.equivalent(edge.target_node.as_ref())
            })
            .is_some()
    }

    /// Prepare a missing key and both table levels before constructing an edge payload.
    fn prepare(
        index: &mut AdmittedTable<IndexEntry>,
        node: &NodeId,
        hasher: &DefaultHashBuilder,
    ) -> EncodingResult<Option<IndexEntry>> {
        if let Some(entry) = index.table.find_mut(hasher.hash_one(node), |entry| {
            entry.node_id.as_ref() == node
        }) {
            entry.references.reserve(1, |edge| edge.hash(hasher))?;
            return Ok(None);
        }
        index.reserve(1, |entry| hasher.hash_one(entry.node_id.as_ref()))?;
        let budget = index.lease.budget();
        let mut references = AdmittedTable::new(budget);
        references.reserve(1, |edge: &StoredReference| edge.hash(hasher))?;
        Ok(Some(IndexEntry {
            node_id: Decoded::cloned(node, DecodeScope::new(budget))?,
            references,
        }))
    }

    fn commit(
        index: &mut AdmittedTable<IndexEntry>,
        node: &NodeId,
        prepared: Option<IndexEntry>,
        reference: StoredReference,
        hasher: &DefaultHashBuilder,
    ) -> EncodingResult<()> {
        let entry = if let Some(prepared) = prepared {
            index
                .table
                .insert_unique(hasher.hash_one(node), prepared, |entry| {
                    hasher.hash_one(entry.node_id.as_ref())
                })
                .into_mut()
        } else {
            index
                .table
                .find_mut(hasher.hash_one(node), |entry| {
                    entry.node_id.as_ref() == node
                })
                .ok_or_else(|| {
                    Error::new(
                        StatusCode::BadInternalError,
                        "Prepared reference index key disappeared",
                    )
                })?
        };
        entry
            .references
            .table
            .insert_unique(reference.hash(hasher), reference, |edge| edge.hash(hasher));
        Ok(())
    }

    /// Admit both missing directions completely before publishing either half.
    /// Duplicates allocate nothing; a missing half after node deletion is repaired.
    pub fn insert_reference(
        &mut self,
        source: &NodeId,
        target: &NodeId,
        reference_type: &NodeId,
    ) -> EncodingResult<bool> {
        if source == target {
            return Err(Error::new(
                StatusCode::BadReferenceNotAllowed,
                "Self references are not supported",
            ));
        }
        let source_ref = source.into_node_id_ref();
        let target_ref = target.into_node_id_ref();
        let type_ref = reference_type.into_node_id_ref();
        let forward = !Self::entry(&self.by_source, source_ref, &self.hasher)
            .is_some_and(|entry| Self::contains(entry, target_ref, type_ref, &self.hasher));
        let inverse = !Self::entry(&self.by_target, target_ref, &self.hasher)
            .is_some_and(|entry| Self::contains(entry, source_ref, type_ref, &self.hasher));
        if !forward && !inverse {
            return Ok(false);
        }
        let source_slots = self.by_source.lease.bytes();
        let target_slots = self.by_target.lease.bytes();
        let source_edges = Self::entry(&self.by_source, source_ref, &self.hasher)
            .map(|entry| entry.references.lease.bytes());
        let target_edges = Self::entry(&self.by_target, target_ref, &self.hasher)
            .map(|entry| entry.references.lease.bytes());
        let result = (|| {
            let prepared_source = if forward {
                Self::prepare(&mut self.by_source, source, &self.hasher)?
            } else {
                None
            };
            let prepared_target = if inverse {
                Self::prepare(&mut self.by_target, target, &self.hasher)?
            } else {
                None
            };
            let budget = self.by_source.lease.budget();
            let forward_edge = forward
                .then(|| StoredReference::copy(reference_type, target, budget))
                .transpose()?;
            let inverse_edge = inverse
                .then(|| StoredReference::copy(reference_type, source, budget))
                .transpose()?;
            if let Some(edge) = forward_edge {
                Self::commit(
                    &mut self.by_source,
                    source,
                    prepared_source,
                    edge,
                    &self.hasher,
                )?;
            }
            if let Some(edge) = inverse_edge {
                if let Err(error) = Self::commit(
                    &mut self.by_target,
                    target,
                    prepared_target,
                    edge,
                    &self.hasher,
                ) {
                    if forward {
                        Self::remove_edge(
                            &mut self.by_source,
                            source_ref,
                            target_ref,
                            type_ref,
                            &self.hasher,
                        );
                    }
                    return Err(error);
                }
            }
            Ok(true)
        })();
        if result.is_err() {
            // Native buckets can remain allocated; unconsumed logical data slots roll back.
            let mut restored = self.by_source.lease.shrink_to(source_slots);
            restored &= self.by_target.lease.shrink_to(target_slots);
            for (index, node, old) in [
                (&mut self.by_source, source, source_edges),
                (&mut self.by_target, target, target_edges),
            ] {
                if let Some(old) = old {
                    restored &= match index.table.find_mut(self.hasher.hash_one(node), |entry| {
                        entry.node_id.as_ref() == node
                    }) {
                        Some(entry) => entry.references.lease.shrink_to(old),
                        None => false,
                    };
                }
            }
            if !restored {
                return Err(Error::new(
                    StatusCode::BadInternalError,
                    "Reference data-slot reservation rollback is inconsistent",
                ));
            }
        }
        result
    }

    fn remove_edge<R: IdentifierRef, S: IdentifierRef, U: IdentifierRef>(
        index: &mut AdmittedTable<IndexEntry>,
        source: NodeIdRef<R>,
        target: NodeIdRef<S>,
        reference_type: NodeIdRef<U>,
        hasher: &DefaultHashBuilder,
    ) -> bool {
        let hash = hasher.hash_one(&source);
        let Some(entry) = index
            .table
            .find_mut(hash, |entry| source.equivalent(entry.node_id.as_ref()))
        else {
            return false;
        };
        let found = match entry.references.table.find_entry(
            hasher.hash_one((&reference_type, &target)),
            |edge| {
                reference_type.equivalent(edge.reference_type.as_ref())
                    && target.equivalent(edge.target_node.as_ref())
            },
        ) {
            Ok(found) => {
                drop(found.remove().0);
                true
            }
            Err(_) => false,
        };
        if entry.references.table.is_empty() {
            if let Ok(entry) = index
                .table
                .find_entry(hash, |entry| source.equivalent(entry.node_id.as_ref()))
            {
                drop(entry.remove().0);
            }
        }
        found
    }

    /// Delete both endpoint views and retire removed identifier credit with their payloads.
    pub fn delete_reference<'a>(
        &mut self,
        source: impl IntoNodeIdRef<'a>,
        target: impl IntoNodeIdRef<'a>,
        reference_type: impl IntoNodeIdRef<'a>,
    ) -> bool {
        let source = source.into_node_id_ref();
        let target = target.into_node_id_ref();
        let reference_type = reference_type.into_node_id_ref();
        let forward = Self::remove_edge(
            &mut self.by_source,
            source,
            target,
            reference_type,
            &self.hasher,
        );
        let inverse = Self::remove_edge(
            &mut self.by_target,
            target,
            source,
            reference_type,
            &self.hasher,
        );
        forward || inverse
    }

    /// Remove this node's endpoint views, optionally removing other endpoints' references.
    /// With false, remaining endpoints may continue to reference the deleted identity.
    pub fn delete_node_references<'a>(
        &mut self,
        node: impl IntoNodeIdRef<'a>,
        delete_target_references: bool,
    ) -> bool {
        let node = node.into_node_id_ref();
        let hash = self.hasher.hash_one(node);
        let source = self
            .by_source
            .table
            .find_entry(hash, |entry| node.equivalent(entry.node_id.as_ref()))
            .ok()
            .map(|entry| entry.remove().0);
        let target = self
            .by_target
            .table
            .find_entry(hash, |entry| node.equivalent(entry.node_id.as_ref()))
            .ok()
            .map(|entry| entry.remove().0);
        let found = source.is_some() || target.is_some();
        if delete_target_references {
            if let Some(source) = &source {
                for edge in source.references.table.iter() {
                    Self::remove_edge(
                        &mut self.by_target,
                        edge.target_node.as_ref().into_node_id_ref(),
                        node,
                        edge.reference_type.as_ref().into_node_id_ref(),
                        &self.hasher,
                    );
                }
            }
            if let Some(target) = &target {
                for edge in target.references.table.iter() {
                    Self::remove_edge(
                        &mut self.by_source,
                        edge.target_node.as_ref().into_node_id_ref(),
                        node,
                        edge.reference_type.as_ref().into_node_id_ref(),
                        &self.hasher,
                    );
                }
            }
        }
        found
    }

    /// Query a forward relationship with borrowed, kind-exact identities.
    pub fn has_reference<'a>(
        &self,
        source: impl IntoNodeIdRef<'a>,
        target: impl IntoNodeIdRef<'a>,
        reference_type: impl IntoNodeIdRef<'a>,
    ) -> bool {
        Self::entry(&self.by_source, source.into_node_id_ref(), &self.hasher).is_some_and(|entry| {
            Self::contains(
                entry,
                target.into_node_id_ref(),
                reference_type.into_node_id_ref(),
                &self.hasher,
            )
        })
    }

    /// Iterate resident fields without cloning identities or an owned filter.
    /// Borrow exact forward targets without a type-tree lock, key clone or scratch allocation.
    pub fn forward_targets(
        &self,
        source: &NodeId,
        kind: opcua_types::ReferenceTypeId,
    ) -> impl Iterator<Item = &NodeId> {
        let kind = NodeId::from(kind);
        Self::entry(&self.by_source, source.into_node_id_ref(), &self.hasher)
            .into_iter()
            .flat_map(|entry| entry.references.iter())
            .filter(move |edge| edge.reference_type.as_ref() == &kind)
            .map(|edge| edge.target_node.as_ref())
    }

    /// Traverse selected directions and optional exact or subtype reference filters.
    pub fn find_references<'a: 'b, 'b>(
        &'a self,
        source: impl IntoNodeIdRef<'b>,
        filter: Option<(&'b NodeId, bool)>,
        type_tree: &'b dyn TypeTree,
        direction: BrowseDirection,
    ) -> impl Iterator<Item = ReferenceRef<'a>> + 'b {
        let source = source.into_node_id_ref();
        ReferenceIterator {
            filter,
            type_tree,
            iter_s: matches!(direction, BrowseDirection::Both | BrowseDirection::Forward)
                .then(|| Self::entry(&self.by_source, source, &self.hasher))
                .flatten()
                .map(|entry| entry.references.table.iter()),
            iter_t: matches!(direction, BrowseDirection::Both | BrowseDirection::Inverse)
                .then(|| Self::entry(&self.by_target, source, &self.hasher))
                .flatten()
                .map(|entry| entry.references.table.iter()),
        }
    }
}

struct ReferenceIterator<'a, 'b> {
    filter: Option<(&'b NodeId, bool)>,
    type_tree: &'b dyn TypeTree,
    iter_s: Option<hashbrown::hash_table::Iter<'a, StoredReference>>,
    iter_t: Option<hashbrown::hash_table::Iter<'a, StoredReference>>,
}

impl<'a> Iterator for ReferenceIterator<'a, '_> {
    type Item = ReferenceRef<'a>;
    fn next(&mut self) -> Option<Self::Item> {
        loop {
            let (edge, direction) =
                if let Some(edge) = self.iter_s.as_mut().and_then(Iterator::next) {
                    (edge, ReferenceDirection::Forward)
                } else {
                    self.iter_s = None;
                    (
                        self.iter_t.as_mut().and_then(Iterator::next)?,
                        ReferenceDirection::Inverse,
                    )
                };
            if self.filter.is_some_and(|(filter, subtypes)| {
                if subtypes {
                    !self
                        .type_tree
                        .is_subtype_of(edge.reference_type.as_ref(), filter)
                } else {
                    edge.reference_type.as_ref() != filter
                }
            }) {
                continue;
            }
            return Some(ReferenceRef {
                reference_type: edge.reference_type.as_ref(),
                target_node: edge.target_node.as_ref(),
                direction,
            });
        }
    }

    fn size_hint(&self) -> (usize, Option<usize>) {
        let source = self.iter_s.as_ref().map_or(0, ExactSizeIterator::len);
        let target = self.iter_t.as_ref().map_or(0, ExactSizeIterator::len);
        (0, source.checked_add(target))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ng_gateway_runtime::admission::ByteLease;

    #[test]
    fn staged_reference_graph_preserves_dangling_halves_and_original_on_quota_failure(
    ) -> EncodingResult<()> {
        let budget = {
            let root = ByteBudget::control_bytes().expect("test root layout");
            ByteBudget::try_new(root.checked_add(1024 * 1024).expect("test quota total"))
                .expect("test budget admission")
        };
        let source = NodeId::new(2, "source");
        let target = NodeId::new(2, "target");
        let kind = NodeId::new(2, 47u32);
        let mut original = References::new(&budget);
        assert!(original.insert_reference(&source, &target, &kind)?);
        assert!(original.delete_node_references(&target, false));
        let baseline = budget.used_bytes();
        let mut staged = original.try_clone()?;
        assert!(staged.has_reference(&source, &target, &kind));
        assert!(References::entry(
            &staged.by_target,
            (&target).into_node_id_ref(),
            &staged.hasher
        )
        .is_none());
        assert!(staged.insert_reference(&source, &target, &kind)?);
        assert!(References::entry(
            &original.by_target,
            (&target).into_node_id_ref(),
            &original.hasher
        )
        .is_none());
        drop(staged);
        assert_eq!(budget.used_bytes(), baseline);
        let pressure = budget.reserve(budget.limit() - baseline).ok_or_else(|| {
            Error::new(
                StatusCode::BadInternalError,
                "Cannot occupy graph test budget",
            )
        })?;
        assert!(
            matches!(original.try_clone(), Err(error) if error.status() == StatusCode::BadEncodingLimitsExceeded)
        );
        assert_eq!(budget.used_bytes(), budget.limit());
        assert!(original.has_reference(&source, &target, &kind));
        assert!(References::entry(
            &original.by_target,
            (&target).into_node_id_ref(),
            &original.hasher
        )
        .is_none());
        drop(pressure);
        drop(original.try_clone()?);
        assert_eq!(budget.used_bytes(), baseline);
        drop(original);
        assert_eq!(
            budget.used_bytes(),
            ByteBudget::control_bytes().expect("root layout")
        );
        Ok(())
    }

    #[test]
    fn reference_payload_refusal_preserves_both_directions_and_recovers() -> EncodingResult<()> {
        let budget = {
            let root = ByteBudget::control_bytes().expect("test root layout");
            ByteBudget::try_new(root.checked_add(1024 * 1024).expect("test quota total"))
                .expect("test budget admission")
        };
        let source = NodeId::new(2, "S".repeat(128));
        let target = NodeId::new(2, "T".repeat(128));
        let another = NodeId::new(2, "U".repeat(128));
        let kind = NodeId::new(2, "R".repeat(128));
        let mut references = References::new(&budget);
        assert!(references.insert_reference(&source, &target, &kind)?);
        let baseline = budget.used_bytes();
        // Allow a new target's table/key, then deny the subsequent edge identifier copy.
        let remaining = std::mem::size_of::<StoredReference>() + 128;
        let mut pressure = ByteLease::new(budget.clone());
        assert!(pressure.grow(budget.limit() - baseline - remaining));
        let pressured = budget.used_bytes();
        assert!(
            matches!(references.insert_reference(&source, &another, &kind), Err(error) if error.status() == StatusCode::BadEncodingLimitsExceeded)
        );
        assert_eq!(budget.used_bytes(), pressured);
        assert!(references.has_reference(&source, &target, &kind));
        assert!(!references.has_reference(&source, &another, &kind));
        assert!(References::entry(
            &references.by_target,
            (&another).into_node_id_ref(),
            &references.hasher
        )
        .is_none());
        drop(pressure);
        assert!(references.insert_reference(&source, &another, &kind)?);
        let mut pressure = ByteLease::new(budget.clone());
        assert!(pressure.grow(budget.limit() - budget.used_bytes()));
        assert!(!references.insert_reference(&source, &another, &kind)?);
        assert!(
            matches!(references.insert_reference(&source, &source, &kind), Err(error) if error.status() == StatusCode::BadReferenceNotAllowed)
        );
        drop(pressure);
        drop(references);
        assert_eq!(
            budget.used_bytes(),
            ByteBudget::control_bytes().expect("root layout")
        );
        Ok(())
    }

    #[test]
    fn reference_delete_retires_actual_payload_and_nested_tables() -> EncodingResult<()> {
        let budget = {
            let root = ByteBudget::control_bytes().expect("test root layout");
            ByteBudget::try_new(root.checked_add(1024 * 1024).expect("test quota total"))
                .expect("test budget admission")
        };
        let source = NodeId::new(2, "source-string");
        let target = NodeId::new(2, opcua_types::ByteString::from(vec![0xff, 0, 42]));
        let kind = NodeId::new(2, 47u32);
        let mut references = References::new(&budget);
        assert!(references.insert_reference(&source, &target, &kind)?);
        let held = budget.used_bytes();
        assert!(references.delete_reference(&source, &target, &kind));
        assert!(!references.has_reference(&source, &target, &kind));
        assert_eq!(references.by_source.table.len(), 0);
        assert_eq!(references.by_target.table.len(), 0);
        let retained_tables =
            references.by_source.lease.bytes() + references.by_target.lease.bytes();
        assert_eq!(
            budget.used_bytes(),
            retained_tables + ByteBudget::control_bytes().expect("root layout")
        );
        assert!(retained_tables < held);
        assert!(!references.delete_reference(&source, &target, &kind));
        assert!(references.insert_reference(&source, &target, &kind)?);
        assert!(references.delete_node_references(&source, true));
        assert_eq!(
            budget.used_bytes(),
            retained_tables + ByteBudget::control_bytes().expect("root layout")
        );
        drop(references);
        assert_eq!(
            budget.used_bytes(),
            ByteBudget::control_bytes().expect("root layout")
        );
        Ok(())
    }

    #[test]
    fn reference_delete_without_target_cleanup_preserves_remaining_endpoint_and_repairs_missing_half(
    ) -> EncodingResult<()> {
        let budget = {
            let root = ByteBudget::control_bytes().expect("test root layout");
            ByteBudget::try_new(root.checked_add(1024 * 1024).expect("test quota total"))
                .expect("test budget admission")
        };
        let source = NodeId::new(2, "source");
        let target = NodeId::new(2, "target");
        let kind = NodeId::new(0, 47u32);
        let mut references = References::new(&budget);
        references.insert_reference(&source, &target, &kind)?;
        assert!(references.delete_node_references(&target, false));
        assert!(references.has_reference(&source, &target, &kind));
        assert!(References::entry(
            &references.by_target,
            (&target).into_node_id_ref(),
            &references.hasher
        )
        .is_none());
        assert!(references.insert_reference(&source, &target, &kind)?);
        assert!(!references.insert_reference(&source, &target, &kind)?);
        let entry = References::entry(
            &references.by_target,
            (&target).into_node_id_ref(),
            &references.hasher,
        )
        .ok_or_else(|| {
            Error::new(
                StatusCode::BadInternalError,
                "Missing repaired inverse endpoint",
            )
        })?;
        assert_eq!(entry.references.table.len(), 1);
        assert!(references.delete_node_references(&target, true));
        assert!(!references.has_reference(&source, &target, &kind));
        drop(references);
        assert_eq!(
            budget.used_bytes(),
            ByteBudget::control_bytes().expect("root layout")
        );
        Ok(())
    }

    #[test]
    fn reference_table_collision_deletion_reuses_data_slots_and_growth_refuses_before_factory(
    ) -> EncodingResult<()> {
        let budget = {
            let root = ByteBudget::control_bytes().expect("test root layout");
            ByteBudget::try_new(root.checked_add(1024 * 1024).expect("test quota total"))
                .expect("test budget admission")
        };
        let mut table = AdmittedTable::<usize>::new(&budget);
        for value in 0..112 {
            table.insert_with(0, |_| 0, || Ok(value))?;
        }
        let held = budget.used_bytes();
        for value in 1..112 {
            assert_eq!(table.remove(0, |entry| *entry == value), Some(value));
        }
        assert_eq!(budget.used_bytes(), held);
        let mut pressure = ByteLease::new(budget.clone());
        assert!(pressure.grow(budget.limit() - held));
        for value in 1..112 {
            table.insert_with(0, |_| 0, || Ok(value))?;
        }
        assert_eq!(budget.used_bytes(), budget.limit());
        let called = std::cell::Cell::new(false);
        assert!(matches!(
            table.insert_with(0, |_| 0, || { called.set(true); Ok(112) }),
            Err(error) if error.status() == StatusCode::BadEncodingLimitsExceeded
        ));
        assert!(!called.get());
        assert_eq!(table.len(), 112);
        for value in 0..112 {
            assert_eq!(table.find(0, |entry| *entry == value), Some(&value));
        }
        drop(pressure);
        table.insert_with(0, |_| 0, || Ok(112))?;
        assert_eq!(table.find(0, |entry| *entry == 112), Some(&112));
        drop(table);
        assert_eq!(
            budget.used_bytes(),
            ByteBudget::control_bytes().expect("root layout")
        );
        Ok(())
    }
}
