use crate::import::{
    ImportedItem, ImportedReference, NodeSetImport, NodeSetItems, NodeSetNamespaces,
};
use std::{hash::BuildHasher, path::Path, sync::Arc};

use hashbrown::HashMap;
use opcua_types::{
    admission::{buffer::StagedVec, DecodeScope, Decoded},
    extension_object::ExtensionObject,
    Context, DataTypeDefinition, DataValue, DecodingOptions, EncodingResult, EnumDefinition,
    EnumField, Error, LocalizedText, NodeClass, NodeId, QualifiedName, StatusCode,
    StructureDefinition, StructureField, StructureType, TypeLoader, TypeLoaderCollection, UAString,
    Variant,
};
use {
    opcua_xml::error::XmlError, opcua_xml::schema::ua_node_set,
    opcua_xml::schema::ua_node_set::load_nodeset2_file,
    opcua_xml::schema::ua_node_set::ArrayDimensions,
    opcua_xml::schema::ua_node_set::ListOfReferences, opcua_xml::schema::ua_node_set::UADataType,
    opcua_xml::schema::ua_node_set::UAMethod, opcua_xml::schema::ua_node_set::UANodeSet,
    opcua_xml::schema::ua_node_set::UAObject, opcua_xml::schema::ua_node_set::UAObjectType,
    opcua_xml::schema::ua_node_set::UAReferenceType, opcua_xml::schema::ua_node_set::UAVariable,
    opcua_xml::schema::ua_node_set::UAVariableType, opcua_xml::schema::ua_node_set::UAView,
};

use crate::{
    variable::VariableSpecification, AccessLevel, Base, DataType, EventNotifier, Method, NodeType,
    Object, ObjectType, ReferenceType, Variable, VariableType, View,
};

/// [`NodeSetImport`] implementation for dynamically loading NodeSet2 files at
/// runtime. Note that structures must be loaded with a type loader. By default
/// the type loader for the base types is registered, but if your NodeSet2 file uses custom types
/// you will have to add an [`TypeLoader`] using [`NodeSet2Import::add_type_loader`].
pub struct NodeSet2Import {
    type_loaders: TypeLoaderCollection,
    dependent_namespaces: Vec<String>,
    preferred_locale: String,
    aliases: HashMap<String, String>,
    file: UANodeSet,
}

#[derive(thiserror::Error, Debug)]
/// Error when loading NodeSet2 XML.
pub enum LoadXmlError {
    /// The XML file failed to parse.
    #[error("{0}")]
    Xml(#[from] XmlError),
    /// The file failed to load.
    #[error("{0}")]
    Io(#[from] std::io::Error),
    /// The nodeset section is missing from the file. It is most likely invalid.
    #[error("Missing <NodeSet> section from file")]
    MissingNodeSet,
}

impl NodeSet2Import {
    /// Create a new NodeSet2 importer.
    /// The `dependent_namespaces` array contains namespaces that this nodeset requires, in order,
    /// but that are _not_ included in the nodeset file itself.
    /// It does not need to include the base namespace, but it may.
    ///
    /// # Example
    ///
    /// ```ignore
    /// NodeSet2Import::new(
    ///     "en",
    ///     "My.ISA95.Extension.NodeSet2.xml",
    ///     // Since we depend on ISA95, we need to include the ISA95 namespace.
    ///     // Typically, the NodeSet will reference ns=1 as ISA95, and ns=2 as its own
    ///     // namespace, this will allow us to interpret ns=1 correctly. Without this,
    ///     // we would panic when failing to look up ns=2.
    ///     vec!["http://www.OPCFoundation.org/UA/2013/01/ISA95"]
    /// )
    /// ```
    pub fn new(
        preferred_locale: &str,
        path: impl AsRef<Path>,
        dependent_namespaces: Vec<String>,
    ) -> Result<Self, LoadXmlError> {
        let content = std::fs::read_to_string(path)?;
        Self::new_str(preferred_locale, &content, dependent_namespaces)
    }

    /// Create a new NodeSet2 importer from an already loaded `NodeSet2.xml` file.
    ///
    /// See documentation of [NodeSet2Import::new].
    pub fn new_str(
        preferred_locale: &str,
        nodeset: &str,
        dependent_namespaces: Vec<String>,
    ) -> Result<Self, LoadXmlError> {
        let nodeset = load_nodeset2_file(nodeset)?;
        let nodeset = nodeset.node_set.ok_or(LoadXmlError::MissingNodeSet)?;

        Ok(Self::new_nodeset(
            preferred_locale,
            nodeset,
            dependent_namespaces,
        ))
    }

    /// Create a new importer with a pre-loaded nodeset.
    /// The `dependent_namespaces` array contains namespaces that this nodeset requires, in order,
    /// but that are _not_ included in the nodeset file itself.
    /// It does not need to include the base namespace, but it may.
    pub fn new_nodeset(
        preferred_locale: &str,
        nodeset: UANodeSet,
        dependent_namespaces: Vec<String>,
    ) -> Self {
        let aliases = nodeset
            .aliases
            .iter()
            .flat_map(|i| i.aliases.iter())
            .map(|alias| (alias.alias.clone(), alias.id.0.clone()))
            .collect();
        Self {
            preferred_locale: preferred_locale.to_owned(),
            type_loaders: TypeLoaderCollection::new(),
            file: nodeset,
            dependent_namespaces,
            aliases,
        }
    }

    /// Add a type loader for importing types from XML.
    ///
    /// Any custom variable Value must be supported by one of the added
    /// type loaders in order for the node set import to work.
    pub fn add_type_loader(&mut self, loader: Arc<dyn TypeLoader>) {
        self.type_loaders.add(loader);
    }

    fn select_localized_text<'a>(
        &self,
        texts: &'a [ua_node_set::LocalizedText],
    ) -> Option<&'a ua_node_set::LocalizedText> {
        let mut selected = None;
        for text in texts {
            if text.locale.0.is_empty() && selected.is_none()
                || text.locale.0 == self.preferred_locale
            {
                selected = Some(text);
            }
        }
        selected.or_else(|| texts.first())
    }

    fn make_text(
        &self,
        value: &str,
        ctx: &Context<'_>,
        scope: &DecodeScope,
    ) -> EncodingResult<UAString> {
        if value.len() > ctx.options().max_string_length {
            return Err(Error::new(
                StatusCode::BadEncodingLimitsExceeded,
                "NodeSet property exceeds string limit",
            ));
        }
        UAString::copy_from(value, scope)
    }

