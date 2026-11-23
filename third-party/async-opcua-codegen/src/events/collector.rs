//! Context-bound event metadata graph keyed by exact namespace URI and identifier.
use crate::utils::qualified_name::ModelQualifiedName;
use crate::{error::CodeGenError, input::nodeset::NodeSetInput, utils::node_id::ModelNodeId};
use crate::{input::context::GenerationContext, utils::owned_index::OwnedIndex};
use opcua_xml::schema::ua_node_set::UANode;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FieldKind {
    Object(ModelNodeId),
    Variable(ModelNodeId),
    Method,
}
#[derive(Debug, Clone)]
pub struct CollectedField<'a> {
    pub type_id: FieldKind,
    pub data_type_id: Option<ModelNodeId>,
    pub placeholder: bool,
    /// Exact child identity prevents different source namespaces from overwriting one field.
    pub node_id: ModelNodeId,
    /// The actual QualifiedName namespace, distinct from its text portion.
    pub namespace: crate::input::namespaces::NamespaceUri,
    /// Original text portion is borrowed from this immutable source generation.
    pub name: &'a str,
}
#[derive(Debug, Copy, Clone)]
pub enum TypeKind {
    Event,
    Object,
    Variable,
    Data,
    Reference,
}
pub struct CollectedType<'a> {
    pub parent: Option<ModelNodeId>,
    pub name: &'a str,
    /// Original model XML namespace authority, separate from protocol model URI.
    pub xml_schema_uri: Option<&'a str>,
    pub data_type_id: Option<ModelNodeId>,
    pub fields: OwnedIndex<ModelQualifiedName<'a>, CollectedField<'a>>,
    pub kind: TypeKind,
    pub nodeset_index: usize,
    pub import_path: &'a str,
    pub is_abstract: bool,
}
#[derive(Clone, Copy)]
pub struct NodeToCollect<'a> {
    pub node: &'a UANode,
    pub source: &'a NodeSetInput,
    pub nodeset_index: usize,
    pub import_path: &'a str,
}
#[derive(Clone, Debug, Hash, PartialEq, Eq)]
struct Reference {
    source: ModelNodeId,
    target: ModelNodeId,
    type_id: ModelNodeId,
}

