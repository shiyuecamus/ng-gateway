use syn::Ident;

use opcua_xml::schema::ua_node_set::ArrayDimensions;
use opcua_xml::schema::ua_node_set::DataTypeDefinition;
use opcua_xml::schema::ua_node_set::LocalizedText;
use opcua_xml::schema::ua_node_set::NodeId;
use opcua_xml::schema::ua_node_set::Reference;
use opcua_xml::schema::ua_node_set::UADataType;
use opcua_xml::schema::ua_node_set::UAMethod;
use opcua_xml::schema::ua_node_set::UANode;
use opcua_xml::schema::ua_node_set::UANodeBase;
use opcua_xml::schema::ua_node_set::UAObject;
use opcua_xml::schema::ua_node_set::UAObjectType;
use opcua_xml::schema::ua_node_set::UAReferenceType;
use opcua_xml::schema::ua_node_set::UAVariable;
use opcua_xml::schema::ua_node_set::UAVariableType;
use opcua_xml::schema::ua_node_set::UAView;
use proc_macro2::TokenStream;
use syn::parse_quote;
use syn::parse_str;
use syn::Expr;
use syn::ItemFn;

use crate::error::CodeGenError;
use crate::input::{
    nodeset::{NodeSetInput, TypeInfo},
    SchemaCache,
};
use crate::utils::node_id::{ModelNodeId, NodeIdVariant};
use crate::utils::owned_index::OwnedIndex;
use crate::utils::render::RenderExpr;

use crate::nodeset::XsdTypeCatalog;
use crate::nodeset::{literal, value::render_value};

use quote::quote;

pub struct NodeGenMethod {
    pub func: ItemFn,
    pub name: String,
}

/// Code generator that renders each node into a function that creates it.
pub struct NodeSetCodeGenerator<'a> {
    cache: &'a SchemaCache<'a>,
    preferred_locale: String,
    empty_text: LocalizedText,
    source: &'a crate::input::nodeset::NodeSetInput,
    node_counter: usize,
    types: &'a XsdTypeCatalog<'a>,
    type_info: &'a OwnedIndex<ModelNodeId, TypeInfo>,
}

impl<'a> NodeSetCodeGenerator<'a> {
    pub fn new(
        preferred_locale: &str,
        source: &'a crate::input::nodeset::NodeSetInput,
        types: &'a XsdTypeCatalog<'a>,
        type_info: &'a OwnedIndex<ModelNodeId, TypeInfo>,
        cache: &'a SchemaCache<'a>,
    ) -> Result<Self, CodeGenError> {
        Ok(Self {
            cache,
            preferred_locale: preferred_locale.to_owned(),
            empty_text: LocalizedText::default(),
            source,
            node_counter: 0,
            types,
            type_info,
        })
    }

    fn resolve_node_id(&self, node_id: &NodeId) -> Result<TokenStream, CodeGenError> {
        self.source.node_id(&node_id.0)?.render_scoped()
    }

    fn get_localized_text<'c: 'b, 'b>(&'c self, options: &'b [LocalizedText]) -> &'b LocalizedText {
        options
            .iter()
            .find(|f| f.locale.0 == self.preferred_locale)
            .or_else(|| options.first())
            .unwrap_or(&self.empty_text)
    }

