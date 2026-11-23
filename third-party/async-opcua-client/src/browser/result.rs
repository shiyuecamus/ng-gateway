//! Collected native browse graphs retain original payload owners and admitted index backing.

use super::{storage, BrowseResultItem};
use hashbrown::HashTable;
use ng_gateway_runtime::admission::{ByteBudget, ByteLease};
use opcua_types::{
    admission::Decoded, BrowseDirection, BrowseResultMaskFlags, ExpandedNodeId, LocalizedText,
    NodeClass, NodeId, QualifiedName, ReferenceDescription, StatusCode, UAString,
};
use std::{
    collections::hash_map::RandomState,
    fmt,
    hash::{BuildHasher, Hash, Hasher},
    mem,
    num::NonZeroUsize,
};

/// Metadata observed for a target node; an absent field was not requested from the server.
#[derive(Debug)]
pub struct NodeDescription {
    /// Requested node class, including the protocol's unspecified value when returned.
    pub node_class: Option<NodeClass>,
    /// Requested type definition; a returned null ID is distinct from an unrequested field.
    pub type_definition: Option<ExpandedNodeId>,
    /// Requested display name.
    pub display_name: Option<LocalizedText>,
    /// Requested browse name.
    pub browse_name: Option<QualifiedName>,
}

/// One canonical forward reference borrowed from the immutable collected graph.
#[derive(Debug)]
pub struct BrowserReference<'a> {
    /// Actual forward source, even when the original Browse traversed the inverse direction.
    pub source: &'a ExpandedNodeId,
    /// Actual forward target, preserving its remote server and namespace identity.
    pub target: &'a ExpandedNodeId,
    /// Native local reference type identifier.
    pub reference_type: &'a NodeId,
}

/// One native identity and its observed metadata retain their original variable-field credit.
#[derive(Debug)]
struct NodePayload {
    /// Native identity; URI precedence is applied by the borrowed lookup key.
    id: ExpandedNodeId,
    /// First server observation, if the identity has been described as a target.
    description: Option<NodeDescription>,
}

/// Arena linkage is inline Copy metadata, independent of the native field owner.
#[derive(Debug)]
struct GraphNode {
    /// All native variable fields share one admitted payload owner.
    payload: Decoded<NodePayload>,
    /// One-based edge index for forward traversal.
    outgoing: Option<NonZeroUsize>,
    /// One-based edge index for inverse traversal.
    incoming: Option<NonZeroUsize>,
}

/// Edges use Copy arena indexes instead of duplicating identifiers or sharing small IDs on the heap.
#[derive(Debug, Clone, Copy)]
struct GraphEdge {
    /// Source vertex index.
    source: usize,
    /// Target vertex index.
    target: usize,
    /// Local reference-type vertex index.
    reference_type: usize,
    /// Next edge from the same source.
    next_outgoing: Option<NonZeroUsize>,
    /// Next edge to the same target.
    next_incoming: Option<NonZeroUsize>,
}
impl GraphEdge {
    /// Reference identity consists solely of its source, type and target.
    fn key(&self) -> (usize, usize, usize) {
        (self.source, self.reference_type, self.target)
    }
}

/// Original-domain backing charges retire after all four actual graph allocations.
struct GraphStorage {
    /// Node arena backing.
    nodes: ByteLease,
    /// Node lookup backing.
    node_index: ByteLease,
    /// Edge arena backing.
    edges: ByteLease,
    /// Edge uniqueness lookup backing.
    edge_index: ByteLease,
}

impl fmt::Debug for GraphStorage {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("GraphStorage")
            .field("nodes", &self.nodes.bytes())
            .field("node_index", &self.node_index.bytes())
            .field("edges", &self.edges.bytes())
            .field("edge_index", &self.edge_index.bytes())
            .finish()
    }
}

