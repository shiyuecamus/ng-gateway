use std::collections::HashMap;
use std::collections::HashSet;
use std::path::Path;
use std::path::PathBuf;
use std::sync::OnceLock;

use opcua_xml::element::XmlElement;
use opcua_xml::schema::opc_ua_types::Variant;
use opcua_xml::schema::ua_node_set::DataTypeDefinition;
use opcua_xml::schema::ua_node_set::UANode;
use opcua_xml::schema::ua_node_set::UANodeSet;
use tracing::info;
use tracing::warn;

use crate::error::CodeGenError;
use crate::input::{
    context::GenerationContext,
    namespaces::{NamespaceTable, NamespaceUri},
};
use crate::utils::node_id::ModelNodeId;
use crate::utils::owned_index::OwnedIndex;

use crate::input::SchemaCache;

#[derive(Debug, Clone, Default)]
/// Parsed encoding IDs for a data type.
pub struct RawEncodingIds {
    /// The XML encoding ID, if present.
    pub xml: Option<ModelNodeId>,
    /// The binary encoding ID, if present.
    pub binary: Option<ModelNodeId>,
    /// The JSON encoding ID, if present.
    pub json: Option<ModelNodeId>,
    /// The data type ID, if present.
    pub data_type: Option<ModelNodeId>,
}

#[derive(Debug, Clone)]
/// Information about a data type loaded from a nodeset file.
pub struct TypeInfo {
    /// Name of the type.
    pub name: String,
    /// Namespace the type belongs to.
    pub namespace: String,
    /// Whether the type is abstract.
    pub is_abstract: bool,
    /// Data type definition, if present.
    pub definition: Option<DataTypeDefinition>,
    /// Raw encoding IDs for the type.
    pub encoding_ids: RawEncodingIds,
}

impl TypeInfo {
    /// Whether this type has a binary encoding at all.
    pub fn has_encoding(&self) -> bool {
        self.encoding_ids.binary.is_some()
    }
}

/// A parsed and loaded NodeSet2 XML file.
pub struct NodeSetInput {
    xml: UANodeSet,
    pub(crate) aliases: HashMap<String, String>,
    pub(crate) model: NamespaceUri,
    required_model_uris: Vec<String>,
    /// Map from numeric ID to documentation link.
    referenced_xsd_schemas: HashSet<String>,
    path: PathBuf,
    pub(crate) namespaces: NamespaceTable,
    // A little weird to store it as a result, but since it can fail it's actually the semantically
    // correct thing. It's a cached computation result.
    parent_type_ids: OnceLock<OwnedIndex<ModelNodeId, ModelNodeId>>,
    type_info: OnceLock<OwnedIndex<ModelNodeId, TypeInfo>>,
}

#[derive(Debug, Clone, Copy)]
enum EncodingKind {
    Xml,
    Binary,
    Json,
}

impl NodeSetInput {
    /// The loaded XML file as an async-opcua-xml UANodeSet.
    pub fn xml(&self) -> &UANodeSet {
        &self.xml
    }

    /// The namespace URI of this nodeset.
    pub fn uri(&self) -> &str {
        self.model.as_str()
    }