    fn get_localized_text_opt<'c: 'b, 'b>(
        &'c self,
        options: &'b [LocalizedText],
    ) -> Option<&'b LocalizedText> {
        options
            .iter()
            .find(|f| f.locale.0 == self.preferred_locale)
            .or_else(|| options.first())
    }

    fn data_type_source(&self, id: &ModelNodeId) -> Result<&'a NodeSetInput, CodeGenError> {
        if id.namespace.as_str() == self.source.uri() {
            Ok(self.source)
        } else {
            self.cache.nodeset_by_namespace(id.namespace.as_str())
        }
    }

    fn definition_is_enum(
        &self,
        original: &ModelNodeId,
        option_set: bool,
    ) -> Result<bool, CodeGenError> {
        let mut current = original.clone();
        let mut visited = OwnedIndex::new(self.source.namespaces.context.clone());
        loop {
            self.source.namespaces.context.check()?;
            if visited.try_insert(current.clone(), ())?.is_some() {
                return Err(CodeGenError::other("DataTypeDefinition inheritance cycle"));
            }
            if current.namespace.is_standard() {
                match current.value {
                    NodeIdVariant::Numeric(29) => return Ok(true),
                    NodeIdVariant::Numeric(12755) if &current != original => return Ok(true),
                    NodeIdVariant::Numeric(22 | 12755 | 12756) => return Ok(false),
                    NodeIdVariant::Numeric(3 | 5 | 7 | 9) if option_set => return Ok(true),
                    NodeIdVariant::Numeric(3 | 5 | 7 | 9) => {
                        return Err(CodeGenError::other(
                            "UInteger DataTypeDefinition must declare IsOptionSet",
                        ))
                    }
                    _ => {}
                }
            }
            let source = self.data_type_source(&current)?;
            let parent = source.get_parent_type_ids()?.get(&current).ok_or_else(|| {
                CodeGenError::other(format!("Missing DataTypeDefinition parent for {current}"))
            })?;
            current = parent.clone();
        }
    }

    fn render_data_type_definition(
        &self,
        definition: &DataTypeDefinition,
        node_id: &NodeId,
    ) -> Result<TokenStream, CodeGenError> {
        let original = self.source.node_id(&node_id.0)?;
        let is_enum = self.definition_is_enum(&original, definition.is_option_set)?;
        if is_enum && definition.is_union {
            return Err(CodeGenError::other(
                "Enumeration or OptionSet cannot be a Union",
            ));
        }
        let mut fields = Vec::new();
        let mut visited = OwnedIndex::new(self.source.namespaces.context.clone());
        let mut names = OwnedIndex::new(self.source.namespaces.context.clone());
        let mut any_optional = false;
        let mut any_subtyped = false;
        let mut current = original.clone();
        loop {
            self.source.namespaces.context.check()?;
            if visited.try_insert(current.clone(), ())?.is_some() {
                return Err(CodeGenError::other(
                    "DataTypeDefinition inherited fields contain a cycle",
                ));
            }
            if current != original
                && current.namespace.is_standard()
                && (matches!(current.value, NodeIdVariant::Numeric(22 | 12756))
                    || is_enum
                        && matches!(
                            current.value,
                            NodeIdVariant::Numeric(3 | 5 | 7 | 9 | 29 | 12755)
                        ))
            {
                break;
            }
            let source = self.data_type_source(&current)?;
            let info = source.get_type_info()?.get(&current).ok_or_else(|| {
                CodeGenError::other(format!("Missing inherited DataType {current}"))
            })?;
            if let Some(def) = &info.definition {
                for field in def.fields.iter().rev() {
                    if field.name.is_empty()
                        || field.name.chars().count() > 512
                        || field.name.chars().any(char::is_control)
                    {
                        return Err(CodeGenError::other("Invalid DataTypeDefinition field name"));
                    }
                    if names.try_insert(field.name.as_str(), ())?.is_some() {
                        return Err(CodeGenError::other(
                            "Duplicate inherited DataTypeDefinition field name",
                        ));
                    }
                    let name = literal::text(&field.name);
                    let description = self.get_localized_text(&field.descriptions);
                    let description = literal::localized(&description.locale.0, &description.text);
                    let rendered = if is_enum {
                        if field.is_optional || field.allow_sub_types {
                            return Err(CodeGenError::other(
                                "Enumeration or OptionSet field cannot be optional or subtyped",
                            ));
                        }
                        let value = field.value;
                        let display = self.get_localized_text(&field.display_names);
                        let display = literal::localized(&display.locale.0, &display.text);
                        quote! {opcua_types::EnumField {value: #value, display_name: #display, description: #description, name: #name}}
                    } else {
                        let data_type = source.node_id(&field.data_type.0)?.render_scoped()?;
                        let value_rank = field.value_rank.0;
                        if value_rank != -1 && value_rank < 1 {
                            return Err(CodeGenError::other(
                                "StructureField ValueRank must be scalar or fixed positive rank",
                            ));
                        }
                        let parsed = self.parse_array_dimensions(&field.array_dimensions)?;
                        let dimensions = match parsed {
                            Some(values) => {
                                if value_rank < 1
                                    || usize::try_from(value_rank).ok() != Some(values.len())
                                {
                                    return Err(CodeGenError::other("StructureField ArrayDimensions length differs from ValueRank"));
                                }
                                let values = values
                                    .iter()
                                    .map(|value| quote! {#value})
                                    .collect::<Vec<_>>();
                                let values = literal::vector(&values);
                                quote! {Some(#values)}
                            }
                            None if value_rank > 0 => {
                                let count = usize::try_from(value_rank).map_err(|_| {
                                    CodeGenError::other("StructureField rank overflows platform")
                                })?;
                                quote! {Some({let mut dimensions=__scope.vector::<u32>(#count)?;dimensions.resize(#count,0u32);dimensions})}
                            }
                            None => quote! {None},
                        };
                        let max_string_length =
                            u32::try_from(field.max_string_length).map_err(|_| {
                                CodeGenError::other("Structure MaxStringLength exceeds UInt32")
                            })?;
                        any_optional |= field.is_optional;
                        any_subtyped |= field.allow_sub_types;
                        let optional = field.is_optional || field.allow_sub_types;
                        quote! {opcua_types::StructureField {name: #name, description: #description,
                        data_type: #data_type, value_rank: #value_rank, array_dimensions: #dimensions,
                        max_string_length: #max_string_length, is_optional: #optional}}
                    };
                    fields.push(rendered);
                }
            }
            if current.namespace.is_standard()
                && (matches!(current.value, NodeIdVariant::Numeric(22 | 12756))
                    || is_enum
                        && matches!(
                            current.value,
                            NodeIdVariant::Numeric(3 | 5 | 7 | 9 | 29 | 12755)
                        ))
            {
                break;
            }
            let parent = source.get_parent_type_ids()?.get(&current).ok_or_else(|| {
                CodeGenError::other(format!("Missing inherited DataType parent {current}"))
            })?;
            current = parent.clone();
        }
        fields.reverse();
        let fields = literal::vector(&fields);
        if is_enum {
            return Ok(quote! {opcua_types::EnumDefinition {fields: Some(#fields)}});
        }
        let structure_type = match (definition.is_union, any_optional, any_subtyped) {
            (false, false, false) => quote! {Structure},
            (false, true, false) => quote! {StructureWithOptionalFields},
            (true, false, false) => quote! {Union},
            (false, false, true) => quote! {StructureWithSubtypedValues},
            (true, false, true) => quote! {UnionWithSubtypedValues},
            _ => {
                return Err(CodeGenError::other(
                    "Invalid Union/IsOptional/AllowSubTypes combination",
                ))
            }
        };
        let info = self
            .type_info
            .get(&original)
            .ok_or_else(|| CodeGenError::other("Missing original DataType metadata"))?;
        let encoding = if info.is_abstract {
            quote! {opcua_types::NodeId::null()}
        } else {
            match &info.encoding_ids.binary {
                Some(id) => id.render_scoped()?,
                None => quote! {opcua_types::NodeId::null()},
            }
        };
        let parent = self
            .source
            .get_parent_type_ids()?
            .get(&original)
            .ok_or_else(|| {
                CodeGenError::other("StructureDefinition requires its direct supertype")
            })?;
        let parent = parent.render_scoped()?;
        Ok(
            quote! {opcua_types::StructureDefinition {fields: Some(#fields), default_encoding_id: #encoding,
            base_data_type: #parent, structure_type: opcua_types::StructureType::#structure_type}},
        )
    }

    fn parse_array_dimensions(
        &self,
        dims: &ArrayDimensions,
    ) -> Result<Option<Vec<u32>>, CodeGenError> {
        if dims.0.trim().is_empty() {
            return Ok(None);
        }

        let mut values = Vec::with_capacity(1);
        for it in dims.0.split(',') {
            values.push(it.trim().parse::<u32>().map_err(|_| {
                CodeGenError::other(format!("Invalid array dimensions: {}", dims.0))
            })?);
        }

        Ok(Some(values))
    }

    fn generate_base(&self, node: &UANodeBase, node_class: &str) -> Result<Expr, CodeGenError> {
        let display = self.get_localized_text(&node.display_names);
        let display = literal::owned(literal::localized(&display.locale.0, &display.text));
        let description = match self.get_localized_text_opt(&node.description) {
            None => quote! {None},
            Some(value) => {
                let value = literal::owned(literal::localized(&value.locale.0, &value.text));
                quote! {Some(#value)}
            }
        };
        let browse = literal::owned(
            self.source
                .namespaces
                .nodeset_name(&node.browse_name.0)?
                .render_scoped()?,
        );
        let class: Expr = syn::parse_str(&format!("opcua_types::NodeClass::{node_class}"))?;
        let write = node.write_mask.0;
        let user = node.user_write_mask.0;
        let id = literal::owned(self.resolve_node_id(&node.node_id)?);
        Ok(
            parse_quote! {opcua_nodes::Base::new_full(#id,#class,#browse,#display,#description,Some(#write),Some(#user))?},
        )
    }

    fn generate_object(&self, node: &UAObject) -> Result<Expr, CodeGenError> {
        let base = self.generate_base(&node.base.base, "Object")?;
        let event_notifier = node.event_notifier.0;
        Ok(parse_quote! {
            opcua_nodes::Object::new(
                #base,
                opcua_nodes::EventNotifier::from_bits_truncate(#event_notifier),
            )
        })
    }

    fn generate_variable(&self, node: &UAVariable) -> Result<Expr, CodeGenError> {
        let base = self.generate_base(&node.base.base, "Variable")?;
        let data_type = literal::owned(self.resolve_node_id(&node.data_type)?);
        let historizing = node.historizing;
        let rank = node.value_rank.0;
        let value = render_value(node.value.as_ref(), self.types, &self.source.namespaces)?;
        let access = node.access_level.0;
        let user = node.user_access_level.0;
        let dimensions = match self.parse_array_dimensions(&node.array_dimensions)? {
            None => quote! {None},
            Some(values) => {
                let values = values
                    .iter()
                    .map(|value| quote! {#value})
                    .collect::<Vec<_>>();
                let value = literal::owned(literal::vector(&values));
                quote! {Some(#value)}
            }
        };
        let sampling = node.minimum_sampling_interval.0.render()?;
        Ok(
            parse_quote! {opcua_nodes::Variable::new(#base, opcua_nodes::variable::VariableSpecification {
                data_type: #data_type, historizing: #historizing, value_rank: #rank, value: #value,
                access_level: opcua_nodes::AccessLevel::from_bits_truncate(#access), user_access_level: opcua_nodes::AccessLevel::from_bits_truncate(#user),
                array_dimensions: #dimensions, minimum_sampling_interval: Some(#sampling),
            })},
        )
    }

    fn generate_method(&self, node: &UAMethod) -> Result<Expr, CodeGenError> {
        let base = self.generate_base(&node.base.base, "Method")?;
        let executable = node.executable;
        let user_executable = node.user_executable;

        Ok(parse_quote! {
            opcua_nodes::Method::new(
                #base,
                #executable,
                #user_executable,
            )
        })
    }

    fn generate_view(&self, node: &UAView) -> Result<Expr, CodeGenError> {
        let base = self.generate_base(&node.base.base, "View")?;
        let event_notifier = node.event_notifier.0;
        let contains_no_loops = node.contains_no_loops;

        Ok(parse_quote! {
            opcua_nodes::View::new(
                #base,
                opcua_nodes::EventNotifier::from_bits_truncate(#event_notifier),
                #contains_no_loops,
            )
        })
    }

    fn generate_object_type(&self, node: &UAObjectType) -> Result<Expr, CodeGenError> {
        let base = self.generate_base(&node.base.base, "ObjectType")?;
        let is_abstract = node.base.is_abstract;

        Ok(parse_quote! {
            opcua_nodes::ObjectType::new(
                #base,
                #is_abstract,
            )
        })
    }

    fn generate_variable_type(&self, node: &UAVariableType) -> Result<Expr, CodeGenError> {
        let base = self.generate_base(&node.base.base, "VariableType")?;
        let data_type = literal::owned(self.resolve_node_id(&node.data_type)?);
        let abstract_type = node.base.is_abstract;
        let rank = node.value_rank.0;
        let value = match node.value.as_ref() {
            None => quote! {None},
            Some(value) => {
                let value = render_value(Some(value), self.types, &self.source.namespaces)?;
                quote! {Some(#value)}
            }
        };
        let dimensions = match self.parse_array_dimensions(&node.array_dimensions)? {
            None => quote! {None},
            Some(values) => {
                let values = values
                    .iter()
                    .map(|value| quote! {#value})
                    .collect::<Vec<_>>();
                let value = literal::owned(literal::vector(&values));
                quote! {Some(#value)}
            }
        };
        Ok(
            parse_quote! {opcua_nodes::VariableType::new(#base,#data_type,#abstract_type,#rank,#value,#dimensions)},
        )
    }

    fn generate_data_type(&self, node: &UADataType) -> Result<Expr, CodeGenError> {
        let base = self.generate_base(&node.base.base, "DataType")?;
        let abstract_type = node.base.is_abstract;
        let definition = match &node.definition {
            None => quote! {None},
            Some(definition) => {
                let value =
                    self.render_data_type_definition(definition, &node.base.base.node_id)?;
                quote! {Some(opcua_types::DataTypeDefinition::try_from(opcua_types::extension_object::ExtensionObject::build(
                opcua_types::admission::DecodeScope::new(ns_map.namespaces().allocation_budget()), |__scope| Ok(#value))?)
                .map_err(|status|opcua_types::Error::new(status,"Generated definition has an invalid body type"))?)}
            }
        };
        Ok(parse_quote! {opcua_nodes::DataType::new(#base,#abstract_type,#definition)})
    }

    fn generate_reference_type(&self, node: &UAReferenceType) -> Result<Expr, CodeGenError> {
        let base = self.generate_base(&node.base.base, "ReferenceType")?;
        let symmetric = node.symmetric;
        let is_abstract = node.base.is_abstract;
        let inverse_name = match self.get_localized_text_opt(&node.inverse_names) {
            None => quote! {None},
            Some(value) => {
                let value = literal::owned(literal::localized(&value.locale.0, &value.text));
                quote! {Some(#value)}
            }
        };

        Ok(parse_quote! {
            opcua_nodes::ReferenceType::new(
                #base,
                #symmetric,
                #is_abstract,
                #inverse_name,
            )
        })
    }

    fn generate_reference(&self, reference: &Reference) -> Result<Expr, CodeGenError> {
        let target_id = literal::owned(self.resolve_node_id(&reference.node_id)?);
        let type_id = literal::owned(self.resolve_node_id(&reference.reference_type)?);
        let is_forward = reference.is_forward;

        Ok(parse_quote! {
            opcua_nodes::import::ImportedReference {
                target_id: #target_id,
                type_id: #type_id,
                is_forward: #is_forward,
            }
        })
    }

    fn generate_references(&self, node: &UANodeBase) -> Result<Vec<Expr>, CodeGenError> {
        node.references
            .iter()
            .flat_map(|f| f.references.iter())
            .map(|r| self.generate_reference(r))
            .collect()
    }

    pub fn generate_item(&mut self, node: &UANode) -> Result<NodeGenMethod, CodeGenError> {
        let name = match node {
            UANode::Object(_) => "object",
            UANode::Variable(_) => "variable",
            UANode::Method(_) => "method",
            UANode::View(_) => "view",
            UANode::ObjectType(_) => "object_type",
            UANode::VariableType(_) => "variable_type",
            UANode::DataType(_) => "data_type",
            UANode::ReferenceType(_) => "reference_type",
        };
        let func_name_str = format!("make_{}_{}", name, self.node_counter);
        let func_name: Ident = parse_str(&func_name_str)?;
        self.node_counter += 1;

        let references = self.generate_references(node.base()).map_err(|e| {
            e.with_context(format!(
                "generating references for node {}",
                node.base().node_id.0
            ))
        })?;
        let node = match &node {
            UANode::Object(n) => self.generate_object(n),
            UANode::Variable(n) => self.generate_variable(n),
            UANode::Method(n) => self.generate_method(n),
            UANode::View(n) => self.generate_view(n),
            UANode::ObjectType(n) => self.generate_object_type(n),
            UANode::VariableType(n) => self.generate_variable_type(n),
            UANode::DataType(n) => self.generate_data_type(n),
            UANode::ReferenceType(n) => self.generate_reference_type(n),
        }
        .map_err(|e| e.with_context(format!("generating node {}", node.base().node_id.0)))?;

        let count = references.len();
        let mutable = (count != 0).then(|| quote! {mut});
        let func: ItemFn = parse_quote! {
            fn #func_name(ns_map: &opcua_types::namespaces::mapper::NodeSetNamespaceMapper<'_>) -> opcua_types::EncodingResult<opcua_nodes::import::ImportedItem> {
                let node=opcua_nodes::NodeType::try_from(#node?)?;
                let scope=opcua_types::admission::DecodeScope::new(ns_map.namespaces().allocation_budget());
                let #mutable references=scope.vector::<opcua_nodes::import::ImportedReference>(#count)?;
                #(references.push(#references);)*
                Ok(opcua_nodes::import::ImportedItem {node,references:scope.finish(references)})
            }
        };

        Ok(NodeGenMethod {
            func,
            name: func_name_str,
        })
    }
}