    fn make_localized_text(
        &self,
        texts: &[ua_node_set::LocalizedText],
        ctx: &Context<'_>,
        scope: &DecodeScope,
    ) -> EncodingResult<LocalizedText> {
        match self.select_localized_text(texts) {
            Some(value) => Ok(LocalizedText {
                locale: self.make_text(&value.locale.0, ctx, scope)?,
                text: self.make_text(&value.text, ctx, scope)?,
            }),
            None => Ok(LocalizedText::null()),
        }
    }

    fn make_node_id(
        &self,
        node_id: &ua_node_set::NodeId,
        ctx: &Context<'_>,
        scope: &DecodeScope,
    ) -> EncodingResult<NodeId> {
        let mut parsed = NodeId::parse_scoped(ctx.resolve_alias(&node_id.0), scope, ctx.options())?;
        parsed.namespace = ctx.resolve_namespace_index(parsed.namespace)?;
        Ok(parsed)
    }

    fn make_qualified_name(
        &self,
        value: &ua_node_set::QualifiedName,
        ctx: &Context<'_>,
        scope: &DecodeScope,
    ) -> EncodingResult<QualifiedName> {
        let (namespace, name) = match value.0.split_once(':') {
            Some((namespace, name))
                if !namespace.is_empty() && namespace.bytes().all(|byte| byte.is_ascii_digit()) =>
            {
                (
                    namespace.parse::<u16>().map_err(|_| {
                        Error::new(
                            StatusCode::BadBrowseNameInvalid,
                            "NodeSet browse name namespace exceeds UInt16",
                        )
                    })?,
                    name,
                )
            }
            _ => (0, value.0.as_str()),
        };
        Ok(QualifiedName {
            namespace_index: ctx.resolve_namespace_index(namespace)?,
            name: self.make_text(name, ctx, scope)?,
        })
    }

    fn make_array_dimensions(
        &self,
        value: &ArrayDimensions,
        ctx: &Context<'_>,
        scope: &DecodeScope,
    ) -> EncodingResult<Option<Vec<u32>>> {
        if value.0.trim().is_empty() {
            return Ok(None);
        }
        let count = value.0.split(',').count();
        if count > ctx.options().max_array_length {
            return Err(Error::new(
                StatusCode::BadEncodingLimitsExceeded,
                "NodeSet dimensions exceed array limit",
            ));
        }
        scope.reserve_array::<u32>(count)?;
        let mut result = Vec::new();
        result.try_reserve_exact(count).map_err(|_| {
            Error::new(
                StatusCode::BadOutOfMemory,
                "Cannot allocate admitted NodeSet dimensions",
            )
        })?;
        if result.capacity() != count {
            return Err(Error::new(
                StatusCode::BadInternalError,
                "NodeSet dimensions backing differs from admission",
            ));
        }
        for axis in value.0.split(',') {
            result.push(axis.trim().parse::<u32>().map_err(|_| {
                Error::new(
                    StatusCode::BadNodeAttributesInvalid,
                    "Invalid NodeSet array dimension",
                )
            })?);
        }
        Ok(Some(result))
    }

    fn make_base(
        &self,
        ctx: &Context<'_>,
        base: &ua_node_set::UANodeBase,
        node_class: NodeClass,
    ) -> EncodingResult<Base> {
        let id_scope = ctx.allocation_scope()?;
        let id = self.make_node_id(&base.node_id, ctx, &id_scope)?;
        let name_scope = ctx.allocation_scope()?;
        let name = self.make_qualified_name(&base.browse_name, ctx, &name_scope)?;
        let display_scope = ctx.allocation_scope()?;
        let display = self.make_localized_text(&base.display_names, ctx, &display_scope)?;
        let description = if base.description.is_empty() {
            None
        } else {
            let scope = ctx.allocation_scope()?;
            let value = self.make_localized_text(&base.description, ctx, &scope)?;
            Some(scope.finish(value))
        };
        Base::new_full(
            id_scope.finish(id),
            node_class,
            name_scope.finish(name),
            display_scope.finish(display),
            description,
            Some(base.write_mask.0),
            Some(base.user_write_mask.0),
        )
    }

    fn make_references(
        &self,
        ctx: &Context<'_>,
        refs: &Option<ListOfReferences>,
    ) -> EncodingResult<Decoded<Vec<ImportedReference>>> {
        let count = refs.as_ref().map_or(0, |value| value.references.len());
        let scope = ctx.allocation_scope()?;
        let mut result = StagedVec::new(&scope, ctx.options().max_array_length)?;
        if let Some(refs) = refs {
            let mut input = refs.references.iter();
            result.fill_with(count, || {
                let value = input.next().ok_or_else(|| {
                    Error::new(
                        StatusCode::BadInternalError,
                        "NodeSet reference source changed during import",
                    )
                })?;
                let target_scope = ctx.allocation_scope()?;
                let target_id = self.make_node_id(&value.node_id, ctx, &target_scope)?;
                let type_scope = ctx.allocation_scope()?;
                let type_id = self.make_node_id(&value.reference_type, ctx, &type_scope)?;
                Ok(ImportedReference {
                    target_id: target_scope.finish(target_id),
                    type_id: type_scope.finish(type_id),
                    is_forward: value.is_forward,
                })
            })?;
        }
        result.finish()
    }

    fn make_object(&self, ctx: &Context<'_>, node: &UAObject) -> EncodingResult<ImportedItem> {
        let node_value = NodeType::try_from({
            let base = self.make_base(ctx, &node.base.base, NodeClass::Object)?;
            Object::new(
                base,
                EventNotifier::from_bits_truncate(node.event_notifier.0),
            )
        }?)?;
        Ok(ImportedItem {
            node: node_value,
            references: self.make_references(ctx, &node.base.base.references)?,
        })
    }

    fn make_method(&self, ctx: &Context<'_>, node: &UAMethod) -> EncodingResult<ImportedItem> {
        let node_value = NodeType::try_from({
            let base = self.make_base(ctx, &node.base.base, NodeClass::Method)?;
            Method::new(base, node.executable, node.user_executable)
        }?)?;
        Ok(ImportedItem {
            node: node_value,
            references: self.make_references(ctx, &node.base.base.references)?,
        })
    }

    fn make_view(&self, ctx: &Context<'_>, node: &UAView) -> EncodingResult<ImportedItem> {
        let node_value = NodeType::try_from({
            let base = self.make_base(ctx, &node.base.base, NodeClass::View)?;
            View::new(
                base,
                EventNotifier::from_bits_truncate(node.event_notifier.0),
                node.contains_no_loops,
            )
        }?)?;
        Ok(ImportedItem {
            node: node_value,
            references: self.make_references(ctx, &node.base.base.references)?,
        })
    }

