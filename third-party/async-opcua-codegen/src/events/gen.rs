use std::{alloc::Layout, collections::HashMap};

use convert_case::Case;
use convert_case::Casing;
use proc_macro2::TokenStream;
use quote::quote;
use syn::parse_quote;
use syn::ItemStruct;
use syn::Path;

use crate::error::CodeGenError;
use crate::events::collector::CollectedField;
use crate::nodeset::XsdTypeCatalog;
use crate::utils::identifier::{Identifier, NameRole};
use crate::utils::node_id::{ModelNodeId, NodeIdVariant};
use crate::utils::owned_index::OwnedIndex;
use crate::utils::qualified_name::ModelQualifiedName;

use crate::events::collector::CollectedType;
use crate::events::collector::FieldKind;
use crate::events::collector::TypeKind;

/// Code generator for event types. This will generate structs for each event type
/// in the nodeset.
pub struct EventGenerator<'a> {
    types: OwnedIndex<ModelNodeId, CollectedType<'a>>,
    type_mappings: HashMap<String, String>,
    nodeset_index: usize,
    data_types: &'a XsdTypeCatalog<'a>,
}

/// One admitted vector slot borrows its complete source field and retains one checked symbol.
struct FieldProjection<'source, 'view> {
    name: &'view ModelQualifiedName<'source>,
    field: &'view CollectedField<'source>,
    ident: syn::Ident,
}
pub struct EventItem {
    pub def: ItemStruct,
    pub name: String,
}

impl<'a> EventGenerator<'a> {
    pub fn new(
        types: OwnedIndex<ModelNodeId, CollectedType<'a>>,
        data_types: &'a XsdTypeCatalog<'a>,
        type_mappings: HashMap<String, String>,
        nodeset_index: usize,
    ) -> Self {
        Self {
            types,
            type_mappings,
            nodeset_index,
            data_types,
        }
    }

    pub fn render(&self) -> Result<Vec<EventItem>, CodeGenError> {
        let mut collected = OwnedIndex::new(self.types.context().clone());
        for (ty, _) in self.types.iter().filter(|t| {
            matches!(t.1.kind, TypeKind::Event) && t.1.nodeset_index == self.nodeset_index
        }) {
            self.add_type_to_render(ty, &mut collected)?;
        }

        let mut items = Vec::new();
        for (k, v) in collected.iter() {
            items.push(self.render_type(v, k)?);
        }

        Ok(items)
    }

