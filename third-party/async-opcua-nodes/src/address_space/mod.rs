//! Implementation of [AddressSpace], and in-memory OPC-UA address space.

use crate::import::{ImportedItem, NodeSetImport};
use opcua_types::namespaces::{mapper::NodeSetNamespaceMapper, NamespaceMap};

pub mod namespaces;

use crate::{
    allocation::table::AdmittedTable, DefaultTypeTree, HasNodeId, NodeInsertTarget, NodeType,
    References, TypeTree,
};
use namespaces::NamespaceOwnership;

use ng_gateway_runtime::admission::ByteBudget;
use std::{collections::VecDeque, hash::BuildHasher, mem::size_of};

use hashbrown::{DefaultHashBuilder, Equivalent, HashSet};
use tracing::{info, warn};

use opcua_types::{
    admission::{buffer::StagedVec, DecodeScope, Decoded},
    node_id::id_ref::IntoNodeIdRef,
    BrowseDirection, EncodingResult, Error, NodeClass, NodeId, QualifiedName, ReferenceTypeId,
    StatusCode,
};

/// Represents an in-memory address space.
pub struct AddressSpace {
    node_map: AdmittedTable<NodeType>,
    namespaces: NamespaceOwnership,
    hasher: DefaultHashBuilder,
    references: References,
}

impl AddressSpace {
    /// Bind resident state to the original server domain without allocating empty storage.
    pub fn new(budget: &ByteBudget) -> Self {
        Self {
            node_map: AdmittedTable::new(budget),
            namespaces: NamespaceOwnership::new(budget),
            references: References::new(budget),
            hasher: DefaultHashBuilder::default(),
        }
    }

    /// Original domain shared by resident nodes, namespaces, references and staging work.
    pub fn allocation_budget(&self) -> &ByteBudget {
        self.node_map.allocation_budget()
    }

    /// Prepare and publish a complete model, preserving the old graph and namespace bindings on error.
    pub fn import_node_set<T: NodeSetImport + ?Sized>(
        &mut self,
        import: &T,
        namespaces: &mut NamespaceMap,
    ) -> EncodingResult<()> {
        let budget = self.allocation_budget().clone();
        if !namespaces.is_admitted_by(&budget) {
            return Err(Error::new(
                StatusCode::BadInvalidArgument,
                "Node import namespace registry belongs to another allocation domain",
            ));
        }
        for (index, uri) in self.namespaces.iter() {
            if namespaces.get_index(uri) != Some(index) {
                return Err(Error::new(
                    StatusCode::BadInvalidArgument,
                    "Node import would rebind an existing namespace",
                ));
            }
        }
        let mut staged_global = namespaces.clone();
        let scope = DecodeScope::new(&budget);
        let (staged_owned, items) = {
            let mut map = NodeSetNamespaceMapper::new(&mut staged_global);
            import.register_namespaces(&mut map)?;
            let mut declared = import.owned_namespaces();
            let temporary = scope.child()?;
            let mut bindings = temporary.vector::<(u16, &str)>(declared.len())?;
            for uri in &mut declared {
                let index = map.namespaces().get_index(uri).ok_or_else(|| {
                    Error::new(
                        StatusCode::BadNodeIdUnknown,
                        "Node import owns an unregistered namespace",
                    )
                })?;
                bindings.push((index, uri));
            }
            let bindings = temporary.finish(bindings);
            let staged_owned = self.namespaces.registered(&bindings)?;
            let mut iterator = import.load(&map)?;
            if !ng_gateway_runtime::admission::ByteBudget::is_same_domain(
                iterator.allocation_budget(),
                &budget,
            ) {
                return Err(Error::new(
                    StatusCode::BadInvalidArgument,
                    "Node import iterator replaced the allocation domain",
                ));
            }
            let limit = budget.limit() / size_of::<ImportedItem>();
            let mut items = StagedVec::new(&scope, limit)?;
            for item in &mut iterator {
                let item = item?;
                items.push_with(|| Ok(item))?;
            }
            (staged_owned, items)
        };
        let count = self.insert_batch(items, staged_owned)?;
        // All remaining publication is infallible under exclusive access to both owners.
        *namespaces = staged_global;
        info!("Imported {count} nodes");
        Ok(())
    }