    fn make_object_type(
        &self,
        ctx: &Context<'_>,
        node: &UAObjectType,
    ) -> EncodingResult<ImportedItem> {
        let node_value = NodeType::try_from({
            let base = self.make_base(ctx, &node.base.base, NodeClass::ObjectType)?;
            ObjectType::new(base, node.base.is_abstract)
        }?)?;
        Ok(ImportedItem {
            node: node_value,
            references: self.make_references(ctx, &node.base.base.references)?,
        })
    }

    fn make_data_type(
        &self,
        ctx: &Context<'_>,
        node: &UADataType,
        index: &NodeSetIndex<'_>,
    ) -> EncodingResult<ImportedItem> {
        let node_value = NodeType::try_from({
            let base = self.make_base(ctx, &node.base.base, NodeClass::DataType)?;
            DataType::new(
                base,
                node.base.is_abstract,
                node.definition
                    .as_ref()
                    .map(|_| self.make_data_type_def(node, index, ctx))
                    .transpose()?,
            )
        }?)?;
        Ok(ImportedItem {
            node: node_value,
            references: self.make_references(ctx, &node.base.base.references)?,
        })
    }

    fn make_reference_type(
        &self,
        ctx: &Context<'_>,
        node: &UAReferenceType,
    ) -> EncodingResult<ImportedItem> {
        let node_value = NodeType::try_from({
            let base = self.make_base(ctx, &node.base.base, NodeClass::ReferenceType)?;
            let inverse = if node.inverse_names.is_empty() {
                None
            } else {
                let scope = ctx.allocation_scope()?;
                let value = self.make_localized_text(&node.inverse_names, ctx, &scope)?;
                Some(scope.finish(value))
            };
            ReferenceType::new(base, node.symmetric, node.base.is_abstract, inverse)
        }?)?;
        Ok(ImportedItem {
            node: node_value,
            references: self.make_references(ctx, &node.base.base.references)?,
        })
    }

    fn make_variable(&self, ctx: &Context<'_>, node: &UAVariable) -> EncodingResult<ImportedItem> {
        let node_value = NodeType::try_from({
            let base = self.make_base(ctx, &node.base.base, NodeClass::Variable)?;
            let type_scope = ctx.allocation_scope()?;
            let data_type = self.make_node_id(&node.data_type, ctx, &type_scope)?;
            let value = match &node.value {
                Some(value) => Variant::from_nodeset(&value.0, ctx)?.map(DataValue::from),
                None => ctx.allocation_scope()?.finish(DataValue::null()),
            };
            let dimension_scope = ctx.allocation_scope()?;
            let dimensions =
                self.make_array_dimensions(&node.array_dimensions, ctx, &dimension_scope)?;
            let array_dimensions = dimensions.map(|value| dimension_scope.finish(value));
            Variable::new(
                base,
                VariableSpecification {
                    data_type: type_scope.finish(data_type),
                    historizing: node.historizing,
                    value_rank: node.value_rank.0,
                    value,
                    access_level: AccessLevel::from_bits_truncate(node.access_level.0),
                    user_access_level: AccessLevel::from_bits_truncate(node.user_access_level.0),
                    array_dimensions,
                    minimum_sampling_interval: Some(node.minimum_sampling_interval.0),
                },
            )
        }?)?;
        Ok(ImportedItem {
            node: node_value,
            references: self.make_references(ctx, &node.base.base.references)?,
        })
    }

    fn make_variable_type(
        &self,
        ctx: &Context<'_>,
        node: &UAVariableType,
    ) -> EncodingResult<ImportedItem> {
        let node_value = NodeType::try_from({
            let base = self.make_base(ctx, &node.base.base, NodeClass::VariableType)?;
            let type_scope = ctx.allocation_scope()?;
            let data_type = self.make_node_id(&node.data_type, ctx, &type_scope)?;
            let value = node
                .value
                .as_ref()
                .map(|value| {
                    Variant::from_nodeset(&value.0, ctx).map(|value| value.map(DataValue::from))
                })
                .transpose()?;
            let dimension_scope = ctx.allocation_scope()?;
            let dimensions =
                self.make_array_dimensions(&node.array_dimensions, ctx, &dimension_scope)?;
            let array_dimensions = dimensions.map(|value| dimension_scope.finish(value));
            VariableType::new(
                base,
                type_scope.finish(data_type),
                node.base.is_abstract,
                node.value_rank.0,
                value,
                array_dimensions,
            )
        }?)?;
        Ok(ImportedItem {
            node: node_value,
            references: self.make_references(ctx, &node.base.base.references)?,
        })
    }
}

impl NodeSetImport for NodeSet2Import {
    fn register_namespaces(
        &self,
        namespaces: &mut opcua_types::namespaces::mapper::NodeSetNamespaceMapper,
    ) -> opcua_types::EncodingResult<()> {
        // If the root namespace is in the namespace array, use absolute indexes,
        // else, start at 1
        let mut offset = 1;
        for (idx, ns) in self
            .dependent_namespaces
            .iter()
            .map(String::as_str)
            .chain(self.owned_namespaces())
            .enumerate()
        {
            if ns == "http://opcfoundation.org/UA/" {
                offset = 0;
                continue;
            }
            let index = idx
                .checked_add(offset)
                .and_then(|index| u16::try_from(index).ok())
                .ok_or_else(|| {
                    opcua_types::Error::new(
                        opcua_types::StatusCode::BadOutOfRange,
                        "NodeSet namespace index exceeds UInt16",
                    )
                })?;
            namespaces.add_namespace(ns, index)?;
        }
        Ok(())
    }

    fn owned_namespaces(&self) -> NodeSetNamespaces<'_> {
        self.file.namespace_uris.as_ref().map_or_else(
            || NodeSetNamespaces::from(&[] as &[String]),
            |values| NodeSetNamespaces::from(values.uris.as_slice()),
        )
    }

    fn load<'a>(
        &'a self,
        namespaces: &'a opcua_types::namespaces::mapper::NodeSetNamespaceMapper<'_>,
    ) -> EncodingResult<NodeSetItems<'a>> {
        let mut ctx = Context::new(
            namespaces.namespaces(),
            &self.type_loaders,
            DecodingOptions::default(),
        );
        ctx.set_index_map(namespaces.index_map());
        ctx.set_aliases(&self.aliases);
        let index = self.index_nodes(&ctx)?;
        Ok(NodeSetItems::new(
            namespaces.namespaces().allocation_budget(),
            self.file.nodes.iter().map(move |raw_node| match raw_node {
                opcua_xml::schema::ua_node_set::UANode::Object(node) => {
                    self.make_object(&ctx, node)
                }
                opcua_xml::schema::ua_node_set::UANode::Variable(node) => {
                    self.make_variable(&ctx, node)
                }
                opcua_xml::schema::ua_node_set::UANode::Method(node) => {
                    self.make_method(&ctx, node)
                }
                opcua_xml::schema::ua_node_set::UANode::View(node) => self.make_view(&ctx, node),
                opcua_xml::schema::ua_node_set::UANode::ObjectType(node) => {
                    self.make_object_type(&ctx, node)
                }
                opcua_xml::schema::ua_node_set::UANode::VariableType(node) => {
                    self.make_variable_type(&ctx, node)
                }
                opcua_xml::schema::ua_node_set::UANode::DataType(node) => {
                    self.make_data_type(&ctx, node, &index)
                }
                opcua_xml::schema::ua_node_set::UANode::ReferenceType(node) => {
                    self.make_reference_type(&ctx, node)
                }
            }),
        ))
    }
}