/// A collected graph within the source server's namespace and server-table context.
///
/// Both ReferenceTypeId and IsForward must be requested to identify an edge precisely.
/// Remote identities retain their ServerIndex and absolute namespace URI. ServerIndex is
/// scoped to this source server's table; it is not a globally stable server identifier.
#[derive(Debug)]
pub struct BrowserResult {
    /// Arena values own all native IDs and optional metadata.
    nodes: Vec<GraphNode>,
    /// Safe index values refer only to this append-only node arena.
    node_index: HashTable<usize>,
    /// Canonical unique edges and intrusive adjacency indexes.
    edges: Vec<GraphEdge>,
    /// Safe index values refer only to this append-only edge arena.
    edge_index: HashTable<usize>,
    /// Keyed hashing also applies to externally supplied string identifiers.
    hash: RandomState,
    /// Last: backing and variable payloads retire before their metadata credit.
    storage: GraphStorage,
}

/// Borrowed native identity key with the protocol's NamespaceUri precedence.
#[derive(Clone, Copy)]
struct Identity<'a> {
    /// Identifier and optional numeric namespace.
    node: &'a NodeId,
    /// Empty and null URIs both denote the numeric namespace form.
    uri: Option<&'a str>,
    /// Source-server table index.
    server: u32,
}
impl<'a> From<&'a ExpandedNodeId> for Identity<'a> {
    fn from(value: &'a ExpandedNodeId) -> Self {
        Self {
            node: &value.node_id,
            uri: (!value.namespace_uri.as_ref().is_empty()).then(|| value.namespace_uri.as_ref()),
            server: value.server_index,
        }
    }
}
impl<'a> From<&'a NodeId> for Identity<'a> {
    fn from(node: &'a NodeId) -> Self {
        Self {
            node,
            uri: None,
            server: 0,
        }
    }
}
impl PartialEq for Identity<'_> {
    fn eq(&self, other: &Self) -> bool {
        self.server == other.server
            && self.node.identifier == other.node.identifier
            && match (self.uri, other.uri) {
                (Some(a), Some(b)) => a == b,
                (None, None) => self.node.namespace == other.node.namespace,
                _ => false,
            }
    }
}
impl Eq for Identity<'_> {}
impl Hash for Identity<'_> {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.server.hash(state);
        match self.uri {
            Some(uri) => {
                1u8.hash(state);
                uri.hash(state);
            }
            None => {
                0u8.hash(state);
                self.node.namespace.hash(state);
            }
        }
        self.node.identifier.hash(state);
    }
}

impl BrowserResult {
    /// Construct empty stores in the original domain without allocating arena or table backing.
    pub(super) fn new(budget: &ByteBudget) -> Self {
        Self {
            nodes: Vec::new(),
            node_index: HashTable::new(),
            edges: Vec::new(),
            edge_index: HashTable::new(),
            hash: RandomState::new(),
            storage: GraphStorage {
                nodes: ByteLease::new(budget.clone()),
                node_index: ByteLease::new(budget.clone()),
                edges: ByteLease::new(budget.clone()),
                edge_index: ByteLease::new(budget.clone()),
            },
        }
    }

    /// Iterate the server's described target identities and their first observed metadata.
    pub fn nodes(&self) -> impl Iterator<Item = (&ExpandedNodeId, &NodeDescription)> {
        self.nodes.iter().filter_map(|node| {
            node.payload
                .description
                .as_ref()
                .map(|description| (&node.payload.id, description))
        })
    }

    /// Look up a target observation without cloning any identifier or metadata backing.
    pub fn node(&self, id: &ExpandedNodeId) -> Option<&NodeDescription> {
        self.nodes
            .get(self.index_of(id.into())?)?
            .payload
            .description
            .as_ref()
    }

    /// Return the number of unique canonical references.
    pub fn reference_count(&self) -> usize {
        self.edges.len()
    }

    /// Test one precise forward reference without allocating temporary native IDs.
    pub fn has_reference(
        &self,
        source: &ExpandedNodeId,
        target: &ExpandedNodeId,
        reference_type: &NodeId,
    ) -> bool {
        let Some(source) = self.index_of(source.into()) else {
            return false;
        };
        let Some(target) = self.index_of(target.into()) else {
            return false;
        };
        let Some(reference_type) = self.index_of(reference_type.into()) else {
            return false;
        };
        let key = (source, reference_type, target);
        self.edge_index
            .find(self.hash.hash_one(key), |&index| {
                self.edges[index].key() == key
            })
            .is_some()
    }