    /// Publish admitted nodes, references and the supplied immutable namespace snapshot as one batch.
    pub fn insert_batch(
        &mut self,
        items: StagedVec<ImportedItem>,
        namespaces: NamespaceOwnership,
    ) -> EncodingResult<usize> {
        let budget = self.allocation_budget().clone();
        if !ng_gateway_runtime::admission::ByteBudget::is_same_domain(
            items.allocation_budget(),
            &budget,
        ) || !ng_gateway_runtime::admission::ByteBudget::is_same_domain(
            namespaces.allocation_budget(),
            &budget,
        ) {
            return Err(Error::new(
                StatusCode::BadInvalidArgument,
                "Resident batch replaced the allocation domain",
            ));
        }
        for (index, uri) in self.namespaces.iter() {
            if namespaces.uri(index) != Some(uri) {
                return Err(Error::new(
                    StatusCode::BadInvalidArgument,
                    "Resident batch would rebind an existing owned namespace",
                ));
            }
        }
        let scope = DecodeScope::new(&budget);
        let mut selected = scope.vector::<bool>(items.as_slice().len())?;
        let mut count = 0usize;
        {
            let mut seen = AdmittedTable::<&NodeId>::new(&budget);
            for item in items.as_slice() {
                if !ng_gateway_runtime::admission::ByteBudget::is_same_domain(
                    item.node.as_node().allocation_budget(),
                    &budget,
                ) || !ng_gateway_runtime::admission::ByteBudget::is_same_domain(
                    item.references.allocation_budget(),
                    &budget,
                ) || item.references.iter().any(|edge| {
                    !ng_gateway_runtime::admission::ByteBudget::is_same_domain(
                        edge.type_id.allocation_budget(),
                        &budget,
                    ) || !ng_gateway_runtime::admission::ByteBudget::is_same_domain(
                        edge.target_id.allocation_budget(),
                        &budget,
                    )
                }) {
                    return Err(Error::new(
                        StatusCode::BadInvalidArgument,
                        "Node or reference backing belongs to another allocation domain",
                    ));
                }
                let id = item.node.node_id();
                if namespaces.uri(id.namespace).is_none() {
                    return Err(Error::new(
                        StatusCode::BadNodeIdUnknown,
                        "Imported node uses an unowned namespace",
                    ));
                }
                let hash = self.hasher.hash_one(id);
                let accept = !self.node_exists(id) && seen.find(hash, |seen| *seen == id).is_none();
                selected.push(accept);
                if accept {
                    seen.insert_with(hash, |id| self.hasher.hash_one(id), || Ok(id))?;
                    count += 1;
                }
            }
        }
        let selected = scope.finish(selected);
        if count == 0 {
            self.namespaces = namespaces;
            return Ok(0);
        }
        let hasher = self.hasher;
        let original_slots = self.node_map.lease.bytes();
        self.node_map
            .reserve(count, |node| hasher.hash_one(node.node_id()))?;
        let staged: EncodingResult<_> = (|| {
            // One staged graph per complete batch, never one copy per individual model node.
            let mut references = self.references.try_clone()?;
            for (item, accept) in items.as_slice().iter().zip(selected.iter()) {
                if !accept {
                    continue;
                }
                for edge in item.references.iter() {
                    let (source, target) = if edge.is_forward {
                        (item.node.node_id(), edge.target_id.as_ref())
                    } else {
                        (edge.target_id.as_ref(), item.node.node_id())
                    };
                    references.insert_reference(source, target, edge.type_id.as_ref())?;
                }
            }
            let node_scope = DecodeScope::new(&budget);
            let mut nodes = StagedVec::new(&node_scope, count)?;
            nodes.reserve(count).map_err(|status| {
                Error::new(status, "Resident node batch metadata exceeds admission")
            })?;
            for (item, accept) in items.into_iter().zip(selected.iter()) {
                if *accept {
                    nodes.push_with(|| Ok(item.node))?;
                }
            }
            // append_staged cannot fail after its first move.
            self.node_map
                .append_staged(nodes, |node| hasher.hash_one(node.node_id()))?;
            Ok(references)
        })();
        let references = match staged {
            Ok(references) => references,
            Err(error) => {
                // Native buckets may be reused; the rejected nodes consumed no logical slots.
                if !self.node_map.lease.shrink_to(original_slots) {
                    return Err(Error::new(
                        StatusCode::BadInternalError,
                        "Resident node data-slot reservation rollback is inconsistent",
                    ));
                }
                return Err(error);
            }
        };
        self.references = references;
        self.namespaces = namespaces;
        Ok(count)
    }