#[cfg(test)]
mod tests {
    use opcua_types::namespaces::mapper::NodeSetNamespaceMapper;
    use opcua_types::namespaces::NamespaceMap;
    use opcua_types::{DataTypeId, EUInformation, LocalizedText, NodeId, QualifiedName, Variant};

    use crate::{import::NodeSetImport, NodeBase, NodeType};

    use super::NodeSet2Import;

    const TEST_NODESET: &str = r#"
<UANodeSet xmlns:xsi="http://www.w3.org/2001/XMLSchema-instance" xmlns:xsd="http://www.w3.org/2001/XMLSchema" LastModified="2023-12-15T00:00:00Z" xmlns="http://opcfoundation.org/UA/2011/03/UANodeSet.xsd">
  <NamespaceUris>
    <Uri>http://test.com</Uri>
  </NamespaceUris>
  <Models>
    <Model ModelUri="http://test.com" Version="1.00" PublicationDate="2013-11-06T00:00:00Z">
      <RequiredModel ModelUri="http://opcfoundation.org/UA/" />
    </Model>
  </Models>
  <Aliases>
    <Alias Alias="Int32">i=6</Alias>
    <Alias Alias="HasComponent">i=47</Alias>
    <Alias Alias="HasSubtype">i=45</Alias>
  </Aliases>
  <UAObject NodeId="ns=1;i=1" BrowseName="1:My Root">
    <DisplayName>My Root</DisplayName>
    <Description>My description</Description>
    <References>
      <Reference ReferenceType="HasComponent" IsForward="false">i=85</Reference>
      <Reference ReferenceType="i=40">i=61</Reference>
    </References>
  </UAObject>
  <UAVariable NodeId="ns=1;i=2" BrowseName="1:My Property" DataType="i=887">
    <DisplayName>My Property</DisplayName>
    <Description>My description</Description>
    <References>
      <Reference ReferenceType="i=40">i=68</Reference>
      <Reference ReferenceType="i=46" IsForward="false">ns=1;i=1</Reference>
    </References>
    <Value>
      <ExtensionObject>
        <TypeId><Identifier>i=888</Identifier></TypeId>
        <Body>
          <EUInformation>
            <NamespaceUri>http://unit-namespace.namespace</NamespaceUri>
            <UnitId>15</UnitId>
            <DisplayName>
                <Locale>en</Locale>
                <Text>Degrees Celsius</Text>
            </DisplayName>
          </EUInformation>
        </Body>
      </ExtensionObject>
    </Value>
  </UAVariable>
</UANodeSet>"#;

    #[test]
    fn test_load_xml_nodeset() {
        let import = NodeSet2Import::new_str("en", TEST_NODESET, vec![]).unwrap();
        assert_eq!(
            import.owned_namespaces().collect::<Vec<_>>(),
            vec!["http://test.com"]
        );
        let mut ns = NamespaceMap::try_default().expect("test namespace root admission");
        let mut map = NodeSetNamespaceMapper::new(&mut ns);
        import
            .register_namespaces(&mut map)
            .expect("valid NodeSet namespace fixture");
        let nodes: Vec<_> = import
            .load(&map)
            .expect("valid NodeSet setup fixture")
            .collect::<opcua_types::EncodingResult<Vec<_>>>()
            .expect("valid NodeSet node fixture");
        assert_eq!(nodes.len(), 2);
        let node = &nodes[0];
        let NodeType::Object(o) = &node.node else {
            panic!("Unexpected node type");
        };
        assert_eq!(o.display_name(), &LocalizedText::new("", "My Root"));
        assert_eq!(o.browse_name(), &QualifiedName::new(1, "My Root"));
        assert_eq!(node.references.len(), 2);

        let node = &nodes[1];
        let NodeType::Variable(v) = &node.node else {
            panic!("Unexpected node type");
        };
        assert_eq!(v.display_name(), &LocalizedText::new("", "My Property"));
        assert_eq!(v.browse_name(), &QualifiedName::new(1, "My Property"));
        assert_eq!(v.data_type(), &NodeId::from(DataTypeId::EuInformation));
        let Some(Variant::ExtensionObject(body)) = &v.value.value else {
            panic!("Missing admitted EUInformation value");
        };
        let info = body
            .inner_as::<EUInformation>()
            .expect("typed imported EUInformation");
        assert_eq!(
            info.namespace_uri.as_ref(),
            "http://unit-namespace.namespace"
        );
        assert_eq!(info.unit_id, 15);
        assert_eq!(
            info.display_name,
            LocalizedText::new("en", "Degrees Celsius")
        );
        assert_eq!(info.description, LocalizedText::null());
    }