    /// Borrow canonical edges adjacent to a node in the requested traversal direction.
    pub fn references(
        &self,
        id: &ExpandedNodeId,
        direction: BrowseDirection,
    ) -> Result<impl Iterator<Item = BrowserReference<'_>>, StatusCode> {
        self.references_for(id.into(), direction)
    }

    /// Borrow local-server adjacency without allocating an owning ExpandedNodeId.
    pub(crate) fn local_references(
        &self,
        id: &NodeId,
        direction: BrowseDirection,
    ) -> Result<impl Iterator<Item = BrowserReference<'_>>, StatusCode> {
        self.references_for(id.into(), direction)
    }

    /// Select adjacency through the common native identity interpretation.
    fn references_for(
        &self,
        id: Identity<'_>,
        direction: BrowseDirection,
    ) -> Result<ReferenceIter<'_>, StatusCode> {
        if direction == BrowseDirection::Invalid {
            return Err(StatusCode::BadBrowseDirectionInvalid);
        }
        let node = self.index_of(id).and_then(|index| self.nodes.get(index));
        Ok(ReferenceIter {
            graph: self,
            outgoing: node
                .filter(|_| direction != BrowseDirection::Inverse)
                .and_then(|n| n.outgoing),
            incoming: node
                .filter(|_| direction != BrowseDirection::Forward)
                .and_then(|n| n.incoming),
            both: direction == BrowseDirection::Both,
        })
    }

    /// Find a canonical borrowed identity in the append-only arena.
    fn index_of(&self, id: Identity<'_>) -> Option<usize> {
        self.node_index
            .find(self.hash.hash_one(id), |&index| {
                Identity::from(&self.nodes[index].payload.id) == id
            })
            .copied()
    }

    /// Adopt a unique native identity; duplicate field owners retire before any further growth.
    fn intern(
        &mut self,
        id: Decoded<ExpandedNodeId>,
        description: Option<Decoded<NodeDescription>>,
    ) -> Result<usize, StatusCode> {
        let hash = self.hash.hash_one(Identity::from(id.as_ref()));
        if let Some(index) = self.index_of(id.as_ref().into()) {
            drop(id);
            if self.nodes[index].payload.description.is_none() {
                if let Some(description) = description {
                    self.nodes[index]
                        .payload
                        .append(description, |node, description| {
                            node.description = Some(description);
                        })?;
                }
            }
            return Ok(index);
        }
        storage::reserve_vector(&mut self.nodes, &mut self.storage.nodes, 1)
            .map_err(|error| error.status())?;
        let nodes = &self.nodes;
        let hasher = &self.hash;
        storage::reserve_table(
            &mut self.node_index,
            &mut self.storage.node_index,
            1,
            |&index| hasher.hash_one(Identity::from(&nodes[index].payload.id)),
        )
        .map_err(|error| error.status())?;
        let mut node = id.map(|id| NodePayload {
            id,
            description: None,
        });
        if let Some(description) = description {
            node.append(description, |node, description| {
                node.description = Some(description)
            })?;
        }
        let index = self.nodes.len();
        self.nodes.push(GraphNode {
            payload: node,
            outgoing: None,
            incoming: None,
        });
        let nodes = &self.nodes;
        self.node_index.insert_unique(hash, index, |&index| {
            hasher.hash_one(Identity::from(&nodes[index].payload.id))
        });
        Ok(index)
    }

    /// Insert one canonical edge after admitting both arena and uniqueness-index growth.
    fn insert_edge(
        &mut self,
        source: usize,
        target: usize,
        reference_type: usize,
    ) -> Result<(), StatusCode> {
        let key = (source, reference_type, target);
        let hash = self.hash.hash_one(key);
        if self
            .edge_index
            .find(hash, |&index| self.edges[index].key() == key)
            .is_some()
        {
            return Ok(());
        }
        storage::reserve_vector(&mut self.edges, &mut self.storage.edges, 1)
            .map_err(|error| error.status())?;
        let edges = &self.edges;
        let hasher = &self.hash;
        storage::reserve_table(
            &mut self.edge_index,
            &mut self.storage.edge_index,
            1,
            |&index| hasher.hash_one(edges[index].key()),
        )
        .map_err(|error| error.status())?;
        let index = self.edges.len();
        let link = NonZeroUsize::new(
            index
                .checked_add(1)
                .ok_or(StatusCode::BadEncodingLimitsExceeded)?,
        )
        .ok_or(StatusCode::BadEncodingLimitsExceeded)?;
        self.edges.push(GraphEdge {
            source,
            target,
            reference_type,
            next_outgoing: self.nodes[source].outgoing,
            next_incoming: self.nodes[target].incoming,
        });
        self.nodes[source].outgoing = Some(link);
        self.nodes[target].incoming = Some(link);
        let edges = &self.edges;
        self.edge_index
            .insert_unique(hash, index, |&index| hasher.hash_one(edges[index].key()));
        Ok(())
    }

    /// Transfer only retained identifier and metadata fields out of a decoded reference.
    fn append_reference(
        &mut self,
        parent: usize,
        reference: Decoded<ReferenceDescription>,
        mask: BrowseResultMaskFlags,
    ) -> Result<(), StatusCode> {
        if reference.node_id.server_index != 0
            && reference.node_id.namespace_uri.as_ref().is_empty()
        {
            return Err(StatusCode::BadDecodingError);
        }
        let forward = reference.is_forward;
        let id_bytes = expanded_heap(&reference.node_id)?;
        let (id, reference) = reference.partition(id_bytes, |mut reference| {
            let id = mem::take(&mut reference.node_id);
            (id, reference)
        })?;
        let type_bytes = reference.reference_type_id.heap_bytes();
        let (typ, reference) = reference.partition(type_bytes, |mut reference| {
            let typ = mem::take(&mut reference.reference_type_id);
            (typ, reference)
        })?;
        let metadata_bytes = metadata_heap(&reference, mask)?;
        let (description, retired) = reference.partition(metadata_bytes, |reference| {
            (
                NodeDescription {
                    node_class: mask
                        .contains(BrowseResultMaskFlags::NodeClass)
                        .then_some(reference.node_class),
                    type_definition: mask
                        .contains(BrowseResultMaskFlags::TypeDefinition)
                        .then_some(reference.type_definition),
                    display_name: mask
                        .contains(BrowseResultMaskFlags::DisplayName)
                        .then_some(reference.display_name),
                    browse_name: mask
                        .contains(BrowseResultMaskFlags::BrowseName)
                        .then_some(reference.browse_name),
                },
                (),
            )
        })?;
        drop(retired);
        let target = self.intern(id, Some(description))?;
        let typ = self.intern(typ.map(ExpandedNodeId::from), None)?;
        let (source, target) = if forward {
            (parent, target)
        } else {
            (target, parent)
        };
        self.insert_edge(source, target, typ)
    }

    /// Consume each batch in place; retired slots and duplicate fields never join the final graph.
    pub(super) fn append_batch(
        &mut self,
        mut batch: Decoded<Vec<BrowseResultItem>>,
    ) -> Result<(), StatusCode> {
        if !ng_gateway_runtime::admission::ByteBudget::is_same_domain(
            batch.allocation_budget(),
            self.storage.nodes.budget(),
        ) {
            return Err(StatusCode::BadInvalidArgument);
        }
        batch = batch.map(|mut values| {
            values.reverse();
            for value in &mut values {
                value.references.reverse();
            }
            values
        });
        while let Some(result) = batch.last() {
            if result.status().is_bad() {
                return Err(result.status());
            }
            let mask = BrowseResultMaskFlags::from_bits_truncate(result.request().result_mask);
            if !mask
                .contains(BrowseResultMaskFlags::ReferenceTypeId | BrowseResultMaskFlags::IsForward)
            {
                return Err(StatusCode::BadInvalidArgument);
            }
            let parent_bytes = result.parent_id().heap_bytes();
            let (parent, remaining) = batch.partition(parent_bytes, |mut values| {
                let parent = values
                    .last_mut()
                    .map(|value| mem::take(&mut value.request.request.node_id));
                (parent, values)
            })?;
            batch = remaining;
            let parent = parent.try_map(|parent| parent.ok_or(StatusCode::BadInternalError))?;
            let parent = self.intern(parent.map(ExpandedNodeId::from), None)?;
            while let Some(reference) = batch.last().and_then(|value| value.references.last()) {
                let bytes = reference_heap(reference)?;
                let (reference, remaining) = batch.partition(bytes, |mut values| {
                    let reference = values.last_mut().and_then(|value| value.references.pop());
                    (reference, values)
                })?;
                batch = remaining;
                let reference =
                    reference.try_map(|reference| reference.ok_or(StatusCode::BadInternalError))?;
                self.append_reference(parent, reference, mask)?;
            }
            // All retained fields have their own owners before this request/response backing retires.
            batch = batch.map(|mut values| {
                drop(values.pop());
                values
            });
        }
        Ok(())
    }
}