/// Every key and reference retains the original URI/payload owner instead of a local index string.
pub struct TypeCollector<'a> {
    nodes: OwnedIndex<ModelNodeId, NodeToCollect<'a>>,
    by_source: OwnedIndex<ModelNodeId, Vec<Reference>>,
    by_target: OwnedIndex<ModelNodeId, Vec<Reference>>,
}
impl<'a> TypeCollector<'a> {
    /// Build the complete logical graph before emitting or walking any type hierarchy.
    pub fn new(
        nodes: impl Iterator<Item = NodeToCollect<'a>>,
        context: GenerationContext,
    ) -> Result<Self, CodeGenError> {
        let mut result = Self {
            nodes: OwnedIndex::new(context.clone()),
            by_source: OwnedIndex::new(context.clone()),
            by_target: OwnedIndex::new(context.clone()),
        };
        let mut references = OwnedIndex::new(context);
        for node in nodes {
            let id = node.source.node_id(&node.node.base().node_id.0)?;
            if result.nodes.try_insert(id.clone(), node)?.is_some() {
                return Err(CodeGenError::other(
                    "duplicate logical event node from overlapping source projections",
                ));
            }
            for reference in node
                .node
                .base()
                .references
                .iter()
                .flat_map(|table| table.references.iter())
            {
                let target = node.source.node_id(&reference.node_id.0)?;
                let type_id = node.source.node_id(&reference.reference_type.0)?;
                let (source, target) = if reference.is_forward {
                    (id.clone(), target)
                } else {
                    (target, id.clone())
                };
                references.try_insert(
                    Reference {
                        source,
                        target,
                        type_id,
                    },
                    (),
                )?;
            }
        }
        for (reference, ()) in references.iter() {
            result
                .by_source
                .get_or_insert_with(reference.source.clone(), Vec::new)?
                .push(reference.clone());
            result
                .by_target
                .get_or_insert_with(reference.target.clone(), Vec::new)?
                .push(reference.clone());
        }
        Ok(result)
    }
    fn is_hierarchical(&self, id: &ModelNodeId) -> Result<bool, CodeGenError> {
        let mut current = id.clone();
        let mut seen = OwnedIndex::new(self.nodes.context().clone());
        loop {
            if current.is_standard_numeric(33) {
                return Ok(true);
            }
            if seen.try_insert(current.clone(), ())?.is_some() {
                return Err(CodeGenError::other("reference type inheritance cycle"));
            }
            let mut parents = self
                .by_target
                .get(&current)
                .into_iter()
                .flatten()
                .filter(|reference| reference.type_id.is_standard_numeric(45));
            let Some(parent) = parents.next() else {
                return Ok(false);
            };
            if parents.next().is_some() {
                return Err(CodeGenError::other(
                    "reference type has conflicting parents",
                ));
            }
            current = parent.source.clone();
        }
    }
    /// Traverse subtype work iteratively; source-local indexes never enter the global graph key.
    pub fn collect_types(
        &self,
    ) -> Result<OwnedIndex<ModelNodeId, CollectedType<'a>>, CodeGenError> {
        let mut result: OwnedIndex<ModelNodeId, CollectedType<'a>> =
            OwnedIndex::new(self.nodes.context().clone());
        let mut pending = vec![
            (ModelNodeId::standard_numeric(58), None, TypeKind::Object),
            (ModelNodeId::standard_numeric(62), None, TypeKind::Variable),
            (ModelNodeId::standard_numeric(24), None, TypeKind::Data),
            (ModelNodeId::standard_numeric(31), None, TypeKind::Reference),
        ];
        while let Some((id, parent, mut kind)) = pending.pop() {
            if let Some(previous) = result.get(&id) {
                if previous.parent != parent {
                    return Err(CodeGenError::other(
                        "event subtype has conflicting or cyclic parentage",
                    ));
                }
                continue;
            }
            let node = self
                .nodes
                .get(&id)
                .ok_or_else(|| CodeGenError::other("referenced logical event type is missing"))?;
            node.source.namespaces.context.check()?;
            if id.is_standard_numeric(2041) {
                kind = TypeKind::Event;
            }
            let mut fields: OwnedIndex<ModelQualifiedName<'a>, CollectedField<'a>> =
                OwnedIndex::new(self.nodes.context().clone());
            for reference in self.by_source.get(&id).into_iter().flatten() {
                if reference.type_id.is_standard_numeric(45) {
                    pending.push((reference.target.clone(), Some(id.clone()), kind));
                    continue;
                }
                if !self.is_hierarchical(&reference.type_id)? {
                    continue;
                }
                let target = self.nodes.get(&reference.target).ok_or_else(|| {
                    CodeGenError::other("referenced logical event field is missing")
                })?;
                let mut placeholder = false;
                let mut definition = None;
                for child in self.by_source.get(&reference.target).into_iter().flatten() {
                    if child.type_id.is_standard_numeric(37) {
                        placeholder = child.target.is_standard_numeric(11508)
                            || child.target.is_standard_numeric(11510);
                    }
                    if child.type_id.is_standard_numeric(40) {
                        if definition
                            .as_ref()
                            .is_some_and(|previous| previous != &child.target)
                        {
                            return Err(CodeGenError::other(
                                "event field has conflicting type definitions",
                            ));
                        }
                        definition = Some(child.target.clone());
                    }
                }
                let (data_type_id, field_kind) = match target.node {
                    UANode::Object(_) => (
                        None,
                        FieldKind::Object(definition.ok_or_else(|| {
                            CodeGenError::other("event object field has no type definition")
                        })?),
                    ),
                    UANode::Variable(value) => (
                        Some(target.source.node_id(&value.data_type.0)?),
                        FieldKind::Variable(definition.ok_or_else(|| {
                            CodeGenError::other("event variable field has no type definition")
                        })?),
                    ),
                    UANode::Method(_) => (None, FieldKind::Method),
                    _ => {
                        return Err(CodeGenError::other(
                            "hierarchical event field has unsupported node class",
                        ))
                    }
                };
                let name = target
                    .source
                    .namespaces
                    .nodeset_name(&target.node.base().browse_name.0)?;
                let field = CollectedField {
                    type_id: field_kind,
                    data_type_id,
                    placeholder,
                    node_id: reference.target.clone(),
                    namespace: name.namespace.clone(),
                    name: name.name,
                };
                if let Some(previous) = fields.try_insert(name, field)? {
                    if previous.node_id != reference.target {
                        return Err(CodeGenError::other(
                            "conflicting logical nodes declare the same event QualifiedName",
                        ));
                    }
                }
            }
            let data_type_id = if let UANode::VariableType(value) = node.node {
                Some(node.source.node_id(&value.data_type.0)?)
            } else {
                None
            };
            let name = node
                .source
                .namespaces
                .nodeset_name(&node.node.base().browse_name.0)?;
            let xml_schema_uri = node.source.model_xml_schema(id.namespace.as_str())?;
            result.try_insert(
                id,
                CollectedType {
                    parent,
                    name: name.name,
                    xml_schema_uri,
                    data_type_id,
                    fields,
                    kind,
                    nodeset_index: node.nodeset_index,
                    import_path: node.import_path,
                    is_abstract: match node.node {
                        UANode::ObjectType(value) => value.base.is_abstract,
                        UANode::VariableType(value) => value.base.is_abstract,
                        UANode::DataType(value) => value.base.is_abstract,
                        UANode::ReferenceType(value) => value.base.is_abstract,
                        _ => false,
                    },
                },
            )?;
        }
        Ok(result)
    }
}