    #[test]
    fn legal_runtime_argument_node_keeps_original_body_through_read_and_node_retirement(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let xml = r#"<UANodeSet xmlns="http://opcfoundation.org/UA/2011/03/UANodeSet.xsd">
          <NamespaceUris><Uri>urn:ng:argument:runtime</Uri></NamespaceUris>
          <UAVariable NodeId="ns=1;i=42" BrowseName="1:Argument" DataType="i=296" ValueRank="-1">
            <DisplayName>Argument</DisplayName>
            <Value><ExtensionObject>
              <TypeId><Identifier>i=297</Identifier></TypeId>
              <Body><Argument><Name>Rows</Name><DataType><Identifier>i=6</Identifier></DataType>
                <ValueRank>2</ValueRank><ArrayDimensions><UInt32>2</UInt32><UInt32>3</UInt32></ArrayDimensions>
              </Argument></Body>
            </ExtensionObject></Value>
          </UAVariable>
        </UANodeSet>"#;
        let import = NodeSet2Import::new_str("en", xml, vec![])?;
        let mut namespaces = NamespaceMap::try_default().expect("test namespace root admission");
        let budget = namespaces.allocation_budget().clone();
        let mut mapper = NodeSetNamespaceMapper::new(&mut namespaces);
        import.register_namespaces(&mut mapper)?;
        let items = import
            .load(&mapper)?
            .collect::<opcua_types::EncodingResult<Vec<_>>>()?;
        let NodeType::Variable(variable) = &items[0].node else {
            return Err("Argument node is not a Variable".into());
        };
        let Some(Variant::ExtensionObject(body)) = &variable.value.value else {
            return Err("Argument variable has no original body".into());
        };
        let original = body
            .inner_as::<opcua_types::argument::Argument>()
            .ok_or("missing typed Argument")?;
        assert_eq!(
            original.array_dimensions.as_deref(),
            Some([2, 3].as_slice())
        );
        let read = variable.value(
            opcua_types::TimestampsToReturn::Both,
            &opcua_types::numeric_range::NumericRange::default(),
            &opcua_types::DataEncoding::Binary,
            0.0,
        )?;
        assert_eq!(read.source_timestamp, None);
        let Some(Variant::ExtensionObject(read_body)) = &read.value else {
            return Err("Argument read has no original body".into());
        };
        let read_value = read_body
            .inner_as::<opcua_types::argument::Argument>()
            .ok_or("missing read Argument")?;
        assert!(std::ptr::eq(original, read_value));
        let retained = opcua_types::extension_object::body::ExtensionBody::<
            opcua_types::argument::Argument,
        >::try_from(read_body.clone())
        .map_err(|_| "wrong Argument body type")?;
        drop(items);
        drop(read);
        let held = budget.used_bytes();
        assert!(held >= 2 * std::mem::size_of::<u32>());
        assert_eq!(retained.name.as_ref(), "Rows");
        assert_eq!(
            retained.array_dimensions.as_deref(),
            Some([2, 3].as_slice())
        );
        drop(retained);
        assert!(budget.used_bytes() < held);
        drop(mapper);
        drop(namespaces);
        assert_eq!(
            budget.used_bytes(),
            ng_gateway_runtime::admission::ByteBudget::control_bytes().expect("root layout")
        );
        Ok(())
    }
}

#[cfg(test)]
mod definition_contract_tests {
    use super::*;
    use crate::NodeBase;
    use opcua_types::{
        namespaces::{mapper::NodeSetNamespaceMapper, NamespaceMap},
        DataTypeId,
    };

    /// Original file IDs and encoding names must be interpreted in their own namespace map.
    const STRUCTURE: &str = r#"<UANodeSet xmlns="http://opcfoundation.org/UA/2011/03/UANodeSet.xsd">
      <NamespaceUris><Uri>urn:ng:definition</Uri></NamespaceUris>
      <Aliases><Alias Alias="HasSubtype">i=45</Alias><Alias Alias="HasEncoding">i=38</Alias>
        <Alias Alias="HasTypeDefinition">i=40</Alias><Alias Alias="Int32">i=6</Alias></Aliases>
      <UADataType NodeId="ns=1;i=100" BrowseName="1:Parent" IsAbstract="true">
        <References><Reference ReferenceType="HasSubtype" IsForward="false">i=22</Reference></References>
        <Definition Name="1:Parent"><Field Name="BaseField" DataType="Int32" /></Definition>
      </UADataType>
      <UADataType NodeId="ns=1;i=101" BrowseName="1:Child">
        <References><Reference ReferenceType="HasSubtype" IsForward="false">ns=1;i=100</Reference>
          <Reference ReferenceType="HasEncoding">ns=1;i=201</Reference></References>
        <Definition Name="1:Child"><Field Name="ChildField" DataType="Int32" IsOptional="true" /></Definition>
      </UADataType>
      <UAObject NodeId="ns=1;i=201" BrowseName="Default Binary">
        <References><Reference ReferenceType="HasTypeDefinition">i=76</Reference></References>
      </UAObject>
    </UANodeSet>"#;

    /// Collecting all fallible items is mandatory before any caller publishes a model.
    fn load(source: &str) -> EncodingResult<Vec<ImportedItem>> {
        let import = NodeSet2Import::new_str("en", source, Vec::new()).map_err(Error::decoding)?;
        let mut namespaces = NamespaceMap::try_default().expect("test namespace root admission");
        namespaces.add_namespace("urn:preexisting")?;
        let mut mapper = NodeSetNamespaceMapper::new(&mut namespaces);
        import.register_namespaces(&mut mapper)?;
        let items = import.load(&mapper)?;
        items.collect()
    }

    /// Inherited fields precede declared fields and original file IDs are mapped exactly once.
    #[test]
    fn dynamic_definition_inherits_fields_and_resolves_encoding() -> EncodingResult<()> {
        let items = load(STRUCTURE)?;
        let data_type = items
            .iter()
            .find_map(|item| match &item.node {
                NodeType::DataType(value) if value.node_id() == &(2, 101) => Some(value),
                _ => None,
            })
            .expect("child DataType fixture");
        let Some(DataTypeDefinition::Structure(definition)) = data_type.data_type_definition()
        else {
            panic!("Expected admitted structure definition");
        };
        assert_eq!(definition.base_data_type, NodeId::new(2, 100u32));
        assert_eq!(definition.default_encoding_id, NodeId::new(2, 201u32));
        assert_eq!(
            definition.structure_type,
            StructureType::StructureWithOptionalFields
        );
        let fields = definition
            .fields
            .as_ref()
            .expect("structure fields fixture");
        assert_eq!(fields.len(), 2);
        assert_eq!(fields[0].name.as_ref(), "BaseField");
        assert_eq!(fields[1].name.as_ref(), "ChildField");
        assert_eq!(fields[0].data_type, DataTypeId::Int32);
        Ok(())
    }

    /// An Enumeration's first value may legally be -1; it is not a structure discriminator.
    #[test]
    fn dynamic_enumeration_accepts_negative_first_value() -> EncodingResult<()> {
        let xml = r#"<UANodeSet xmlns="http://opcfoundation.org/UA/2011/03/UANodeSet.xsd">
          <NamespaceUris><Uri>urn:enum</Uri></NamespaceUris>
          <UADataType NodeId="ns=1;i=10" BrowseName="1:Enum">
            <References><Reference ReferenceType="i=45" IsForward="false">i=29</Reference></References>
            <Definition Name="1:Enum"><Field Name="Unknown" Value="-1" /><Field Name="Ready" Value="0" /></Definition>
          </UADataType></UANodeSet>"#;
        let items = load(xml)?;
        let NodeType::DataType(data_type) = &items[0].node else {
            panic!("DataType fixture");
        };
        let Some(DataTypeDefinition::Enum(definition)) = data_type.data_type_definition() else {
            panic!("Expected enumeration determined by original type ancestry");
        };
        assert_eq!(
            definition.fields.as_ref().expect("enum fields")[0].value,
            -1
        );
        Ok(())
    }