    /// Check if a type is "simple", meaning it has no fields and its parent (if any) is also simple.
    /// Simple types do not need to be rendered, as they can be represented by their parent type.
    fn is_simple<'b>(&'b self, mut ty: &'b ModelNodeId) -> Result<bool, CodeGenError> {
        let mut simple = true;
        for _ in 0..=self.types.len() {
            if ty.is_standard_numeric(2041) {
                return Ok(false);
            }
            let typ = self
                .types
                .get(ty)
                .ok_or_else(|| CodeGenError::other("event type reference is missing"))?;
            if matches!(typ.kind, TypeKind::Event) || !typ.fields.is_empty() {
                simple = false;
            }
            match typ.parent.as_ref() {
                Some(parent) => ty = parent,
                None => return Ok(simple),
            }
        }
        Err(CodeGenError::other("event inheritance cycle"))
    }

    fn add_type_to_render<'view>(
        &'view self,
        ty: &ModelNodeId,
        collected: &mut OwnedIndex<ModelNodeId, &'view CollectedType<'a>>,
    ) -> Result<(), CodeGenError> {
        let mut pending = vec![ty.clone()];
        while let Some(ty) = pending.pop() {
            if collected.contains_key(&ty) || ty.is_standard_numeric(2041) || self.is_simple(&ty)? {
                continue;
            }
            let typ = self
                .types
                .get(&ty)
                .ok_or_else(|| CodeGenError::other("event type reference is missing"))?;
            if typ.nodeset_index != self.nodeset_index {
                continue;
            }
            collected.try_insert(ty, typ)?;
            for (_, field) in typ.fields.iter() {
                match &field.type_id {
                    FieldKind::Object(reference) | FieldKind::Variable(reference) => {
                        pending.push(reference.clone())
                    }
                    FieldKind::Method => {}
                }
            }
            if let Some(parent) = &typ.parent {
                pending.push(parent.clone());
            }
        }
        Ok(())
    }

    fn render_type(
        &self,
        ty: &CollectedType<'a>,
        id: &ModelNodeId,
    ) -> Result<EventItem, CodeGenError> {
        match &ty.kind {
            TypeKind::Event => self.render_event(ty, id),
            // We need to render object types and variable types as event fields, since events can contain
            // nested structures.
            TypeKind::Object => self.render_object_type(ty),
            TypeKind::Variable => self.render_variable_type(ty),
            r => Err(CodeGenError::other(format!(
                "Got unexpected type kind to render: {r:?}"
            ))),
        }
        .map_err(|e| e.with_context(format!("rendering type {}", ty.name)))
    }

    fn get_type_path(&self, data_type: &CollectedType<'a>) -> Result<Path, CodeGenError> {
        let name = data_type.name;
        let Identifier { ident, renamed: _ } = Identifier::from_schema(name, NameRole::Item)?;
        let namespace = data_type.xml_schema_uri.ok_or_else(|| {
            CodeGenError::other("data type model requires explicit XmlSchemaUri authority")
        })?;
        let typ = self
            .data_types
            .event_owner(opcua_xml::name::XmlName {
                namespace: Some(namespace),
                local: name,
            })
            .ok_or_else(|| {
                CodeGenError::other("qualified event data type has no configured XML schema owner")
            })?;
        let path = typ.path.as_ref();
        Ok(parse_quote! { #path::#ident })
    }

    fn get_data_type(&self, data_type_id: &ModelNodeId) -> Result<TokenStream, CodeGenError> {
        let Some(data_type) = self.types.get(data_type_id) else {
            return Err(CodeGenError::other(format!(
                "Data type {data_type_id} not found for variable"
            )));
        };
        // Standard built-ins have native representations even when XSD declares only an element.
        // Exact namespace-zero numeric identity prevents a foreign same-name type from matching.
        if data_type_id.namespace.is_standard() {
            let builtin = match &data_type_id.value {
                NodeIdVariant::Numeric(1) => Some(quote! { bool }),
                NodeIdVariant::Numeric(2) => Some(quote! { i8 }),
                NodeIdVariant::Numeric(3) => Some(quote! { u8 }),
                NodeIdVariant::Numeric(4) => Some(quote! { i16 }),
                NodeIdVariant::Numeric(5) => Some(quote! { u16 }),
                NodeIdVariant::Numeric(6) => Some(quote! { i32 }),
                NodeIdVariant::Numeric(7) => Some(quote! { u32 }),
                NodeIdVariant::Numeric(8) => Some(quote! { i64 }),
                NodeIdVariant::Numeric(9) => Some(quote! { u64 }),
                NodeIdVariant::Numeric(10) => Some(quote! { f32 }),
                NodeIdVariant::Numeric(11) => Some(quote! { f64 }),
                NodeIdVariant::Numeric(12) => Some(quote! { ::opcua_types::UAString }),
                NodeIdVariant::Numeric(13) => Some(quote! { ::opcua_types::DateTime }),
                NodeIdVariant::Numeric(14) => Some(quote! { ::opcua_types::Guid }),
                NodeIdVariant::Numeric(15) => Some(quote! { ::opcua_types::ByteString }),
                NodeIdVariant::Numeric(16) => Some(quote! { ::opcua_types::XmlElement }),
                NodeIdVariant::Numeric(17) => Some(quote! { ::opcua_types::NodeId }),
                NodeIdVariant::Numeric(18) => Some(quote! { ::opcua_types::ExpandedNodeId }),
                NodeIdVariant::Numeric(19) => Some(quote! { ::opcua_types::StatusCode }),
                NodeIdVariant::Numeric(20) => Some(quote! { ::opcua_types::QualifiedName }),
                NodeIdVariant::Numeric(21) => Some(quote! { ::opcua_types::LocalizedText }),
                NodeIdVariant::Numeric(22) => {
                    Some(quote! { ::opcua_types::extension_object::ExtensionObject })
                }
                NodeIdVariant::Numeric(23) => Some(quote! { ::opcua_types::DataValue }),
                NodeIdVariant::Numeric(24) => Some(quote! { ::opcua_types::Variant }),
                NodeIdVariant::Numeric(25) => Some(quote! { ::opcua_types::DiagnosticInfo }),
                // NumericRange is a wire String alias; semantic parsing belongs to its consumer.
                NodeIdVariant::Numeric(291) => Some(quote! { ::opcua_types::UAString }),
                _ => None,
            };
            if let Some(builtin) = builtin {
                return Ok(builtin);
            }
        }
        if data_type.is_abstract {
            Ok(quote! {
                ::opcua_types::extension_object::ExtensionObject
            })
        } else if data_type_id.is_standard_numeric(24) {
            Ok(quote! {
                ::opcua_types::Variant
            })
        } else if let Some(mapped) = self
            .type_mappings
            .get(data_type.name)
            .filter(|_| data_type_id.namespace.is_standard())
        {
            if mapped == "UAString" {
                Ok(quote! {
                    ::opcua_types::UAString
                })
            } else {
                let ident: syn::Type = syn::parse_str(mapped)?;
                Ok(quote! {
                    #ident
                })
            }
        } else {
            let path = self.get_type_path(data_type)?;
            Ok(quote! {
                #path
            })
        }
    }

    fn render_fields(
        &self,
        ty: &CollectedType<'a>,
        fields: &mut TokenStream,
    ) -> Result<(), CodeGenError> {
        let context = ty.fields.context();
        context.check()?;
        let count = ty.fields.len();
        let bytes = Layout::array::<FieldProjection<'a, '_>>(count)
            .map_err(|_| CodeGenError::other("event projection backing layout"))?
            .size();
        // Declared before the vector: this charge retires only after its actual backing.
        let _backing = context
            .budget
            .reserve(bytes)
            .ok_or_else(|| CodeGenError::new(crate::error::CodeGenErrorKind::Quota))?;
        let mut item_fields = Vec::new();
        item_fields
            .try_reserve_exact(count)
            .map_err(|_| CodeGenError::new(crate::error::CodeGenErrorKind::Quota))?;
        if item_fields.capacity() != count {
            return Err(CodeGenError::other(
                "event projection capacity differs from pinned admission",
            ));
        }
        let mut counts = OwnedIndex::new(context.clone());
        for (name, field) in ty.fields.iter() {
            let candidate = if field.placeholder {
                format!(
                    "{}s",
                    field
                        .name
                        .trim_start_matches('<')
                        .trim_end_matches('>')
                        .to_case(Case::Snake)
                )
            } else {
                field.name.to_case(Case::Snake)
            };
            let ident = Identifier::from_schema(&candidate, NameRole::Member)?.ident;
            *counts.get_or_insert_with(ident.clone(), || 0usize)? += 1;
            item_fields.push(FieldProjection { name, field, ident });
        }
        item_fields.sort_unstable_by(|a, b| {
            a.name
                .namespace
                .as_str()
                .cmp(b.name.namespace.as_str())
                .then(a.name.name.cmp(b.name.name))
        });
        let mut generated_names = OwnedIndex::new(context.clone());
        for projection in item_fields.iter() {
            let field = projection.field;
            let reserved = ["base", "node_id", "value", "own_namespace_index"]
                .iter()
                .any(|name| projection.ident == *name);
            let collision = counts.get(&projection.ident).copied().unwrap_or_default() > 1;
            let name = if collision || reserved {
                Identifier::from_qualified_member(
                    projection.name.namespace.as_str(),
                    projection.name.name,
                )?
                .ident
            } else {
                projection.ident.clone()
            };
            if generated_names.try_insert(name.clone(), ())?.is_some() {
                return Err(CodeGenError::other(
                    "qualified event member identifier collision",
                ));
            }
            let key = field.name;
            let typ = match &field.type_id {
                FieldKind::Object(v) => {
                    let typ = self.types.get(v).ok_or_else(|| {
                        CodeGenError::other("event field or parent reference is missing")
                    })?;
                    let typ_ident = Identifier::from_schema(typ.name, NameRole::Item)?.ident;
                    syn::parse_str(&format!("{}{}", typ.import_path, typ_ident))?
                }
                FieldKind::Variable(v) => {
                    let typ = self.types.get(v).ok_or_else(|| {
                        CodeGenError::other("event field or parent reference is missing")
                    })?;
                    if self.is_simple(v)? {
                        let data_type_id = field.data_type_id.as_ref().ok_or_else(|| {
                            CodeGenError::other(format!("Missing valid data type for variable {v}"))
                        })?;

                        self.get_data_type(data_type_id)?
                    } else {
                        let typ_ident = Identifier::from_schema(typ.name, NameRole::Item)?.ident;
                        syn::parse_str(&format!("{}{}", typ.import_path, typ_ident))?
                    }
                }
                FieldKind::Method => {
                    quote! {
                        ::opcua_nodes::events::event::MethodEventField
                    }
                }
            };

            let field_uri = field.namespace.as_str();
            fields.extend(quote! {#[opcua(rename=#key,namespace=#field_uri)]});
            if field.placeholder {
                fields.extend(quote! {
                    #[opcua(placeholder)]
                    pub #name: ::opcua_types::PlaceholderEventField<#typ>,
                });
            } else {
                fields.extend(quote! {
                    pub #name: #typ,
                });
            }
        }

        Ok(())
    }

    fn render_object_type(&self, ty: &CollectedType<'a>) -> Result<EventItem, CodeGenError> {
        let mut fields = quote! {};
        if let Some(parent) = &ty.parent {
            if !self.is_simple(parent)? {
                let parent_typ = self.types.get(parent).ok_or_else(|| {
                    CodeGenError::other("event field or parent reference is missing")
                })?;
                let parent_ident = Identifier::from_schema(parent_typ.name, NameRole::Item)?.ident;
                let parent_path: Path =
                    syn::parse_str(&format!("{}{}", parent_typ.import_path, parent_ident))?;

                fields.extend(quote! {
                    pub base: #parent_path,
                });
            }
        }

        fields.extend(quote! {
            pub node_id: ::opcua_types::NodeId,
        });
        self.render_fields(ty, &mut fields)?;

        let ident = Identifier::from_schema(ty.name, NameRole::Item)?.ident;

        Ok(EventItem {
            def: parse_quote! {
                #[derive(Debug, ::opcua_macros::EventField, Default)]
                pub struct #ident {
                    #fields
                }
            },
            name: ty.name.to_owned(),
        })
    }

    fn render_variable_type(&self, ty: &CollectedType<'a>) -> Result<EventItem, CodeGenError> {
        let mut fields = quote! {};
        let mut value_in_parent = false;
        if let Some(parent) = &ty.parent {
            if !self.is_simple(parent)? {
                let parent_typ = self.types.get(parent).ok_or_else(|| {
                    CodeGenError::other("event field or parent reference is missing")
                })?;
                let parent_ident = Identifier::from_schema(parent_typ.name, NameRole::Item)?.ident;
                let parent_path: Path =
                    syn::parse_str(&format!("{}{}", parent_typ.import_path, parent_ident))?;
                fields.extend(quote! {
                    pub base: #parent_path,
                });
                value_in_parent = true;
            }
        }
        fields.extend(quote! {
            pub node_id: ::opcua_types::NodeId,
        });

        let ident = Identifier::from_schema(ty.name, NameRole::Item)?.ident;

        if !value_in_parent {
            let data_type_id = ty.data_type_id.as_ref().ok_or_else(|| {
                CodeGenError::other(format!(
                    "Missing valid data type for variable type {}",
                    ty.name
                ))
            })?;
            let data_type_ident = self.get_data_type(data_type_id)?;

            fields.extend(quote! {
                pub value: #data_type_ident,
            })
        }

        self.render_fields(ty, &mut fields)?;

        Ok(EventItem {
            def: parse_quote! {
                #[derive(Debug, ::opcua_macros::EventField, Default)]
                pub struct #ident {
                    #fields
                }
            },
            name: ty.name.to_owned(),
        })
    }

    fn render_event(
        &self,
        ty: &CollectedType<'a>,
        id: &ModelNodeId,
    ) -> Result<EventItem, CodeGenError> {
        let mut fields = quote! {};
        // Events always have a parent.
        let parent = ty
            .parent
            .as_ref()
            .ok_or_else(|| CodeGenError::other("event type has no parent"))?;
        if parent.is_standard_numeric(2041) {
            fields.extend(quote! {
                pub base: ::opcua_nodes::events::event::BaseEventType,
            });
        } else {
            let parent_typ = self
                .types
                .get(parent)
                .ok_or_else(|| CodeGenError::other("event field or parent reference is missing"))?;
            let parent_ident = Identifier::from_schema(parent_typ.name, NameRole::Item)?.ident;
            let parent_path: Path =
                syn::parse_str(&format!("{}{}", parent_typ.import_path, parent_ident))?;
            fields.extend(quote! {
                pub base: #parent_path,
            });
        }

        let identifier = id.value.to_string();
        let opcua_attr = if !id.namespace.is_standard() {
            let namespace_uri = id.namespace.as_str();

            quote! {#[opcua(identifier=#identifier,namespace=#namespace_uri)]}
        } else {
            quote! {#[opcua(identifier=#identifier)]}
        };
        self.render_fields(ty, &mut fields)?;

        let ident = Identifier::from_schema(ty.name, NameRole::Item)?.ident;

        Ok(EventItem {
            def: parse_quote! {
                #[derive(Debug, ::opcua_macros::Event)]
                #opcua_attr
                pub struct #ident {
                    #fields
                }
            },
            name: ty.name.to_owned(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::EventGenerator;
    use crate::{
        events::collector::{CollectedType, TypeKind},
        test_support,
        utils::{node_id::ModelNodeId, owned_index::OwnedIndex},
    };
    use std::collections::HashMap;
    fn object(
        name: &'static str,
        parent: Option<ModelNodeId>,
        kind: TypeKind,
        context: crate::input::context::GenerationContext,
    ) -> CollectedType<'static> {
        CollectedType {
            parent,
            name,
            xml_schema_uri: None,
            data_type_id: None,
            fields: OwnedIndex::new(context),
            kind,
            nodeset_index: 0,
            import_path: "",
            is_abstract: false,
        }
    }
    #[test]
    fn standard_event_builtin_ids_resolve_without_named_xsd_type_declarations(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let data = crate::nodeset::XsdTypeCatalog::default();
        let mut types = OwnedIndex::new(test_support::context()?);
        let cases = [
            (1u32, "Boolean", "bool"),
            (2u32, "SByte", "i8"),
            (3u32, "Byte", "u8"),
            (4u32, "Int16", "i16"),
            (5u32, "UInt16", "u16"),
            (6u32, "Int32", "i32"),
            (7u32, "UInt32", "u32"),
            (8u32, "Int64", "i64"),
            (9u32, "UInt64", "u64"),
            (10u32, "Float", "f32"),
            (11u32, "Double", "f64"),
            (12u32, "String", "::opcua_types::UAString"),
            (13u32, "DateTime", "::opcua_types::DateTime"),
            (14u32, "Guid", "::opcua_types::Guid"),
            (15u32, "ByteString", "::opcua_types::ByteString"),
            (16u32, "XmlElement", "::opcua_types::XmlElement"),
            (17u32, "NodeId", "::opcua_types::NodeId"),
            (18u32, "ExpandedNodeId", "::opcua_types::ExpandedNodeId"),
            (19u32, "StatusCode", "::opcua_types::StatusCode"),
            (20u32, "QualifiedName", "::opcua_types::QualifiedName"),
            (21u32, "LocalizedText", "::opcua_types::LocalizedText"),
            (
                22u32,
                "Structure",
                "::opcua_types::extension_object::ExtensionObject",
            ),
            (23u32, "DataValue", "::opcua_types::DataValue"),
            (24u32, "BaseDataType", "::opcua_types::Variant"),
            (25u32, "DiagnosticInfo", "::opcua_types::DiagnosticInfo"),
            (291u32, "NumericRange", "::opcua_types::UAString"),
        ];
        for (id, name, _) in cases {
            let mut value = object(name, None, TypeKind::Data, types.context().clone());
            value.is_abstract = matches!(id, 22 | 24);
            types.try_insert(ModelNodeId::standard_numeric(id), value)?;
        }
        let generator = EventGenerator::new(types, &data, HashMap::new(), 0);
        for (id, _, expected) in cases {
            let actual = generator.get_data_type(&ModelNodeId::standard_numeric(id))?;
            let expected: proc_macro2::TokenStream = expected.parse()?;
            assert_eq!(actual.to_string(), expected.to_string(), "built-in id={id}");
        }
        Ok(())
    }

    #[test]
    fn event_builtin_projection_never_matches_a_foreign_or_unknown_same_name(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let data = crate::nodeset::XsdTypeCatalog::default();
        let mut types = OwnedIndex::new(test_support::context()?);
        let foreign = ModelNodeId {
            namespace: crate::input::namespaces::NamespaceUri::Shared(
                crate::utils::identity::IdentityValue::text("urn:foreign", types.context())?,
            ),
            value: crate::utils::node_id::NodeIdVariant::Numeric(15),
        };
        for id in [foreign.clone(), ModelNodeId::standard_numeric(99999)] {
            let mut value = object("ByteString", None, TypeKind::Data, types.context().clone());
            value.xml_schema_uri = Some("urn:foreign-schema");
            types.try_insert(id, value)?;
        }
        let generator = EventGenerator::new(types, &data, HashMap::new(), 0);
        for id in [foreign, ModelNodeId::standard_numeric(99999)] {
            assert!(generator.get_data_type(&id).is_err());
        }
        Ok(())
    }

    #[test]
    fn missing_or_cyclic_event_parentage_is_an_error_without_recursive_panic(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let data = crate::nodeset::XsdTypeCatalog::default();
        let generator = EventGenerator::new(
            OwnedIndex::new(test_support::context()?),
            &data,
            HashMap::new(),
            0,
        );
        assert!(generator
            .is_simple(&ModelNodeId::standard_numeric(999))
            .is_err());
        for kind in [TypeKind::Object, TypeKind::Event] {
            let a = ModelNodeId::standard_numeric(100);
            let b = ModelNodeId::standard_numeric(101);
            let mut types = OwnedIndex::new(test_support::context()?);
            types.try_insert(
                a.clone(),
                object("A", Some(b.clone()), kind, types.context().clone()),
            )?;
            types.try_insert(
                b,
                object("B", Some(a.clone()), kind, types.context().clone()),
            )?;
            let generator = EventGenerator::new(types, &data, HashMap::new(), 0);
            assert!(generator
                .is_simple(&a)
                .err()
                .ok_or("event cycle accepted")?
                .to_string()
                .contains("inheritance cycle"));
        }
        let a = ModelNodeId::standard_numeric(100);
        let mut types = OwnedIndex::new(test_support::context()?);
        types.try_insert(
            a.clone(),
            object(
                "A",
                Some(ModelNodeId::standard_numeric(2041)),
                TypeKind::Event,
                types.context().clone(),
            ),
        )?;
        assert!(!EventGenerator::new(types, &data, HashMap::new(), 0).is_simple(&a)?);
        Ok(())
    }
}