#[cfg(test)]
mod tests {
    use super::{NodeToCollect, TypeCollector};
    use crate::{
        input::{
            source::{SourceDeclaration, SourceDigest, SourceFormat},
            SchemaCache,
        },
        test_support, CodeGenConfig,
    };
    use std::fs;
    #[test]
    fn distinct_source_ns1_and_cross_document_references_bind_exact_uri_identity(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let root = tempfile::tempdir()?;
        let first = r#"<UANodeSet xmlns="http://opcfoundation.org/UA/2011/03/UANodeSet.xsd"><NamespaceUris><Uri>urn:A</Uri><Uri>urn:B</Uri></NamespaceUris><Models><Model ModelUri="urn:A"/></Models><UAObjectType NodeId="ns=1;i=100" BrowseName="1:A"><References><Reference ReferenceType="i=45">ns=2;i=100</Reference></References></UAObjectType></UANodeSet>"#;
        let second = r#"<UANodeSet xmlns="http://opcfoundation.org/UA/2011/03/UANodeSet.xsd"><NamespaceUris><Uri>urn:B</Uri></NamespaceUris><Models><Model ModelUri="urn:B"/></Models><UAObjectType NodeId="ns=1;i=100" BrowseName="1:B"/></UANodeSet>"#;
        fs::write(root.path().join("a.xml"), first)?;
        fs::write(root.path().join("b.xml"), second)?;
        let declarations = [("a", "a.xml", first), ("b", "b.xml", second)]
            .into_iter()
            .map(|(id, path, text)| SourceDeclaration {
                id: id.to_owned(),
                format: SourceFormat::NodeSet,
                path: path.into(),
                sha256: SourceDigest::of(text.as_bytes()),
            })
            .collect();
        let config = CodeGenConfig {
            sources: declarations,
            ..CodeGenConfig::default()
        };
        let inputs = test_support::capture(root.path(), &config)?;
        let cache = SchemaCache::load(&inputs)?;
        let a = cache.nodeset_by_source("a")?;
        let b = cache.nodeset_by_source("b")?;
        let node_a = a
            .xml()
            .nodes
            .first()
            .ok_or("missing actual source node A")?;
        let node_b = b
            .xml()
            .nodes
            .first()
            .ok_or("missing actual source node B")?;
        let collector = TypeCollector::new(
            [
                NodeToCollect {
                    node: node_a,
                    source: a,
                    nodeset_index: 0,
                    import_path: "",
                },
                NodeToCollect {
                    node: node_b,
                    source: b,
                    nodeset_index: 1,
                    import_path: "",
                },
            ]
            .into_iter(),
            a.namespaces.context.clone(),
        )?;
        assert_eq!(collector.nodes.len(), 2);
        let id_a = a.node_id("ns=1;i=100")?;
        let id_b = b.node_id("ns=1;i=100")?;
        assert_ne!(id_a, id_b);
        let reference = collector
            .by_source
            .get(&id_a)
            .and_then(|values| values.first())
            .ok_or("missing actual cross-document reference")?;
        assert_eq!(reference.target, id_b);
        Ok(())
    }
}