/// Original variable backing of one native UA string, excluding inline arena slots.
fn string_heap(value: &UAString) -> usize {
    value.value().as_ref().map_or(0, String::capacity)
}

/// Original variable backing of one expanded native identity.
fn expanded_heap(value: &ExpandedNodeId) -> Result<usize, StatusCode> {
    value
        .node_id
        .heap_bytes()
        .checked_add(string_heap(&value.namespace_uri))
        .ok_or(StatusCode::BadEncodingLimitsExceeded)
}

/// Requested metadata backing which will remain in the final target observation.
fn metadata_heap(
    value: &ReferenceDescription,
    mask: BrowseResultMaskFlags,
) -> Result<usize, StatusCode> {
    let fields = [
        if mask.contains(BrowseResultMaskFlags::TypeDefinition) {
            expanded_heap(&value.type_definition)?
        } else {
            0
        },
        if mask.contains(BrowseResultMaskFlags::BrowseName) {
            string_heap(&value.browse_name.name)
        } else {
            0
        },
        if mask.contains(BrowseResultMaskFlags::DisplayName) {
            string_heap(&value.display_name.locale)
                .checked_add(string_heap(&value.display_name.text))
                .ok_or(StatusCode::BadEncodingLimitsExceeded)?
        } else {
            0
        },
    ];
    fields.into_iter().try_fold(0usize, |total, n| {
        total
            .checked_add(n)
            .ok_or(StatusCode::BadEncodingLimitsExceeded)
    })
}