    /// Atomically create or replace node attributes and add the supplied references.
    /// Existing external references remain valid for an unchanged node identity.
    /// No node or reference is published until the entire batch and bucket peak are admitted.
    pub fn upsert_batch(&mut self, items: StagedVec<ImportedItem>) -> EncodingResult<()> {
        let budget = self.allocation_budget().clone();
        if !ng_gateway_runtime::admission::ByteBudget::is_same_domain(
            items.allocation_budget(),
            &budget,
        ) {
            return Err(Error::new(
                StatusCode::BadInvalidArgument,
                "Replacement batch belongs to another allocation domain",
            ));
        }
        let mut seen = AdmittedTable::<&NodeId>::new(&budget);
        for item in items.as_slice() {
            if !ng_gateway_runtime::admission::ByteBudget::is_same_domain(
                item.node.as_node().allocation_budget(),
                &budget,
            ) || !ng_gateway_runtime::admission::ByteBudget::is_same_domain(
                item.references.allocation_budget(),
                &budget,
            ) || item.references.iter().any(|edge| {
                !ng_gateway_runtime::admission::ByteBudget::is_same_domain(
                    edge.type_id.allocation_budget(),
                    &budget,
                ) || !ng_gateway_runtime::admission::ByteBudget::is_same_domain(
                    edge.target_id.allocation_budget(),
                    &budget,
                )
            }) {
                return Err(Error::new(
                    StatusCode::BadInvalidArgument,
                    "Replacement node or reference belongs to another allocation domain",
                ));
            }
            let id = item.node.node_id();
            if self.namespaces.uri(id.namespace).is_none() {
                return Err(Error::new(
                    StatusCode::BadNodeIdUnknown,
                    "Replacement node uses an unowned namespace",
                ));
            }
            let hash = self.hasher.hash_one(id);
            if seen.find(hash, |other| *other == id).is_some() {
                return Err(Error::new(
                    StatusCode::BadNodeIdExists,
                    "Replacement batch contains duplicate node identities",
                ));
            }
            if self
                .find_node(id)
                .is_some_and(|old| old.as_node().node_class() != item.node.as_node().node_class())
            {
                return Err(Error::new(
                    StatusCode::BadNodeClassInvalid,
                    "Replacement changes an existing node class",
                ));
            }
            seen.insert_with(hash, |id| self.hasher.hash_one(id), || Ok(id))?;
        }
        drop(seen);
        let mut references = self.references.try_clone()?;
        for item in items.as_slice() {
            for edge in item.references.iter() {
                let (source, target) = if edge.is_forward {
                    (item.node.node_id(), edge.target_id.as_ref())
                } else {
                    (edge.target_id.as_ref(), item.node.node_id())
                };
                references.insert_reference(source, target, edge.type_id.as_ref())?;
            }
        }
        let mut nodes = StagedVec::new(&DecodeScope::new(&budget), items.as_slice().len())?;
        for item in items {
            nodes.push_with(|| Ok(item.node))?;
        }
        let hasher = self.hasher;
        let prepared = self.node_map.prepare_upsert_staged(
            nodes,
            |node| hasher.hash_one(node.node_id()),
            |old, new| old.node_id() == new.node_id(),
        )?;
        prepared.commit();
        self.references = references;
        Ok(())
    }

    /// Load types from this address space into the given type tree.
    pub fn load_into_type_tree(&self, type_tree: &mut DefaultTypeTree) {
        let mut found_ids = VecDeque::new();
        // Populate types first so that we have reference types to browse in the next stage.
        for node in self.node_map.iter() {
            let nc = node.node_class();
            if !matches!(
                nc,
                NodeClass::DataType
                    | NodeClass::ObjectType
                    | NodeClass::VariableType
                    | NodeClass::ReferenceType
            ) {
                continue;
            }

            let node_id = node.node_id();

            let parent = self
                .references
                .find_references(
                    node_id,
                    Some((&NodeId::from(ReferenceTypeId::HasSubtype), false)),
                    type_tree,
                    BrowseDirection::Inverse,
                )
                .next();

            // If a node somehow lacks a super-type, insert it as a child of the relevant base type.
            let parent_id = if let Some(parent) = parent {
                parent.target_node
            } else {
                continue;
            };

            type_tree.add_type_node(node_id, parent_id, nc);
            found_ids.push_back((node_id, node_id, Vec::new(), nc));
        }

        let mut seen_nodes = HashSet::new();

        // Recursively browse each discovered type for non-type children
        while let Some((node, root_type, path, node_class)) = found_ids.pop_front() {
            for child in self.references.find_references(
                node,
                Some((&NodeId::from(ReferenceTypeId::HierarchicalReferences), true)),
                type_tree,
                BrowseDirection::Forward,
            ) {
                if child
                    .reference_type
                    .as_reference_type_id()
                    .is_ok_and(|r| r == ReferenceTypeId::HasSubtype)
                {
                    continue;
                }
                let Some(node_type) = self.find_node(child.target_node) else {
                    continue;
                };

                let nc = node_type.node_class();

                if matches!(
                    nc,
                    NodeClass::DataType
                        | NodeClass::ObjectType
                        | NodeClass::VariableType
                        | NodeClass::ReferenceType
                ) {
                    continue;
                }
                let mut path = path.clone();
                path.push(node_type.as_node().browse_name());

                if !seen_nodes.insert(child.target_node) {
                    warn!(
                        "Found node {} more than once when browsing hierarchically",
                        child.target_node
                    );
                    continue;
                }

                found_ids.push_back((child.target_node, root_type, path, nc));
            }

            if !path.is_empty() {
                type_tree.add_type_property(node, root_type, &path, node_class);
            }
        }
    }