    /// A cycle cannot be silently accepted or result in an unbounded ancestry walk.
    #[test]
    fn dynamic_definition_rejects_inheritance_cycle() {
        let xml = STRUCTURE.replace(
            "IsForward=\"false\">i=22</Reference>",
            "IsForward=\"false\">ns=1;i=101</Reference>",
        );
        assert!(
            matches!(load(&xml), Err(error) if error.status() == StatusCode::BadNodeAttributesInvalid)
        );
    }

    /// A duplicate field cannot override a base field or change the wire order silently.
    #[test]
    fn dynamic_definition_rejects_duplicate_inherited_field() {
        let xml = STRUCTURE.replace("Name=\"ChildField\"", "Name=\"BaseField\"");
        assert!(
            matches!(load(&xml), Err(error) if error.status() == StatusCode::BadNodeAttributesInvalid)
        );
    }

    /// Node identity is resolved before the index admits a unique entry.
    #[test]
    fn dynamic_definition_rejects_duplicate_resolved_node_id() {
        let xml = STRUCTURE.replace("NodeId=\"ns=1;i=201\"", "NodeId=\"ns=1;i=100\"");
        assert!(matches!(load(&xml), Err(error) if error.status() == StatusCode::BadNodeIdExists));
    }

    /// A homonymous encoding in another namespace does not acquire standard encoding authority.
    #[test]
    fn dynamic_definition_does_not_trust_foreign_binary_name() -> EncodingResult<()> {
        let xml = STRUCTURE.replace(
            "BrowseName=\"Default Binary\"",
            "BrowseName=\"1:Default Binary\"",
        );
        let items = load(&xml)?;
        let data_type = items
            .iter()
            .find_map(|item| match &item.node {
                NodeType::DataType(value) if value.node_id() == &(2, 101) => Some(value),
                _ => None,
            })
            .expect("child DataType fixture");
        let Some(DataTypeDefinition::Structure(definition)) = data_type.data_type_definition()
        else {
            panic!("Expected structure definition");
        };
        assert!(definition.default_encoding_id.is_null());
        Ok(())
    }
}

/// The input index retains original-domain buckets and the actual parsed NodeId owners.
struct NodeSetIndex<'a> {
    /// Buckets and each parsed key keep their exact original-domain allocation owners.
    entries:
        crate::allocation::table::AdmittedTable<(u64, Decoded<NodeId>, &'a ua_node_set::UANode)>,
    /// A per-import randomized hash authority is shared by all source identity lookups.
    hashes: std::collections::hash_map::RandomState,
}

impl<'a> NodeSetIndex<'a> {
    /// Borrow the actual source node without cloning its input tree or parsed key.
    fn get(&self, id: &NodeId) -> Option<&'a ua_node_set::UANode> {
        self.entries
            .find(self.hashes.hash_one(id), |entry| entry.1.as_ref() == id)
            .map(|entry| entry.2)
    }
}

impl NodeSet2Import {
    /// Resolve every original identity before exposing an iterator or accepting duplicate keys.
    fn index_nodes(&self, ctx: &Context<'_>) -> EncodingResult<NodeSetIndex<'_>> {
        if self.file.nodes.len() > ctx.options().max_array_length {
            return Err(Error::new(
                StatusCode::BadEncodingLimitsExceeded,
                "NodeSet index exceeds node limit",
            ));
        }
        let mut index = NodeSetIndex {
            entries: crate::allocation::table::AdmittedTable::new(
                ctx.namespaces().allocation_budget(),
            ),
            hashes: std::collections::hash_map::RandomState::new(),
        };
        index
            .entries
            .reserve(self.file.nodes.len(), |entry| entry.0)?;
        for node in &self.file.nodes {
            let scope = ctx.allocation_scope()?;
            let id = self.make_node_id(&node.base().node_id, ctx, &scope)?;
            let hash = index.hashes.hash_one(&id);
            if index
                .entries
                .find(hash, |entry| entry.1.as_ref() == &id)
                .is_some()
            {
                return Err(Error::new(
                    StatusCode::BadNodeIdExists,
                    "NodeSet contains duplicate resolved identity",
                ));
            }
            index.entries.insert_with(
                hash,
                |entry| entry.0,
                || Ok((hash, scope.finish(id), node)),
            )?;
        }
        Ok(index)
    }

    /// A DataType has exactly one inverse HasSubtype parent; malformed references stay errors.
    fn data_type_parent(
        &self,
        node: &UADataType,
        ctx: &Context<'_>,
    ) -> EncodingResult<Decoded<NodeId>> {
        let mut parent = None;
        if let Some(references) = &node.base.base.references {
            for reference in &references.references {
                let scope = ctx.allocation_scope()?;
                let reference_type = self.make_node_id(&reference.reference_type, ctx, &scope)?;
                if reference_type == opcua_types::ReferenceTypeId::HasSubtype
                    && !reference.is_forward
                {
                    if parent.is_some() {
                        return Err(Error::new(
                            StatusCode::BadNodeAttributesInvalid,
                            "DataType has ambiguous parent references",
                        ));
                    }
                    // The discriminator's temporary storage retires independently of the key owner.
                    let parent_scope = ctx.allocation_scope()?;
                    let id = self.make_node_id(&reference.node_id, ctx, &parent_scope)?;
                    parent = Some(parent_scope.finish(id));
                }
            }
        }
        parent.ok_or_else(|| {
            Error::new(
                StatusCode::BadNodeAttributesInvalid,
                "DataType definition has no parent",
            )
        })
    }

    /// Walk borrowed source definitions with bounded admitted scratch and explicit cycle checks.
    fn definition_lineage<'a>(
        &self,
        node: &'a UADataType,
        index: &NodeSetIndex<'a>,
        ctx: &Context<'_>,
    ) -> EncodingResult<(StagedVec<&'a UADataType>, bool)> {
        let scope = ctx.allocation_scope()?;
        let limit = usize::try_from(ctx.options().decoding_depth_gauge.max_depth())
            .map_err(|_| {
                Error::new(
                    StatusCode::BadEncodingLimitsExceeded,
                    "DataType ancestry depth exceeds platform",
                )
            })?
            .min(self.file.nodes.len());
        let mut path = StagedVec::new(&scope, limit)?;
        path.push_with(|| Ok(node))?;
        let option_set = node
            .definition
            .as_ref()
            .is_some_and(|definition| definition.is_option_set);
        loop {
            let current = path.as_slice().last().copied().ok_or_else(|| {
                Error::new(StatusCode::BadInternalError, "DataType ancestry is empty")
            })?;
            let parent = self.data_type_parent(current, ctx)?;
            if parent.as_ref() == &(0, 22) || parent.as_ref() == &(0, 12756) {
                return Ok((path, false));
            }
            if parent.as_ref() == &(0, 29) || parent.as_ref() == &(0, 12755) {
                return Ok((path, true));
            }
            if matches!(
                &parent.identifier,
                opcua_types::Identifier::Numeric(3 | 5 | 7 | 9)
            ) && parent.namespace == 0
            {
                if option_set {
                    return Ok((path, true));
                }
                return Err(Error::new(
                    StatusCode::BadNodeAttributesInvalid,
                    "UInteger definition requires IsOptionSet",
                ));
            }
            let Some(ua_node_set::UANode::DataType(parent)) = index.get(&parent) else {
                return Err(Error::new(
                    StatusCode::BadDataTypeIdUnknown,
                    "DataType ancestry requires an unavailable definition",
                ));
            };
            if path
                .as_slice()
                .iter()
                .any(|visited| std::ptr::eq(*visited, parent))
            {
                return Err(Error::new(
                    StatusCode::BadNodeAttributesInvalid,
                    "DataType inheritance contains a cycle",
                ));
            }
            path.push_with(|| Ok(parent))?;
        }
    }

