use std::collections::HashMap;
use std::collections::HashSet;

use opcua_xml::schema::ua_node_set::DataTypeField;
use opcua_xml::schema::ua_node_set::LocalizedText;
use opcua_xml::schema::ua_node_set::UADataType;
use opcua_xml::schema::ua_node_set::UANode;

use crate::error::CodeGenError;
use crate::input::nodeset::NodeSetInput;
use crate::input::nodeset::TypeInfo;
use crate::input::SchemaCache;
use crate::utils::node_id::ModelNodeId;
use crate::utils::node_id::NodeIdVariant;
use crate::utils::owned_index::OwnedIndex;
use crate::BASE_NAMESPACE;
use convert_case::{Case, Casing};

use crate::types::loaders::types::EnumReprType;
use crate::types::loaders::types::EnumType;
use crate::types::loaders::types::EnumValue;
use crate::types::loaders::types::FieldType;
use crate::types::loaders::types::StructureField;
use crate::types::loaders::types::StructureFieldType;
use crate::types::loaders::types::StructuredType;
use crate::types::loaders::LoadedType;

/// Type loader for NodeSet2 files. This infers types from
/// TypeDefinitions in DataType nodes, and gets encoding IDs from the
/// structure of the nodeset.
pub struct NodeSetTypeLoader<'a> {
    ignored: HashSet<String>,
    native_type_mappings: HashMap<String, String>,
    input: &'a NodeSetInput,
    preferred_locale: String,
}

/// These are types that custom types are allowed to descend from.
/// If it's Enumeration, the type is an enum, if it's an integer type
/// it must be an option set, and if it's a structure, it must be a struct.
/// Any other type is not currently allowed, as it's not clear what that would even mean.
enum BuiltInTypeVariant {
    Enumeration,
    Byte,
    UInt16,
    UInt32,
    UInt64,
    Structure,
}

impl<'a> NodeSetTypeLoader<'a> {
    pub fn new(
        ignored: HashSet<String>,
        native_type_mappings: HashMap<String, String>,
        input: &'a NodeSetInput,
        preferred_locale: &str,
    ) -> Self {
        Self {
            ignored,
            native_type_mappings,
            input,
            preferred_locale: preferred_locale.to_owned(),
        }
    }

    /// Using preferred locale, get the text from a list of localized texts.
    fn get_from_localized_text(&self, options: &[LocalizedText]) -> Option<String> {
        options
            .iter()
            .find(|f| f.locale.0 == self.preferred_locale)
            .or_else(|| options.first())
            .map(|v| v.text.clone())
    }

    /// Convert a TypeInfo struct into a FieldType.
    fn field_type_for_info(info: TypeInfo) -> FieldType {
        if info.is_abstract {
            FieldType::Abstract(info.name)
        } else if info.name == "Structure" || info.name == "OptionSet" {
            FieldType::ExtensionObject(Some(info.encoding_ids))
        } else {
            FieldType::Normal {
                name: info.name,
                namespace: Some(info.namespace),
            }
        }
    }