    /// Stage one explicit ownership declaration without silently replacing an old index or URI.
    pub fn register_namespace(&mut self, namespace: &str, index: u16) -> EncodingResult<()> {
        self.namespaces = self.namespaces.registered(&[(index, namespace)])?;
        Ok(())
    }

    /// Register a whole group in both owners before publishing either namespace snapshot.
    pub fn register_namespaces(
        &mut self,
        uris: &[&str],
        global: &mut NamespaceMap,
    ) -> EncodingResult<Decoded<Vec<u16>>> {
        if !global.is_admitted_by(self.allocation_budget()) {
            return Err(Error::new(
                StatusCode::BadInvalidArgument,
                "Namespace registry belongs to another allocation domain",
            ));
        }
        let mut staged = global.clone();
        let result_scope = DecodeScope::new(self.allocation_budget());
        let mut indexes = result_scope.vector::<u16>(uris.len())?;
        let temporary = result_scope.child()?;
        let mut declarations = temporary.vector::<(u16, &str)>(uris.len())?;
        for uri in uris {
            let index = staged.add_namespace(uri)?;
            indexes.push(index);
            declarations.push((index, uri));
        }
        let declarations = temporary.finish(declarations);
        let owned = self.namespaces.registered(&declarations)?;
        self.namespaces = owned;
        *global = staged;
        Ok(result_scope.finish(indexes))
    }

    /// Resolve only the namespaces owned by this resident graph.
    pub fn namespace_index(&self, namespace: &str) -> Option<u16> {
        self.namespaces.index(namespace)
    }

    /// Return `true` if the node with the given node ID exists in this address space.
    pub fn node_exists(&self, node_id: &NodeId) -> bool {
        self.find_node(node_id).is_some()
    }

    /// Insert a checked local or cross-manager edge while retaining this graph's original domain.
    pub fn insert_reference(
        &mut self,
        source: &NodeId,
        target: &NodeId,
        kind: &NodeId,
    ) -> EncodingResult<bool> {
        if self.namespaces.uri(source.namespace).is_none()
            && self.namespaces.uri(target.namespace).is_none()
        {
            return Err(Error::new(
                StatusCode::BadNodeIdUnknown,
                "Neither reference endpoint belongs to this node manager",
            ));
        }
        self.references.insert_reference(source, target, kind)
    }

    /// Borrow the admitted resident graph without exposing a replaceable mutable owner.
    pub fn reference_graph(&self) -> &References {
        &self.references
    }