    /// Only a standard qualified encoding object with the proper type can name binary encoding.
    fn default_binary_encoding(
        &self,
        node: &UADataType,
        index: &NodeSetIndex<'_>,
        ctx: &Context<'_>,
        output: &DecodeScope,
    ) -> EncodingResult<NodeId> {
        let mut selected = None;
        if let Some(references) = &node.base.base.references {
            for reference in &references.references {
                let scope = ctx.allocation_scope()?;
                let kind = self.make_node_id(&reference.reference_type, ctx, &scope)?;
                if kind != opcua_types::ReferenceTypeId::HasEncoding || !reference.is_forward {
                    continue;
                }
                if node.base.is_abstract {
                    return Err(Error::new(
                        StatusCode::BadNodeAttributesInvalid,
                        "Abstract DataType cannot define an encoding",
                    ));
                }
                let target = self.make_node_id(&reference.node_id, ctx, &scope)?;
                let Some(ua_node_set::UANode::Object(object)) = index.get(&target) else {
                    return Err(Error::new(
                        StatusCode::BadNodeIdUnknown,
                        "DataType encoding object is unavailable",
                    ));
                };
                let name = self.make_qualified_name(&object.base.base.browse_name, ctx, &scope)?;
                if name.namespace_index != 0 || name.name.as_ref() != "Default Binary" {
                    continue;
                }
                let mut definitions = 0usize;
                if let Some(references) = &object.base.base.references {
                    for reference in &references.references {
                        let scope = ctx.allocation_scope()?;
                        let kind = self.make_node_id(&reference.reference_type, ctx, &scope)?;
                        if kind == opcua_types::ReferenceTypeId::HasTypeDefinition
                            && reference.is_forward
                        {
                            let target = self.make_node_id(&reference.node_id, ctx, &scope)?;
                            if target != (0, 76) {
                                return Err(Error::new(
                                    StatusCode::BadNodeAttributesInvalid,
                                    "Default Binary has an invalid encoding type",
                                ));
                            }
                            definitions += 1;
                        }
                    }
                }
                if definitions != 1 || selected.is_some() {
                    return Err(Error::new(
                        StatusCode::BadNodeAttributesInvalid,
                        "Default Binary encoding identity is ambiguous",
                    ));
                }
                selected = Some(&reference.node_id);
            }
        }
        selected.map_or_else(
            || Ok(NodeId::null()),
            |id| self.make_node_id(id, ctx, output),
        )
    }

    /// Build complete attribute metadata from ancestry while the original dynamic body owns all output.
    fn make_data_type_def(
        &self,
        node: &UADataType,
        index: &NodeSetIndex<'_>,
        ctx: &Context<'_>,
    ) -> EncodingResult<DataTypeDefinition> {
        let (path, is_enum) = self.definition_lineage(node, index, ctx)?;
        let definition = node.definition.as_ref().ok_or_else(|| {
            Error::new(
                StatusCode::BadNodeAttributesInvalid,
                "DataType definition is missing",
            )
        })?;
        if is_enum && definition.is_union {
            return Err(Error::new(
                StatusCode::BadNodeAttributesInvalid,
                "Enumeration cannot be a union",
            ));
        }
        let count = path.as_slice().iter().try_fold(0usize, |count, node| {
            count
                .checked_add(
                    node.definition
                        .as_ref()
                        .map_or(0, |value| value.fields.len()),
                )
                .filter(|count| *count <= ctx.options().max_array_length)
                .ok_or_else(|| {
                    Error::new(
                        StatusCode::BadEncodingLimitsExceeded,
                        "Inherited DataType fields exceed limit",
                    )
                })
        })?;
        let mut names =
            crate::allocation::table::AdmittedTable::new(ctx.namespaces().allocation_budget());
        names.reserve(count, |name| index.hashes.hash_one(name))?;
        let fields = path
            .as_slice()
            .iter()
            .rev()
            .filter_map(|node| node.definition.as_ref())
            .flat_map(|definition| definition.fields.iter());
        let object = if is_enum {
            ExtensionObject::build(ctx.allocation_scope()?, |scope| {
                let mut values = scope.vector::<EnumField>(count)?;
                for field in fields {
                    self.validate_definition_field(field, &mut names, &index.hashes)?;
                    if field.is_optional || field.allow_sub_types {
                        return Err(Error::new(
                            StatusCode::BadNodeAttributesInvalid,
                            "Enumeration field cannot be optional or subtyped",
                        ));
                    }
                    values.push(EnumField {
                        value: field.value,
                        name: self.make_text(&field.name, ctx, scope)?,
                        display_name: self.make_localized_text(&field.display_names, ctx, scope)?,
                        description: self.make_localized_text(&field.descriptions, ctx, scope)?,
                    });
                }
                Ok(EnumDefinition {
                    fields: Some(values),
                })
            })?
        } else {
            ExtensionObject::build(ctx.allocation_scope()?, |scope| {
                let mut values = scope.vector::<StructureField>(count)?;
                let mut optional = false;
                let mut subtyped = false;
                for field in fields {
                    self.validate_definition_field(field, &mut names, &index.hashes)?;
                    optional |= field.is_optional;
                    subtyped |= field.allow_sub_types;
                    let rank = field.value_rank.0;
                    let mut dimensions =
                        self.make_array_dimensions(&field.array_dimensions, ctx, scope)?;
                    if rank != -1 && rank < 1 {
                        return Err(Error::new(
                            StatusCode::BadNodeAttributesInvalid,
                            "Structure field rank must be scalar or positive",
                        ));
                    }
                    if rank > 0 {
                        let rank = usize::try_from(rank).map_err(|_| {
                            Error::new(StatusCode::BadOutOfRange, "Structure rank exceeds platform")
                        })?;
                        if rank > ctx.options().max_array_length
                            || dimensions
                                .as_ref()
                                .is_some_and(|dimensions| dimensions.len() != rank)
                        {
                            return Err(Error::new(
                                StatusCode::BadNodeAttributesInvalid,
                                "Structure dimensions differ from rank",
                            ));
                        }
                        if dimensions.is_none() {
                            let mut value = scope.vector::<u32>(rank)?;
                            value.resize(rank, 0);
                            dimensions = Some(value);
                        }
                    } else if dimensions.is_some() {
                        return Err(Error::new(
                            StatusCode::BadNodeAttributesInvalid,
                            "Scalar structure field has dimensions",
                        ));
                    }
                    values.push(StructureField {
                        name: self.make_text(&field.name, ctx, scope)?,
                        description: self.make_localized_text(&field.descriptions, ctx, scope)?,
                        data_type: self.make_node_id(&field.data_type, ctx, scope)?,
                        value_rank: rank,
                        array_dimensions: dimensions,
                        max_string_length: u32::try_from(field.max_string_length).map_err(
                            |_| {
                                Error::new(
                                    StatusCode::BadOutOfRange,
                                    "Structure maximum string length exceeds UInt32",
                                )
                            },
                        )?,
                        is_optional: field.is_optional || field.allow_sub_types,
                    });
                }
                let structure_type = match (definition.is_union, optional, subtyped) {
                    (false, false, false) => StructureType::Structure,
                    (false, true, false) => StructureType::StructureWithOptionalFields,
                    (true, false, false) => StructureType::Union,
                    (false, false, true) => StructureType::StructureWithSubtypedValues,
                    (true, false, true) => StructureType::UnionWithSubtypedValues,
                    _ => {
                        return Err(Error::new(
                            StatusCode::BadNodeAttributesInvalid,
                            "Invalid union, optional and subtyped field combination",
                        ))
                    }
                };
                let parent = self.data_type_parent(node, ctx)?;
                Ok(StructureDefinition {
                    base_data_type: parent.as_ref().try_clone(scope)?,
                    default_encoding_id: self.default_binary_encoding(node, index, ctx, scope)?,
                    structure_type,
                    fields: Some(values),
                })
            })?
        };
        DataTypeDefinition::try_from(object)
            .map_err(|status| Error::new(status, "NodeSet definition body has an invalid type"))
    }