    fn load_data_type(
        &self,
        node: &UADataType,
        cache: &SchemaCache<'_>,
    ) -> Result<Option<LoadedType>, CodeGenError> {
        if node.base.is_abstract {
            return Ok(None);
        }

        // Data types without definition are generally abstract or built-in.
        let Some(definition) = &node.definition else {
            return Ok(None);
        };

        // We use the SymbolicName of the node as the "data type name", but some don't define
        // a symbolic name, so we need to fall back on BrowseName. This has been correct thus far.
        let name = definition.symbolic_name.names.first().cloned().unwrap_or(
            self.input
                .namespaces
                .nodeset_name(&definition.name.0)?
                .name
                .to_owned(),
        );

        if self.ignored.contains(&name) {
            return Ok(None);
        }

        // Figure out which built-in type this descends from, which tells us what kind of rust type we
        // need to generate.
        let id = self.input.node_id(&node.base.base.node_id.0)?;
        let variant = Self::find_builtin_type_variant(&id, &id, self.input, cache)?;

        let fields = self.collect_fields(&id, cache)?;

        match variant {
            BuiltInTypeVariant::Byte
            | BuiltInTypeVariant::UInt16
            | BuiltInTypeVariant::UInt32
            | BuiltInTypeVariant::UInt64
            | BuiltInTypeVariant::Enumeration => {
                let ty = EnumType {
                    name,
                    values: fields
                        .iter()
                        .map(|f| EnumValue {
                            name: f.name.clone(),
                            value: if definition.is_option_set {
                                // In option sets, the value is the bit position.
                                1 << f.value
                            } else {
                                f.value
                            },
                            documentation: self.get_from_localized_text(&f.descriptions),
                        })
                        .collect(),
                    documentation: node.base.base.documentation.clone(),
                    typ: match variant {
                        BuiltInTypeVariant::Byte => EnumReprType::u8,
                        // This is weird, we may want to look into why we're using signed types here.
                        BuiltInTypeVariant::UInt16 => EnumReprType::i16,
                        BuiltInTypeVariant::UInt32 => EnumReprType::i32,
                        BuiltInTypeVariant::UInt64 => EnumReprType::i64,
                        BuiltInTypeVariant::Enumeration => EnumReprType::i32,
                        _ => unreachable!(),
                    },
                    size: match variant {
                        BuiltInTypeVariant::Byte => 1,
                        BuiltInTypeVariant::UInt16 => 2,
                        BuiltInTypeVariant::UInt32 => 4,
                        BuiltInTypeVariant::UInt64 => 8,
                        // Enums are integers.
                        BuiltInTypeVariant::Enumeration => 4,
                        _ => unreachable!(),
                    },
                    option: definition.is_option_set,
                    default_value: None,
                };
                Ok(Some(LoadedType::Enum(ty)))
            }
            BuiltInTypeVariant::Structure => {
                let type_info = self.resolve_type_info(&id, cache)?;
                let ty = StructuredType {
                    name,
                    id: Some(id),
                    fields: fields
                        .iter()
                        .map(|f| {
                            Ok::<StructureField, CodeGenError>(StructureField {
                                name: f.name.to_case(Case::Snake),
                                original_name: f
                                    .symbolic_name
                                    .as_ref()
                                    .and_then(|n| n.names.first())
                                    .unwrap_or(&f.name)
                                    .clone(),
                                typ: {
                                    let type_info = self.resolve_type_info(
                                        &self.input.node_id(&f.data_type.0)?,
                                        cache,
                                    )?;
                                    let ty = Self::field_type_for_info(type_info);
                                    if f.value_rank.0 > 0 {
                                        StructureFieldType::Array(ty)
                                    } else {
                                        StructureFieldType::Field(ty)
                                    }
                                },
                                documentation: self.get_from_localized_text(&f.descriptions),
                            })
                        })
                        .collect::<Result<Vec<_>, _>>()?,
                    hidden_fields: Vec::new(),
                    documentation: node.base.base.documentation.clone(),
                    // We inherit from structure, so this must be an extension object type,
                    // but if it doesn't have an encoding, just set the base type to None.
                    base_type: if type_info.has_encoding() {
                        Some(FieldType::ExtensionObject(Some(type_info.encoding_ids)))
                    } else {
                        None
                    },
                    is_union: definition.is_union,
                };
                Ok(Some(LoadedType::Struct(ty)))
            }
        }
    }