    /// Relative path to the file this was loaded from.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Resolve model-to-XML authority explicitly, including RequiredModel declarations.
    pub(crate) fn model_xml_schema(&self, model_uri: &str) -> Result<Option<&str>, CodeGenError> {
        if model_uri == "http://opcfoundation.org/UA/" {
            return Ok(Some("http://opcfoundation.org/UA/2008/02/Types.xsd"));
        }
        fn visit<'a>(
            models: &'a [opcua_xml::schema::ua_node_set::ModelTableEntry],
            uri: &str,
            selected: &mut Option<&'a str>,
        ) -> Result<(), CodeGenError> {
            for model in models {
                if model.model_uri == uri {
                    if let Some(xml) = model.xml_schema_uri.as_deref() {
                        if xml.is_empty() || selected.is_some_and(|previous| previous != xml) {
                            return Err(CodeGenError::other(
                                "conflicting or empty model XmlSchemaUri authority",
                            ));
                        }
                        *selected = Some(xml);
                    }
                }
                visit(&model.required_model, uri, selected)?;
            }
            Ok(())
        }
        let mut selected = None;
        if let Some(models) = &self.xml.models {
            visit(&models.models, model_uri, &mut selected)?;
        }
        Ok(selected)
    }

    fn find_referenced_xsd_schemas_rec(obj: &XmlElement, map: &mut HashSet<String>) {
        if let Some(namespace) = obj.name().namespace {
            map.insert(namespace.to_owned());
        }
        for child in obj.children() {
            Self::find_referenced_xsd_schemas_rec(&child, map);
        }
    }

    fn find_referenced_xsd_schemas_variant(variant: &Variant, map: &mut HashSet<String>) {
        match variant {
            opcua_xml::schema::opc_ua_types::Variant::ExtensionObject(obj) => {
                if let Some(body) = obj.body.as_ref().and_then(|b| b.data.as_ref()) {
                    Self::find_referenced_xsd_schemas_rec(body, map);
                }
            }
            opcua_xml::schema::opc_ua_types::Variant::ListOfExtensionObject(objs) => {
                for obj in objs {
                    if let Some(body) = obj.body.as_ref().and_then(|b| b.data.as_ref()) {
                        Self::find_referenced_xsd_schemas_rec(body, map);
                    }
                }
            }
            opcua_xml::schema::opc_ua_types::Variant::Variant(variant) => {
                Self::find_referenced_xsd_schemas_variant(variant, map);
            }
            _ => (),
        }
    }

    fn find_referenced_xsd_schemas(node_set: &UANodeSet) -> HashSet<String> {
        // Recursively look through all values to find which XSD schemas are referenced,
        // since this isn't reported anywhere centrally.
        let mut res = HashSet::new();
        for node in &node_set.nodes {
            let value = match node {
                opcua_xml::schema::ua_node_set::UANode::Variable(v) => v.value.as_ref(),
                opcua_xml::schema::ua_node_set::UANode::VariableType(v) => v.value.as_ref(),
                _ => continue,
            };
            let Some(value) = value else {
                continue;
            };
            Self::find_referenced_xsd_schemas_variant(&value.0, &mut res);
        }
        res
    }

    /// Resolve protocol aliases through their original source namespace authority.
    pub(crate) fn node_id(&self, text: &str) -> Result<ModelNodeId, CodeGenError> {
        let text = self.aliases.get(text).map(String::as_str).unwrap_or(text);
        self.namespaces.node_id(text)
    }

    pub(super) fn from_xml(
        nodeset: UANodeSet,
        path: &Path,
        maximum_namespaces: usize,
        maximum_uri_bytes: usize,
        context: GenerationContext,
    ) -> Result<Self, CodeGenError> {
        if nodeset
            .namespace_uris
            .as_ref()
            .is_some_and(|table| table.uris.len() > maximum_namespaces)
        {
            return Err(CodeGenError::new(
                crate::error::CodeGenErrorKind::InputLimit("nodeset namespace table"),
            ));
        }
        let raw_namespaces = nodeset
            .namespace_uris
            .as_ref()
            .map(|table| table.uris.as_slice())
            .unwrap_or(&[]);
        let namespaces = NamespaceTable::capture(
            raw_namespaces,
            context,
            maximum_namespaces,
            maximum_uri_bytes,
        )?;
        let mut aliases = HashMap::new();
        for alias in nodeset
            .aliases
            .iter()
            .flat_map(|table| table.aliases.iter())
        {
            namespaces.node_id(&alias.id.0)?;
            if aliases
                .insert(alias.alias.clone(), alias.id.0.clone())
                .is_some()
            {
                return Err(CodeGenError::other("duplicate protocol Alias name"));
            }
        }
        let Some(models) = nodeset.models.as_ref() else {
            return Err(CodeGenError::missing_required_value("Models"));
        };

        if models.models.len() > 1 {
            warn!("Multiple models found in nodeset file, this is not supported, and only the first will be used.");
        }

        let Some(model) = models.models.first() else {
            return Err(CodeGenError::other("No model in model table"));
        };

        let required_model_uris = model
            .required_model
            .iter()
            .map(|v| v.model_uri.clone())
            .collect();

        info!(
            "Loaded nodeset {} with {} nodes",
            model.model_uri,
            nodeset.nodes.len(),
        );

        let xsd_uris = Self::find_referenced_xsd_schemas(&nodeset);

        let model_namespace = namespaces.model_uri(&model.model_uri)?;

        Ok(Self {
            model: model_namespace,
            xml: nodeset,
            aliases,
            required_model_uris,
            referenced_xsd_schemas: xsd_uris,
            path: path.to_owned(),
            parent_type_ids: OnceLock::new(),
            namespaces,
            type_info: OnceLock::new(),
        })
    }

    pub(super) fn validate(&self, cache: &SchemaCache<'_>) -> Result<(), CodeGenError> {
        let mut identifiers = OwnedIndex::new(self.namespaces.context.clone());
        for node in &self.xml.nodes {
            let id = self.node_id(&node.base().node_id.0)?;
            if id.is_null() {
                return Err(CodeGenError::other(
                    "address-space node declaration has a null NodeId",
                ));
            }
            self.namespaces.nodeset_name(&node.base().browse_name.0)?;
            if identifiers.try_insert(id, ())?.is_some() {
                return Err(CodeGenError::other(
                    "duplicate logical URI/NodeId declaration in one source",
                ));
            }
        }
        for uri in &self.required_model_uris {
            cache.nodeset_by_namespace(uri)?;
        }
        for uri in &self.referenced_xsd_schemas {
            cache.xml_schema_by_namespace(uri)?;
        }
        Ok(())
    }

    /// Get a map from child node ID to parent node ID by traversing the type hierarchy.
    /// The result is memoized, so this can be called multiple times without recomputing
    /// the result.
    pub fn get_parent_type_ids(
        &self,
    ) -> Result<&OwnedIndex<ModelNodeId, ModelNodeId>, CodeGenError> {
        self.namespaces.context.check()?;
        if let Some(index) = self.parent_type_ids.get() {
            return Ok(index);
        }
        let prepared = (|| {
            let mut result = OwnedIndex::new(self.namespaces.context.clone());
            for node in &self.xml.nodes {
                let UANode::DataType(node) = node else {
                    continue;
                };
                let id = self.node_id(&node.base.base.node_id.0)?;
                for reference in node
                    .base
                    .base
                    .references
                    .iter()
                    .flat_map(|table| table.references.iter())
                {
                    if !self
                        .node_id(&reference.reference_type.0)?
                        .is_standard_numeric(45)
                    {
                        continue;
                    }
                    let target = self.node_id(&reference.node_id.0)?;
                    let (child, parent) = if reference.is_forward {
                        (target, id.clone())
                    } else {
                        (id.clone(), target)
                    };
                    if let Some(previous) = result.try_insert(child, parent.clone())? {
                        if previous != parent {
                            return Err(CodeGenError::other(
                                "data type has conflicting parent identities",
                            ));
                        }
                    }
                }
            }
            Ok::<_, CodeGenError>(result)
        })()?;
        self.namespaces.context.check()?;
        // Only success is cached. Concurrent preparations lose by dropping their complete owners.
        let _ = self.parent_type_ids.set(prepared);
        self.parent_type_ids
            .get()
            .ok_or_else(|| CodeGenError::other("successful identity index was not cached"))
    }

    /// Get a map from node ID to type info.
    /// The result is memoized, so this can be called multiple times without recomputing
    /// the result.
    pub fn get_type_info(&self) -> Result<&OwnedIndex<ModelNodeId, TypeInfo>, CodeGenError> {
        self.namespaces.context.check()?;
        if let Some(index) = self.type_info.get() {
            return Ok(index);
        }
        let prepared = (|| {
            let mut result = OwnedIndex::new(self.namespaces.context.clone());
            let mut encodings: OwnedIndex<ModelNodeId, RawEncodingIds> =
                OwnedIndex::new(self.namespaces.context.clone());
            let mut known = OwnedIndex::new(self.namespaces.context.clone());
            for object in self.xml.nodes.iter().filter_map(|node| {
                if let UANode::Object(node) = node {
                    Some(node)
                } else {
                    None
                }
            }) {
                let name = self
                    .namespaces
                    .nodeset_name(&object.base.base.browse_name.0)?;
                let kind = match name.name {
                    "Default Binary" => EncodingKind::Binary,
                    "Default JSON" => EncodingKind::Json,
                    "Default XML" => EncodingKind::Xml,
                    _ => continue,
                };
                let id = self.node_id(&object.base.base.node_id.0)?;
                known.try_insert(id.clone(), kind)?;
                let mut encoded = None;
                for reference in object
                    .base
                    .base
                    .references
                    .iter()
                    .flat_map(|table| table.references.iter())
                {
                    if !reference.is_forward
                        && self
                            .node_id(&reference.reference_type.0)?
                            .is_standard_numeric(38)
                    {
                        let next = self.node_id(&reference.node_id.0)?;
                        if encoded.as_ref().is_some_and(|previous| previous != &next) {
                            return Err(CodeGenError::other(
                                "encoding object has conflicting type references",
                            ));
                        }
                        encoded = Some(next);
                    }
                }
                let Some(encoded) = encoded else {
                    continue;
                };
                let entry = encodings.get_or_insert_with(encoded, RawEncodingIds::default)?;
                match kind {
                    EncodingKind::Binary => entry.binary = Some(id),
                    EncodingKind::Xml => entry.xml = Some(id),
                    EncodingKind::Json => entry.json = Some(id),
                }
            }
            for node in self.xml.nodes.iter().filter_map(|node| {
                if let UANode::DataType(node) = node {
                    Some(node)
                } else {
                    None
                }
            }) {
                let id = self.node_id(&node.base.base.node_id.0)?;
                for reference in node
                    .base
                    .base
                    .references
                    .iter()
                    .flat_map(|table| table.references.iter())
                {
                    if !reference.is_forward
                        || !self
                            .node_id(&reference.reference_type.0)?
                            .is_standard_numeric(38)
                    {
                        continue;
                    }
                    let encoded = self.node_id(&reference.node_id.0)?;
                    let Some(kind) = known.get(&encoded) else {
                        continue;
                    };
                    let entry =
                        encodings.get_or_insert_with(id.clone(), RawEncodingIds::default)?;
                    match kind {
                        EncodingKind::Binary => entry.binary = Some(encoded),
                        EncodingKind::Xml => entry.xml = Some(encoded),
                        EncodingKind::Json => entry.json = Some(encoded),
                    }
                }
                let browse = self
                    .namespaces
                    .nodeset_name(&node.base.base.browse_name.0)?;
                let name = node
                    .base
                    .base
                    .symbolic_name
                    .as_ref()
                    .and_then(|name| name.names.first())
                    .cloned()
                    .unwrap_or_else(|| browse.name.to_owned());
                let mut encoding_ids = encodings.try_remove(&id)?.unwrap_or_default();
                encoding_ids.data_type = Some(id.clone());
                let namespace = id.namespace.as_str().to_owned();
                if result
                    .try_insert(
                        id,
                        TypeInfo {
                            name,
                            is_abstract: node.base.is_abstract,
                            definition: node.definition.clone(),
                            encoding_ids,
                            namespace,
                        },
                    )?
                    .is_some()
                {
                    return Err(CodeGenError::other("duplicate logical data type identity"));
                }
            }
            Ok::<_, CodeGenError>(result)
        })()?;
        self.namespaces.context.check()?;
        // Only success is cached. Concurrent preparations lose by dropping their complete owners.
        let _ = self.type_info.set(prepared);
        self.type_info
            .get()
            .ok_or_else(|| CodeGenError::other("successful identity index was not cached"))
    }
}