    /// Delete an edge only through the node manager which owns one of its endpoints.
    pub fn delete_reference<'a>(
        &mut self,
        source: impl IntoNodeIdRef<'a>,
        target: impl IntoNodeIdRef<'a>,
        kind: impl IntoNodeIdRef<'a>,
    ) -> bool {
        let source = source.into_node_id_ref();
        let target = target.into_node_id_ref();
        if self.namespaces.uri(source.namespace).is_none()
            && self.namespaces.uri(target.namespace).is_none()
        {
            return false;
        }
        self.references.delete_reference(source, target, kind)
    }

    /// Find a node by traversing a browse path starting from `source_node`.
    /// All traversed references must match `filter`.
    pub fn find_node_by_browse_path<'a: 'b, 'b>(
        &'a self,
        source_node: impl IntoNodeIdRef<'b>,
        filter: Option<(&'b NodeId, bool)>,
        type_tree: &'b dyn TypeTree,
        direction: BrowseDirection,
        browse_path: &[QualifiedName],
    ) -> Option<&'a NodeType> {
        let mut node = self.find_node(source_node)?;
        for path_elem in browse_path {
            let mut found = false;
            for rf in self
                .references
                .find_references(node.node_id(), filter, type_tree, direction)
            {
                let child = self.find_node(rf.target_node);
                if let Some(child) = child {
                    if child.as_node().browse_name() == path_elem {
                        node = child;
                        found = true;
                        break;
                    }
                }
            }
            if !found {
                return None;
            }
        }
        Some(node)
    }

    /// Borrow an immutable snapshot of this node manager's namespace ownership.
    pub fn namespaces(&self) -> &NamespaceOwnership {
        &self.namespaces
    }

    /// Find one actual resident node with a borrowed identifier and no key clone.
    pub fn find_node<'b>(&self, id: impl IntoNodeIdRef<'b>) -> Option<&NodeType> {
        let id = id.into_node_id_ref();
        self.node_map.find(self.hasher.hash_one(id), |node| {
            id.equivalent(node.node_id())
        })
    }

    /// Mutate resident attributes through their original admitted field owners.
    pub fn find_node_mut<'b>(&mut self, id: impl IntoNodeIdRef<'b>) -> Option<&mut NodeType> {
        let id = id.into_node_id_ref();
        self.node_map.find_mut(self.hasher.hash_one(id), |node| {
            id.equivalent(node.node_id())
        })
    }

    /// Borrow two distinct variable targets while their real table and Box owners remain locked.
    /// Duplicate identifiers are rejected before the pinned table's alias check.
    pub fn variables_mut(
        &mut self,
        first: &NodeId,
        second: &NodeId,
    ) -> EncodingResult<[&mut crate::Variable; 2]> {
        if first == second {
            return Err(Error::new(
                StatusCode::BadInvalidArgument,
                "Correlated variable identifiers must be distinct",
            ));
        }
        let ids = [first, second];
        let hashes = ids.map(|id| self.hasher.hash_one(id));
        let [first, second] = self
            .node_map
            .table
            .get_many_mut(hashes, |index, node| node.node_id() == ids[index]);
        match (first, second) {
            (Some(NodeType::Variable(first)), Some(NodeType::Variable(second))) => {
                Ok([first, second])
            }
            (None, _) | (_, None) => Err(Error::new(
                StatusCode::BadNodeIdUnknown,
                "Correlated variable target is missing",
            )),
            _ => Err(Error::new(
                StatusCode::BadNodeClassInvalid,
                "Correlated target is not a variable",
            )),
        }
    }

    /// Remove an owned property by its real reference and browse name without allocating an identity.
    /// Its removed Box keeps the identifier alive while both reference indexes retire their edges.
    pub fn delete_property(
        &mut self,
        source: &NodeId,
        namespace: u16,
        name: &str,
    ) -> Option<NodeType> {
        let removed = {
            let target = self
                .references
                .forward_targets(source, ReferenceTypeId::HasProperty)
                .find(|target| {
                    self.find_node(*target).is_some_and(|node| {
                        let browse = node.as_node().browse_name();
                        browse.namespace_index == namespace && browse.name.as_ref() == name
                    })
                })?;
            self.node_map.remove(self.hasher.hash_one(target), |node| {
                node.node_id() == target
            })
        }?;
        self.references
            .delete_node_references(removed.node_id(), true);
        Some(removed)
    }

    /// Remove a node from the address space.
    pub fn delete(&mut self, node_id: &NodeId, delete_target_references: bool) -> Option<NodeType> {
        let n = self.node_map.remove(self.hasher.hash_one(node_id), |node| {
            node.node_id() == node_id
        });
        self.references
            .delete_node_references(node_id, delete_target_references);

        n
    }
}

impl NodeInsertTarget for AddressSpace {
    fn insert(&mut self, item: ImportedItem) -> EncodingResult<bool> {
        let scope = DecodeScope::new(self.allocation_budget());
        let mut items = StagedVec::new(&scope, 1)?;
        items.push_with(|| Ok(item))?;
        Ok(self.insert_batch(items, self.namespaces.clone())? == 1)
    }
}

#[cfg(all(test, feature = "xml"))]
mod nodeset_atomic_contracts;