    fn collect_fields(
        &self,
        id: &ModelNodeId,
        cache: &SchemaCache<'_>,
    ) -> Result<Vec<DataTypeField>, CodeGenError> {
        let mut current = id;
        let mut visited = OwnedIndex::new(self.input.namespaces.context.clone());
        // Note that field order is significant.
        // We write the fields in reverse order, then reverse the vector at the end.
        let mut res = Vec::new();
        loop {
            if visited.try_insert(current.clone(), ())?.is_some() {
                return Err(CodeGenError::other("data type field inheritance cycle"));
            }
            // TODO: Special treatment for OptionSets. They are something really weird
            // that isn't used in the core namespace. They could probably be
            // represented with a neat generic type or something.
            // For now hard-code that option sets only contain their two fields.

            let info = self.resolve_type_info(current, cache)?;
            if current.namespace.is_standard() && current.value == NodeIdVariant::Numeric(12755) {
                return Ok(info.definition.map(|d| d.fields).unwrap_or_default());
            }

            if let Some(def) = info.definition {
                res.extend(def.fields.into_iter().rev());
            }
            let parent_source = cache.nodeset_by_namespace(current.namespace.as_str())?;
            if let Some(parent) = parent_source.get_parent_type_ids()?.get(current) {
                current = parent;
                if parent.namespace.is_standard()
                    && matches!(parent.value, NodeIdVariant::Numeric(n ) if n <= 22)
                {
                    break;
                }
            } else {
                break;
            }
        }

        res.reverse();
        Ok(res)
    }

    fn resolve_type_info(
        &self,
        id: &ModelNodeId,
        cache: &SchemaCache<'_>,
    ) -> Result<TypeInfo, CodeGenError> {
        let source = if id.namespace.as_str() == self.input.uri() {
            self.input
        } else {
            cache.nodeset_by_namespace(id.namespace.as_str())?
        };
        let r = source
            .get_type_info()?
            .get(id)
            .cloned()
            .ok_or_else(|| CodeGenError::other("referenced logical data type is missing"))?;
        if let Some(native) = self.native_type_mappings.get(&r.name) {
            Ok(TypeInfo {
                name: native.to_owned(),
                is_abstract: false,
                definition: None,
                encoding_ids: Default::default(),
                namespace: BASE_NAMESPACE.to_owned(),
            })
        } else {
            Ok(r)
        }
    }

    /// Recursively traverse the parent hierarchy to find out what built-in type
    /// this type descends from. We currently only support enumerations, option sets, and
    /// structures. Enumerations descend from Enumeration, option sets from
    /// one of the unsigned integer types, and structures from Structure.
    ///
    /// This is potentially quite complicated, because parent types will generally be
    /// in other namespaces, so we need to step through schemas we depend on.
    fn find_builtin_type_variant(
        orig: &ModelNodeId,
        id: &ModelNodeId,
        schema: &NodeSetInput,
        cache: &SchemaCache<'_>,
    ) -> Result<BuiltInTypeVariant, CodeGenError> {
        let mut current = id.clone();
        let mut visited = OwnedIndex::new(schema.namespaces.context.clone());
        loop {
            schema.namespaces.context.check()?;
            if visited.try_insert(current.clone(), ())?.is_some() {
                return Err(CodeGenError::other(
                    "cross-namespace data type inheritance cycle",
                ));
            }
            if current.namespace.is_standard() {
                match current.value {
                    NodeIdVariant::Numeric(3) => return Ok(BuiltInTypeVariant::Byte),
                    NodeIdVariant::Numeric(5) => return Ok(BuiltInTypeVariant::UInt16),
                    NodeIdVariant::Numeric(7) => return Ok(BuiltInTypeVariant::UInt32),
                    NodeIdVariant::Numeric(9) => return Ok(BuiltInTypeVariant::UInt64),
                    NodeIdVariant::Numeric(29) => return Ok(BuiltInTypeVariant::Enumeration),
                    NodeIdVariant::Numeric(22) => return Ok(BuiltInTypeVariant::Structure),
                    _ => {}
                }
            }
            let source = if current.namespace.as_str() == schema.uri() {
                schema
            } else {
                cache.nodeset_by_namespace(current.namespace.as_str())?
            };
            let parent = source.get_parent_type_ids()?.get(&current).ok_or_else(|| {
                CodeGenError::other(format!("missing logical parent of type {orig}"))
            })?;
            current = parent.clone();
        }
    }

    pub fn load_types(self, cache: &SchemaCache<'_>) -> Result<Vec<LoadedType>, CodeGenError> {
        let mut res = Vec::new();
        for node in &self.input.xml().nodes {
            let UANode::DataType(d) = node else {
                continue;
            };
            if let Some(r) = self.load_data_type(d, cache)? {
                res.push(r);
            }
        }
        Ok(res)
    }
}