/// Complete original variable backing; response vector slots remain with the decoded batch.
fn reference_heap(value: &ReferenceDescription) -> Result<usize, StatusCode> {
    [
        expanded_heap(&value.node_id)?,
        value.reference_type_id.heap_bytes(),
        metadata_heap(value, BrowseResultMaskFlags::all())?,
    ]
    .into_iter()
    .try_fold(0usize, |total, n| {
        total
            .checked_add(n)
            .ok_or(StatusCode::BadEncodingLimitsExceeded)
    })
}

/// Intrusive adjacency traversal borrows all native payloads from the final graph owner.
struct ReferenceIter<'a> {
    /// Owning immutable graph.
    graph: &'a BrowserResult,
    /// Next forward edge.
    outgoing: Option<NonZeroUsize>,
    /// Next inverse edge.
    incoming: Option<NonZeroUsize>,
    /// Self edges occur once when both directions are requested.
    both: bool,
}
impl<'a> Iterator for ReferenceIter<'a> {
    type Item = BrowserReference<'a>;
    fn next(&mut self) -> Option<Self::Item> {
        loop {
            let (link, inverse) = if let Some(link) = self.outgoing {
                (link, false)
            } else {
                (self.incoming?, true)
            };
            let edge = self.graph.edges.get(link.get() - 1)?;
            if inverse {
                self.incoming = edge.next_incoming;
            } else {
                self.outgoing = edge.next_outgoing;
            }
            if inverse && self.both && edge.source == edge.target {
                continue;
            }
            return Some(BrowserReference {
                source: &self.graph.nodes.get(edge.source)?.payload.id,
                target: &self.graph.nodes.get(edge.target)?.payload.id,
                reference_type: &self
                    .graph
                    .nodes
                    .get(edge.reference_type)?
                    .payload
                    .id
                    .node_id,
            });
        }
    }
}

#[cfg(test)]
mod ownership_tests;
