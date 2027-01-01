//! Original-domain, coherent point and wire-identity indexes for one live server incarnation.

use crate::sample_metadata::metadata_node_id;
use ng_gateway_runtime::admission::ByteBudget;
use ng_gateway_sdk::northward::model::PointMeta;
use opcua_nodes::allocation::table::AdmittedTable;
use opcua_types::{
    admission::{buffer::StagedVec, shared::SharedDecoded, DecodeScope, Decoded},
    EncodingResult, Error, NodeId, StatusCode,
};
use parking_lot::{RwLock, RwLockReadGuard};
use std::{collections::hash_map::RandomState, hash::BuildHasher};
use uuid::Uuid;

/// A stable identity and its point owner retain their original backing through the last reader.
#[derive(Debug)]
pub struct NodeBinding {
    pub point_id: i32,
    pub node_id: Decoded<NodeId>,
    /// Bound once per resident node. No formatting or allocation during a value update.
    pub metadata_id: Decoded<NodeId>,
    pub meta: PointMeta,
}

impl NodeBinding {
    fn new(
        meta: &PointMeta,
        node_id: Decoded<NodeId>,
        scope: &DecodeScope,
    ) -> EncodingResult<Self> {
        let metadata_id = metadata_node_id(node_id.as_ref(), node_id.allocation_budget())?;
        Ok(Self {
            metadata_id,
            point_id: meta.point_id,
            node_id,
            meta: PointMeta {
                point_id: meta.point_id,
                channel_id: meta.channel_id,
                channel_name: scope.arc_str(meta.channel_name.as_ref())?.into(),
                device_id: meta.device_id,
                device_name: scope.arc_str(meta.device_name.as_ref())?.into(),
                point_name: scope.arc_str(meta.point_name.as_ref())?.into(),
                point_key: scope.arc_str(meta.point_key.as_ref())?.into(),
                data_type: meta.data_type,
                point_type: meta.point_type,
                access_mode: meta.access_mode,
                unit: meta
                    .unit
                    .as_ref()
                    .map(|value| scope.arc_str(value.as_ref()))
                    .transpose()?
                    .map(Into::into),
                min_value: meta.min_value,
                max_value: meta.max_value,
                transform: meta.transform,
                description: meta
                    .description
                    .as_ref()
                    .map(|value| scope.arc_str(value.as_ref()))
                    .transpose()?
                    .map(Into::into),
            },
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum Index {
    Point,
    Node,
}

#[derive(Debug)]
struct Entry {
    index: Index,
    binding: SharedDecoded<NodeBinding>,
}

impl Entry {
    fn hash(&self, hasher: &RandomState) -> u64 {
        match self.index {
            Index::Point => hasher.hash_one((Index::Point, self.binding.point_id)),
            Index::Node => hasher.hash_one((Index::Node, self.binding.node_id.as_ref())),
        }
    }

    fn equivalent(&self, other: &Self) -> bool {
        self.index == other.index
            && match self.index {
                Index::Point => self.binding.point_id == other.binding.point_id,
                Index::Node => self.binding.node_id.as_ref() == other.binding.node_id.as_ref(),
            }
    }
}

#[derive(Debug)]
struct State {
    incarnation: Option<Uuid>,
    entries: AdmittedTable<Entry>,
}

/// One synchronous view of an installed node index. It cannot outlive
/// its read lock and never crosses a host callback or a suspension.
pub(super) struct Bindings<'a> {
    state: RwLockReadGuard<'a, State>,
    hasher: &'a RandomState,
}

impl Bindings<'_> {
    pub(super) fn point(&self, point_id: i32) -> Option<&SharedDecoded<NodeBinding>> {
        self.state
            .entries
            .find(self.hasher.hash_one((Index::Point, point_id)), |entry| {
                entry.index == Index::Point && entry.binding.point_id == point_id
            })
            .map(|entry| &entry.binding)
    }
}

/// Both indexes, model mutations and incarnation transitions use the same lock.
/// Every variable allocation is admitted by the connector's original native domain.
#[derive(Debug)]
pub struct NodeCache {
    state: RwLock<State>,
    budget: ByteBudget,
    hasher: RandomState,
}

impl NodeCache {
    /// Bind cache backing to the original connector domain without allocating buckets.
    pub fn new(budget: &ByteBudget) -> Self {
        Self {
            state: RwLock::new(State {
                incarnation: None,
                entries: AdmittedTable::new(budget),
            }),
            budget: budget.clone(),
            hasher: RandomState::new(),
        }
    }

    /// The fixed connector owner persists; no old model binding becomes a new model binding.
    pub fn begin_attempt(&self, incarnation: Uuid) {
        let mut state = self.state.write();
        state.entries = AdmittedTable::new(&self.budget);
        state.incarnation = Some(incarnation);
    }

    /// A late shutdown cannot retire the bindings of a later server attempt.
    pub fn end_attempt(&self, incarnation: Uuid) {
        let mut state = self.state.write();
        if state.incarnation == Some(incarnation) {
            state.incarnation = None;
            state.entries = AdmittedTable::new(&self.budget);
        }
    }

    /// Original domain used by every retained identity, shared block and index bucket.
    pub fn allocation_budget(&self) -> &ByteBudget {
        &self.budget
    }

    /// Check the owner once for a group of local point lookups.
    pub(super) fn bindings(&self, incarnation: Uuid) -> Option<Bindings<'_>> {
        let state = self.state.read();
        (state.incarnation == Some(incarnation)).then_some(Bindings {
            state,
            hasher: &self.hasher,
        })
    }

    /// Reverse lookup rejects callbacks retained by a different server incarnation.
    pub fn binding_for_node(
        &self,
        incarnation: Uuid,
        node_id: &NodeId,
    ) -> Option<SharedDecoded<NodeBinding>> {
        let state = self.state.read();
        if state.incarnation != Some(incarnation) {
            return None;
        }
        state
            .entries
            .find(self.hasher.hash_one((Index::Node, node_id)), |entry| {
                entry.index == Index::Node && entry.binding.node_id.as_ref() == node_id
            })
            .map(|entry| entry.binding.clone())
    }

    /// Admit the entire replacement before calling the model's transactional installer.
    /// The callback must preserve its old model on Err. After it succeeds, index commit is infallible.
    pub fn materialize(
        &self,
        incarnation: Uuid,
        meta: &PointMeta,
        node_id: Decoded<NodeId>,
        install_model: impl FnOnce(&NodeBinding, Option<&NodeBinding>) -> EncodingResult<()>,
    ) -> EncodingResult<SharedDecoded<NodeBinding>> {
        let point_id = meta.point_id;
        if !ByteBudget::is_same_domain(node_id.allocation_budget(), &self.budget) {
            return Err(Error::new(
                StatusCode::BadInvalidArgument,
                "Point identity belongs to another allocation domain",
            ));
        }
        let mut state = self.state.write();
        if state.incarnation != Some(incarnation) {
            return Err(Error::new(
                StatusCode::BadInvalidState,
                "Point model belongs to a retired server incarnation",
            ));
        }
        if state
            .entries
            .find(
                self.hasher.hash_one((Index::Node, node_id.as_ref())),
                |entry| {
                    entry.index == Index::Node
                        && entry.binding.node_id.as_ref() == node_id.as_ref()
                        && entry.binding.point_id != point_id
                },
            )
            .is_some()
        {
            return Err(Error::new(
                StatusCode::BadNodeIdExists,
                "Wire identity is already owned by another gateway point",
            ));
        }
        let old = state
            .entries
            .find(self.hasher.hash_one((Index::Point, point_id)), |entry| {
                entry.index == Index::Point && entry.binding.point_id == point_id
            })
            .map(|entry| entry.binding.clone());
        let binding = SharedDecoded::build(DecodeScope::new(&self.budget), |scope| {
            NodeBinding::new(meta, node_id, scope)
        })?;
        let mut ready = StagedVec::new(&DecodeScope::new(&self.budget), 2)?;
        ready.push_with(|| {
            Ok(Entry {
                index: Index::Point,
                binding: binding.clone(),
            })
        })?;
        ready.push_with(|| {
            Ok(Entry {
                index: Index::Node,
                binding: binding.clone(),
            })
        })?;
        let prepared = state.entries.prepare_upsert_staged(
            ready,
            |entry| entry.hash(&self.hasher),
            Entry::equivalent,
        )?;
        install_model(binding.as_ref(), old.as_ref().map(|old| old.as_ref()))?;
        prepared.commit();
        if let Some(old) = old {
            state.entries.remove(
                self.hasher.hash_one((Index::Node, old.node_id.as_ref())),
                |entry| entry.index == Index::Node && SharedDecoded::ptr_eq(&entry.binding, &old),
            );
        }
        Ok(binding)
    }

    /// Retire model and both indexes under the same barrier without allocating a new key.
    pub fn remove(
        &self,
        incarnation: Uuid,
        point_id: i32,
        remove_model: impl FnOnce(&NodeId),
    ) -> Option<SharedDecoded<NodeBinding>> {
        let mut state = self.state.write();
        if state.incarnation != Some(incarnation) {
            return None;
        }
        let binding = state
            .entries
            .find(self.hasher.hash_one((Index::Point, point_id)), |entry| {
                entry.index == Index::Point && entry.binding.point_id == point_id
            })?
            .binding
            .clone();
        remove_model(binding.node_id.as_ref());
        for (index, hash) in [
            (Index::Point, self.hasher.hash_one((Index::Point, point_id))),
            (
                Index::Node,
                self.hasher
                    .hash_one((Index::Node, binding.node_id.as_ref())),
            ),
        ] {
            state.entries.remove(hash, |entry| {
                entry.index == index && SharedDecoded::ptr_eq(&entry.binding, &binding)
            });
        }
        Some(binding)
    }

    /// Remove unauthorized points and both indexes without allocating a revocation snapshot.
    /// The predicate reads one immutable authority snapshot for the complete operation.
    pub fn retain(
        &self,
        incarnation: Uuid,
        keep: impl Fn(i32) -> bool,
        mut remove_model: impl FnMut(&NodeId),
    ) {
        let mut state = self.state.write();
        if state.incarnation != Some(incarnation) {
            return;
        }
        state.entries.retain(|entry| {
            if keep(entry.binding.point_id) {
                return true;
            }
            if entry.index == Index::Point {
                remove_model(entry.binding.node_id.as_ref());
            }
            false
        });
    }

    /// Retain admitted snapshot slots and original shared identities; sort without formatting keys.
    pub fn snapshot(
        &self,
        incarnation: Uuid,
        scope: DecodeScope,
    ) -> EncodingResult<Decoded<Vec<SharedDecoded<NodeBinding>>>> {
        let state = self.state.read();
        if state.incarnation != Some(incarnation) {
            return Ok(scope.finish(Vec::new()));
        }
        let mut ready = StagedVec::new(&scope, state.entries.len() / 2)?;
        if state.incarnation == Some(incarnation) {
            for entry in state
                .entries
                .iter()
                .filter(|entry| entry.index == Index::Point)
            {
                ready.push_with(|| Ok(entry.binding.clone()))?;
            }
        }
        ready
            .as_mut()
            .sort_unstable_by_key(|binding| binding.point_id);
        ready.finish()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ng_gateway_models::value::data_type::DataType;
    use ng_gateway_sdk::southward::types::{AccessMode, DataPointType};
    use std::{cell::Cell, ptr, thread};

    fn metadata(point_id: i32) -> PointMeta {
        PointMeta {
            point_id,
            channel_id: 1,
            channel_name: "channel".into(),
            device_id: 1,
            device_name: "device".into(),
            point_name: "point".into(),
            point_key: "key".into(),
            data_type: DataType::Float64,
            point_type: DataPointType::Telemetry,
            access_mode: AccessMode::ReadWrite,
            unit: Some("℃".into()),
            min_value: None,
            max_value: None,
            transform: Default::default(),
            description: Some("committed description".into()),
        }
    }

    fn fixture() -> (ByteBudget, NodeCache, Uuid) {
        let budget = {
            let root = ByteBudget::control_bytes().expect("test root layout");
            ByteBudget::try_new(root.checked_add(1024 * 1024).expect("test quota total"))
                .expect("test budget admission")
        };
        let cache = NodeCache::new(&budget);
        let incarnation = Uuid::new_v4();
        cache.begin_attempt(incarnation);
        (budget, cache, incarnation)
    }

    #[test]
    fn committed_metadata_has_its_own_admitted_backing_through_the_last_reader(
    ) -> EncodingResult<()> {
        let (budget, cache, incarnation) = fixture();
        let mut input = metadata(1);
        input.point_name = "原始点位".into();
        let committed =
            cache.materialize(incarnation, &input, identity(&budget, "point")?, |_, _| {
                Ok(())
            })?;
        assert_eq!(committed.meta, input);
        assert!(!ptr::eq::<str>(
            committed.meta.channel_name.as_ref(),
            input.channel_name.as_ref()
        ));
        assert!(!ptr::eq::<str>(
            committed.meta.point_name.as_ref(),
            input.point_name.as_ref(),
        ));
        input.point_name = "replacement source definition".into();
        assert_eq!(committed.meta.point_name.as_ref(), "原始点位");
        let reader = committed.clone();
        cache.end_attempt(incarnation);
        drop(cache);
        drop(committed);
        drop(input);
        assert!(budget.used_bytes() > ByteBudget::control_bytes().expect("root layout"));
        assert_eq!(reader.meta.point_name.as_ref(), "原始点位");
        drop(reader);
        assert_eq!(
            budget.used_bytes(),
            ByteBudget::control_bytes().expect("root layout")
        );
        Ok(())
    }

    #[test]
    fn same_identity_metadata_refusal_preserves_old_definition_then_recovers() -> EncodingResult<()>
    {
        let (budget, cache, incarnation) = fixture();
        let input = metadata(1);
        let old = cache.materialize(incarnation, &input, identity(&budget, "point")?, |_, _| {
            Ok(())
        })?;
        let mut replacement = input.clone();
        replacement.point_name = "replacement name".into();
        replacement.description = Some("new committed description".into());
        let id = identity(&budget, "point")?;
        let pressure = budget
            .reserve(budget.limit() - budget.used_bytes())
            .expect("metadata pressure");
        let called = Cell::new(false);
        assert!(
            matches!(cache.materialize(incarnation,&replacement,id,|_,_|{called.set(true);Ok(())}),Err(error) if error.status()==StatusCode::BadEncodingLimitsExceeded)
        );
        assert!(!called.get());
        assert_eq!(
            cache
                .bindings(incarnation)
                .and_then(|view| view.point(1).cloned())
                .expect("old binding")
                .meta,
            input
        );
        drop(pressure);
        let new = cache.materialize(
            incarnation,
            &replacement,
            identity(&budget, "point")?,
            |binding, prior| {
                assert_eq!(binding.meta, replacement);
                assert_eq!(prior.map(|binding| &binding.meta), Some(&input));
                Ok(())
            },
        )?;
        assert_eq!(new.meta, replacement);
        assert_eq!(old.meta, input);
        assert!(SharedDecoded::ptr_eq(
            &cache
                .bindings(incarnation)
                .and_then(|view| view.point(1).cloned())
                .expect("new binding"),
            &new
        ));
        Ok(())
    }

    fn identity(budget: &ByteBudget, text: &str) -> EncodingResult<Decoded<NodeId>> {
        Decoded::try_from((2, format_args!("{text}"), DecodeScope::new(budget)))
    }

    #[test]
    fn one_view_holds_only_its_incarnation_and_never_pins_the_next_chunk() -> EncodingResult<()> {
        let (budget, cache, incarnation) = fixture();
        let mut originals = Vec::new();
        for id in 1..=129 {
            originals.push(cache.materialize(
                incarnation,
                &metadata(id),
                identity(&budget, &format!("d/{id}"))?,
                |_, _| Ok(()),
            )?);
        }
        let resident = budget.used_bytes();
        for batch in originals.chunks(64) {
            {
                let view = cache.bindings(incarnation).expect("installed driver");
                assert!(cache.state.try_write().is_none());
                for binding in batch {
                    assert!(view
                        .point(binding.point_id)
                        .is_some_and(|current| SharedDecoded::ptr_eq(current, binding)));
                }
                assert!(view.point(130).is_none());
            }
            assert!(cache.state.try_write().is_some());
            assert_eq!(resident, budget.used_bytes());
        }
        let mut renamed = metadata(65);
        renamed.point_key = "replacement".into();
        let updated = cache.materialize(
            incarnation,
            &renamed,
            identity(&budget, "d/new-key")?,
            |_, old| {
                assert_eq!(
                    old.map(|prior| prior.node_id.as_ref()),
                    Some(originals[64].node_id.as_ref())
                );
                Ok(())
            },
        )?;
        {
            let current = cache.bindings(incarnation).expect("same incarnation");
            let installed = current.point(65).expect("renamed node");
            assert!(!SharedDecoded::ptr_eq(installed, &originals[64]));
            assert!(SharedDecoded::ptr_eq(installed, &updated));
        }
        let replacement = Uuid::new_v4();
        cache.begin_attempt(replacement);
        assert!(cache.bindings(incarnation).is_none());
        assert!(cache
            .bindings(replacement)
            .expect("replacement")
            .point(65)
            .is_none());
        Ok(())
    }

    #[test]
    fn upsert_keeps_both_directions_in_sync() -> EncodingResult<()> {
        let (budget, cache, incarnation) = fixture();
        let a = cache.materialize(
            incarnation,
            &metadata(1),
            identity(&budget, "ch/dev/a")?,
            |_, _| Ok(()),
        )?;
        let b = cache.materialize(
            incarnation,
            &metadata(2),
            identity(&budget, "ch/dev/b")?,
            |_, _| Ok(()),
        )?;
        assert!(SharedDecoded::ptr_eq(
            &cache
                .bindings(incarnation)
                .and_then(|view| view.point(1).cloned())
                .expect("point1"),
            &a
        ));
        assert_eq!(
            cache
                .binding_for_node(incarnation, b.node_id.as_ref())
                .map(|binding| binding.point_id),
            Some(2)
        );
        Ok(())
    }

    #[test]
    fn duplicate_wire_identity_cannot_steal_an_existing_point() -> EncodingResult<()> {
        let (budget, cache, incarnation) = fixture();
        let a = cache.materialize(
            incarnation,
            &metadata(1),
            identity(&budget, "ch/dev/shared")?,
            |_, _| Ok(()),
        )?;
        let called = Cell::new(false);
        assert!(
            matches!(cache.materialize(incarnation, &metadata(2),identity(&budget,"ch/dev/shared")?,|_,_|{called.set(true);Ok(())}),Err(error) if error.status()==StatusCode::BadNodeIdExists)
        );
        assert!(!called.get());
        assert_eq!(
            cache
                .binding_for_node(incarnation, a.node_id.as_ref())
                .map(|binding| binding.point_id),
            Some(1)
        );
        assert!(cache
            .bindings(incarnation)
            .and_then(|view| view.point(2).cloned())
            .is_none());
        Ok(())
    }

    #[test]
    fn upsert_replaces_old_reverse_mapping() -> EncodingResult<()> {
        let (budget, cache, incarnation) = fixture();
        let old = cache.materialize(
            incarnation,
            &metadata(1),
            identity(&budget, "old")?,
            |_, _| Ok(()),
        )?;
        let new = cache.materialize(
            incarnation,
            &metadata(1),
            identity(&budget, "new")?,
            |_, prior| {
                assert_eq!(
                    prior.map(|binding| binding.node_id.as_ref()),
                    Some(old.node_id.as_ref())
                );
                Ok(())
            },
        )?;
        assert_eq!(
            cache
                .binding_for_node(incarnation, old.node_id.as_ref())
                .map(|binding| binding.point_id),
            None
        );
        assert_eq!(
            cache
                .binding_for_node(incarnation, new.node_id.as_ref())
                .map(|binding| binding.point_id),
            Some(1)
        );
        Ok(())
    }

    #[test]
    fn point_removal_clears_reverse() -> EncodingResult<()> {
        let (budget, cache, incarnation) = fixture();
        let old = cache.materialize(
            incarnation,
            &metadata(1),
            identity(&budget, "old")?,
            |_, _| Ok(()),
        )?;
        cache.remove(incarnation, 1, |id| assert_eq!(id, old.node_id.as_ref()));
        assert!(cache
            .bindings(incarnation)
            .and_then(|view| view.point(1).cloned())
            .is_none());
        assert_eq!(
            cache
                .binding_for_node(incarnation, old.node_id.as_ref())
                .map(|binding| binding.point_id),
            None
        );
        Ok(())
    }

    #[test]
    fn snapshot_is_sorted_without_cloning_or_formatting_identity_backing() -> EncodingResult<()> {
        let (budget, cache, incarnation) = fixture();
        let held = cache.materialize(
            incarnation,
            &metadata(3),
            identity(&budget, "通道一/1号温湿度计/湿度")?,
            |_, _| Ok(()),
        )?;
        cache.materialize(
            incarnation,
            &metadata(1),
            identity(&budget, "a")?,
            |_, _| Ok(()),
        )?;
        let snapshot = cache.snapshot(incarnation, DecodeScope::new(&budget))?;
        assert_eq!(
            snapshot
                .iter()
                .map(|binding| binding.point_id)
                .collect::<Vec<_>>(),
            [1, 3]
        );
        assert!(SharedDecoded::ptr_eq(&held, &snapshot[1]));
        assert_eq!(
            snapshot[1].node_id.to_string(),
            "ns=2;s=通道一/1号温湿度计/湿度"
        );
        Ok(())
    }

    #[test]
    fn quota_and_model_refusal_preserve_old_binding_before_any_publication() -> EncodingResult<()> {
        let (budget, cache, incarnation) = fixture();
        let old = cache.materialize(
            incarnation,
            &metadata(1),
            identity(&budget, "old")?,
            |_, _| Ok(()),
        )?;
        let candidate = identity(&budget, "new")?;
        let held = budget
            .reserve(budget.limit() - budget.used_bytes())
            .expect("domain pressure");
        let called = Cell::new(false);
        assert!(
            matches!(cache.materialize(incarnation, &metadata(1),candidate,|_,_|{called.set(true);Ok(())}),Err(error) if error.status()==StatusCode::BadEncodingLimitsExceeded)
        );
        assert!(!called.get());
        drop(held);
        assert!(
            matches!(cache.materialize(incarnation, &metadata(1),identity(&budget,"new")?,|_,_|Err(Error::new(StatusCode::BadOutOfMemory,"model admission refused"))),Err(error) if error.status()==StatusCode::BadOutOfMemory)
        );
        assert!(SharedDecoded::ptr_eq(
            &cache
                .bindings(incarnation)
                .and_then(|view| view.point(1).cloned())
                .expect("old survives"),
            &old
        ));
        assert_eq!(
            cache
                .binding_for_node(incarnation, old.node_id.as_ref())
                .map(|binding| binding.point_id),
            Some(1)
        );
        assert_eq!(
            cache
                .binding_for_node(incarnation, identity(&budget, "new")?.as_ref())
                .map(|binding| binding.point_id),
            None
        );
        Ok(())
    }

    #[test]
    fn foreign_domain_and_retired_attempt_cannot_invoke_model_factory() -> EncodingResult<()> {
        let (budget, cache, incarnation) = fixture();
        let foreign = {
            let root = ByteBudget::control_bytes().expect("test root layout");
            ByteBudget::try_new(root.checked_add(1024 * 1024).expect("test quota total"))
                .expect("test budget admission")
        };
        let called = Cell::new(false);
        assert!(
            matches!(cache.materialize(incarnation, &metadata(1),identity(&foreign,"foreign")?,|_,_|{called.set(true);Ok(())}),Err(error) if error.status()==StatusCode::BadInvalidArgument)
        );
        let old = cache.materialize(
            incarnation,
            &metadata(1),
            identity(&budget, "old")?,
            |_, _| Ok(()),
        )?;
        let next = Uuid::new_v4();
        cache.begin_attempt(next);
        cache.end_attempt(incarnation);
        assert!(cache
            .bindings(incarnation)
            .and_then(|view| view.point(1).cloned())
            .is_none());
        assert_eq!(
            cache
                .binding_for_node(incarnation, old.node_id.as_ref())
                .map(|binding| binding.point_id),
            None
        );
        assert!(
            matches!(cache.materialize(incarnation, &metadata(1),identity(&budget,"retired")?,|_,_|{called.set(true);Ok(())}),Err(error) if error.status()==StatusCode::BadInvalidState)
        );
        assert!(!called.get());
        cache.materialize(next, &metadata(2), identity(&budget, "current")?, |_, _| {
            Ok(())
        })?;
        assert!(cache
            .bindings(next)
            .and_then(|view| view.point(2).cloned())
            .is_some());
        assert_eq!(old.node_id.to_string(), "ns=2;s=old");
        drop(cache);
        assert!(budget.used_bytes() > ByteBudget::control_bytes().expect("root layout"));
        drop(old);
        assert_eq!(
            budget.used_bytes(),
            ByteBudget::control_bytes().expect("root layout")
        );
        Ok(())
    }

    #[test]
    fn concurrent_independent_point_updates_keep_both_indexes() -> EncodingResult<()> {
        let (budget, cache, incarnation) = fixture();
        thread::scope(|scope| -> EncodingResult<()> {
            let mut threads = Vec::new();
            for point in 0..8 {
                let budget = &budget;
                let cache = &cache;
                threads.push(scope.spawn(move || -> EncodingResult<()> {
                    for revision in 0..64 {
                        let id = Decoded::try_from((
                            2,
                            format_args!("point/{point}/{revision}"),
                            DecodeScope::new(budget),
                        ))?;
                        let binding =
                            cache.materialize(incarnation, &metadata(point), id, |_, _| Ok(()))?;
                        assert_eq!(
                            cache
                                .binding_for_node(incarnation, binding.node_id.as_ref())
                                .map(|binding| binding.point_id),
                            Some(point)
                        );
                    }
                    Ok(())
                }));
            }
            for thread in threads {
                thread.join().expect("point updater")?;
            }
            Ok(())
        })?;
        assert_eq!(
            cache
                .snapshot(incarnation, DecodeScope::new(&budget))?
                .len(),
            8
        );
        Ok(())
    }
}