    /// Validate inherited names before output allocation; duplicate declarations are never overrides.
    fn validate_definition_field<'a>(
        &self,
        field: &'a ua_node_set::DataTypeField,
        names: &mut crate::allocation::table::AdmittedTable<&'a str>,
        hashes: &std::collections::hash_map::RandomState,
    ) -> EncodingResult<()> {
        if field.name.is_empty()
            || field.name.chars().count() > 512
            || field.name.chars().any(char::is_control)
        {
            return Err(Error::new(
                StatusCode::BadNodeAttributesInvalid,
                "Invalid DataType field name",
            ));
        }
        let hash = hashes.hash_one(field.name.as_str());
        if names
            .find(hash, |name| *name == field.name.as_str())
            .is_some()
        {
            return Err(Error::new(
                StatusCode::BadNodeAttributesInvalid,
                "Duplicate inherited DataType field name",
            ));
        }
        names.insert_with(
            hash,
            |name| hashes.hash_one(name),
            || Ok(field.name.as_str()),
        )
    }
}

#[cfg(test)]
mod definition_owner_tests {
    use super::*;
    use ng_gateway_runtime::admission::ByteBudget;
    use opcua_types::namespaces::{mapper::NodeSetNamespaceMapper, NamespaceMap};

    /// Source identity strings make key backing observable in addition to table buckets.
    const INPUT: &str = r#"<UANodeSet xmlns="http://opcfoundation.org/UA/2011/03/UANodeSet.xsd">
      <UADataType NodeId="s=first-definition-index-key" BrowseName="First" />
      <UADataType NodeId="s=second-definition-index-key" BrowseName="Second" />
    </UANodeSet>"#;

    /// Refusing index admission leaves the original pool reusable without retaining partial keys.
    #[test]
    fn definition_index_admission_refuses_and_recovers_in_original_domain() -> EncodingResult<()> {
        let import = NodeSet2Import::new_str("en", INPUT, Vec::new()).map_err(Error::decoding)?;
        let budget = {
            let root = ByteBudget::control_bytes().expect("test root layout");
            ByteBudget::try_new(root.checked_add(65_536).expect("test quota total"))
                .expect("test budget admission")
        };
        let namespaces = NamespaceMap::new(budget.clone());
        let ctx = Context::new(
            &namespaces,
            &import.type_loaders,
            DecodingOptions::default(),
        );
        let blocker = budget
            .reserve(65_536)
            .expect("full original domain fixture");
        assert!(matches!(import.index_nodes(&ctx), Err(error)
            if error.status() == StatusCode::BadEncodingLimitsExceeded));
        assert_eq!(
            budget.used_bytes(),
            65_536 + ByteBudget::control_bytes().expect("root layout")
        );
        drop(blocker);
        let index = import.index_nodes(&ctx)?;
        assert_eq!(index.entries.len(), 2);
        assert!(budget.used_bytes() > ByteBudget::control_bytes().expect("root layout"));
        assert!(ng_gateway_runtime::admission::ByteBudget::is_same_domain(
            index.entries.allocation_budget(),
            &budget
        ));
        drop(index);
        assert_eq!(
            budget.used_bytes(),
            ByteBudget::control_bytes().expect("root layout")
        );
        Ok(())
    }

    /// Index and iterator retirement cannot release backing retained by a published node.
    #[test]
    fn definition_iterator_retains_index_and_result_keeps_its_own_original_charge(
    ) -> EncodingResult<()> {
        let import = NodeSet2Import::new_str("en", INPUT, Vec::new()).map_err(Error::decoding)?;
        let budget = {
            let root = ByteBudget::control_bytes().expect("test root layout");
            ByteBudget::try_new(root.checked_add(65_536).expect("test quota total"))
                .expect("test budget admission")
        };
        let mut namespaces = NamespaceMap::new(budget.clone());
        let mapper = NodeSetNamespaceMapper::new(&mut namespaces);
        let mut items = import.load(&mapper)?;
        let index_bytes = budget.used_bytes();
        assert!(index_bytes > ByteBudget::control_bytes().expect("root layout"));
        let first = items.next().expect("first imported node fixture")?;
        assert!(budget.used_bytes() > index_bytes);
        drop(items);
        assert!(budget.used_bytes() > ByteBudget::control_bytes().expect("root layout"));
        drop(first);
        assert_eq!(
            budget.used_bytes(),
            ByteBudget::control_bytes().expect("root layout")
        );
        Ok(())
    }
}