#[cfg(test)]
mod namespace_contract_tests {
    use super::NodeSetInput;
    use std::path::Path;
    #[test]
    fn namespace_contract_wire_slots_are_not_dropped() -> Result<(), Box<dyn std::error::Error>> {
        let xml=opcua_xml::schema::ua_node_set::load_nodeset2_file(r#"<UANodeSet xmlns="http://opcfoundation.org/UA/2011/03/UANodeSet.xsd"><NamespaceUris><Uri>http://opcfoundation.org/UA/</Uri><Uri>urn:source</Uri></NamespaceUris><Models><Model ModelUri="urn:source"/></Models></UANodeSet>"#)?.node_set.ok_or("missing setup nodeset")?;
        let source = NodeSetInput::from_xml(
            xml,
            Path::new("source.xml"),
            64,
            4096,
            crate::test_support::context()?,
        )?;
        assert_eq!(source.namespaces.entries.len(), 3);
        assert_eq!(
            source.namespaces.entries[1].as_str(),
            "http://opcfoundation.org/UA/"
        );
        assert_eq!(source.namespaces.entries[2].as_str(), "urn:source");
        assert_eq!(
            source.node_id("ns=2;i=123")?,
            source.node_id("nsu=urn:source;i=123")?
        );
        Ok(())
    }
}

#[cfg(test)]
mod lazy_index_recovery_tests {
    use super::NodeSetInput;
    use crate::{error::CodeGenErrorKind, input::context::GenerationContext};
    use ng_gateway_runtime::{admission::ByteBudget, cancellation::Cancellation};
    use std::{
        path::Path,
        time::{Duration, Instant},
    };
    #[test]
    fn nodeset_transient_quota_rejection_recovers_both_lazy_indices(
    ) -> Result<(), Box<dyn std::error::Error>> {
        for types in [false, true] {
            let budget = {
                let root = ByteBudget::control_bytes().expect("test root layout");
                ByteBudget::try_new(root.checked_add(1024 * 1024).expect("test quota total"))
                    .expect("test budget admission")
            };
            let cancellation = Cancellation::scope(None, budget.clone())?;
            let context = GenerationContext::new(
                budget.clone(),
                cancellation,
                Instant::now() + Duration::from_secs(60),
            )?;
            let xml=opcua_xml::schema::ua_node_set::load_nodeset2_file(r#"<UANodeSet xmlns="http://opcfoundation.org/UA/2011/03/UANodeSet.xsd"><NamespaceUris><Uri>urn:retry</Uri></NamespaceUris><Models><Model ModelUri="urn:retry"/></Models><UADataType NodeId="ns=1;s=Child" BrowseName="1:Child"><References><Reference ReferenceType="i=45" IsForward="false">ns=1;s=Parent</Reference></References></UADataType></UANodeSet>"#)?.node_set.ok_or("missing source")?;
            let source = NodeSetInput::from_xml(xml, Path::new("retry.xml"), 64, 4096, context)?;
            let held = budget
                .reserve(budget.limit() - budget.used_bytes())
                .ok_or("cannot stage competing owner")?;
            let rejected = if types {
                source.get_type_info().map(|index| index.len())
            } else {
                source.get_parent_type_ids().map(|index| index.len())
            };
            assert!(matches!(
                rejected.as_ref().err().map(|error| error.kind()),
                Some(CodeGenErrorKind::Quota)
            ));
            drop(held);
            let recovered = if types {
                source.get_type_info().map(|index| index.len())
            } else {
                source.get_parent_type_ids().map(|index| index.len())
            };
            assert!(
                recovered.is_ok(),
                "released original quota must allow the same lazy index to retry: {recovered:?}"
            );
            assert_eq!(recovered?, 1);
            drop(source);
            assert_eq!(
                budget.used_bytes(),
                ByteBudget::control_bytes().expect("root layout")
            );
        }
        Ok(())
    }
    #[test]
    fn concurrent_success_cache_and_fast_path_keep_original_authority(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let budget = {
            let root = ByteBudget::control_bytes().expect("test root layout");
            ByteBudget::try_new(root.checked_add(1024 * 1024).expect("test quota total"))
                .expect("test budget admission")
        };
        let cancellation = Cancellation::scope(None, budget.clone())?;
        let context = GenerationContext::new(
            budget.clone(),
            cancellation.clone(),
            Instant::now() + Duration::from_secs(60),
        )?;
        let xml=opcua_xml::schema::ua_node_set::load_nodeset2_file(r#"<UANodeSet xmlns="http://opcfoundation.org/UA/2011/03/UANodeSet.xsd"><NamespaceUris><Uri>urn:concurrent</Uri></NamespaceUris><Models><Model ModelUri="urn:concurrent"/></Models><UADataType NodeId="ns=1;s=Child" BrowseName="1:Child"><References><Reference ReferenceType="i=45" IsForward="false">ns=1;s=Parent</Reference></References></UADataType></UANodeSet>"#)?.node_set.ok_or("missing source")?;
        let source = NodeSetInput::from_xml(xml, Path::new("concurrent.xml"), 64, 4096, context)?;
        let barrier = std::sync::Barrier::new(4);
        let addresses = std::thread::scope(|scope| {
            let workers = (0..4)
                .map(|_| {
                    scope.spawn(|| {
                        barrier.wait();
                        source
                            .get_parent_type_ids()
                            .map(|index| std::ptr::from_ref(index).addr())
                    })
                })
                .collect::<Vec<_>>();
            workers
                .into_iter()
                .map(|worker| {
                    worker
                        .join()
                        .map_err(|_| "cache worker panicked")?
                        .map_err(|_| "original cache preparation failed")
                })
                .collect::<Result<Vec<_>, _>>()
        })?;
        assert_eq!(addresses.len(), 4);
        assert!(addresses.iter().all(|address| *address == addresses[0]));
        assert_eq!(source.get_parent_type_ids()?.len(), 1);
        source.get_type_info()?;
        let cached = budget.used_bytes();
        cancellation.cancel();
        assert!(matches!(
            source
                .get_parent_type_ids()
                .as_ref()
                .err()
                .map(|e| e.kind()),
            Some(CodeGenErrorKind::Cancelled)
        ));
        assert!(matches!(
            source.get_type_info().as_ref().err().map(|e| e.kind()),
            Some(CodeGenErrorKind::Cancelled)
        ));
        assert_eq!(budget.used_bytes(), cached);
        drop(source);
        drop(cancellation);
        assert_eq!(
            budget.used_bytes(),
            ByteBudget::control_bytes().expect("root layout")
        );
        Ok(())
    }
}
