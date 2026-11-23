use base64::Engine;
use convert_case::Case;
use convert_case::Casing;
use opcua_xml::schema::opc_ua_types::ExtensionObject;
use opcua_xml::schema::opc_ua_types::Variant;
use opcua_xml::schema::ua_node_set::Value;
use opcua_xml::schema::xml_schema::ComplexContent;
use opcua_xml::schema::xml_schema::ComplexTypeContents;
use opcua_xml::schema::xml_schema::Element;
use opcua_xml::schema::xml_schema::Facet;
use opcua_xml::schema::xml_schema::FacetValue;
use opcua_xml::schema::xml_schema::MaxOccurs;
use opcua_xml::schema::xml_schema::NestedParticle;
use opcua_xml::schema::xml_schema::SimpleDerivation;
use opcua_xml::schema::xml_schema::TypeDefParticle;
use opcua_xml::schema::xml_schema::XsdFileItem;
use proc_macro2::TokenStream;
use quote::quote;
use quote::ToTokens;
use syn::Path;
use {opcua_xml::element::XmlElement, opcua_xml::name::QName, opcua_xml::name::XmlName};

use crate::error::CodeGenError;
use crate::input::namespaces::NamespaceTable;
use crate::utils::identifier::{Identifier, NameRole};

use crate::nodeset::{literal, XsdTypeCatalog, XsdTypeWithPath};

pub fn render_value(
    value: Option<&Value>,
    types: &XsdTypeCatalog<'_>,
    namespaces: &NamespaceTable,
) -> Result<TokenStream, CodeGenError> {
    ValueBuilder { types, namespaces }.render_value(value)
}

/// Helper for rendering a `Value` in the nodeset into some expression that can be converted
/// to a `DataValue` in the generated code.
///
/// This is complex, because values may be structures containing other values, and we need to
/// look at the XML schema to figure out how these are represented in the NodeSet2 XML.
struct ValueBuilder<'a> {
    types: &'a XsdTypeCatalog<'a>,
    namespaces: &'a NamespaceTable,
}

impl<'a> ValueBuilder<'a> {
    /// Render a single value as a `DataValue`. This will always produce a `DataValue`,
    /// if the input value is `None` it will simply be `DataValue::null()`.
    pub fn render_value(&self, value: Option<&Value>) -> Result<TokenStream, CodeGenError> {
        let value = match value {
            Some(value) => {
                let value = self.render_variant(&value.0)?;
                quote! {opcua_types::DataValue::value_only(#value)}
            }
            None => quote! {opcua_types::DataValue::null()},
        };
        Ok(literal::owned(value))
    }

    fn render_qualified_value(
        &self,
        value: &opcua_xml::schema::opc_ua_types::QualifiedName,
    ) -> Result<TokenStream, CodeGenError> {
        let namespace = self
            .namespaces
            .indexed(value.namespace_index.unwrap_or_default())?;
        let index = if namespace.is_standard() {
            quote! {0u16}
        } else {
            let uri = namespace.as_str();
            quote! {ns_map.namespaces().get_index(#uri).ok_or_else(||opcua_types::Error::new(opcua_types::StatusCode::BadNodeIdUnknown,"Generated NodeSet namespace is not registered"))?}
        };
        let name = if let Some(name) = &value.name {
            if name.chars().count() > 512 || name.chars().any(char::is_control) {
                return Err(CodeGenError::other(
                    "QualifiedName native value exceeds512 characters or contains controls",
                ));
            }
            literal::text(name)
        } else {
            quote! {opcua_types::UAString::null()}
        };
        Ok(quote! {opcua_types::QualifiedName { namespace_index: #index, name: #name }})
    }

    fn boxed_variant(&self, name: &str, value: TokenStream) -> Result<TokenStream, CodeGenError> {
        let kind: syn::Ident = syn::parse_str(name)?;
        Ok(
            quote! {{__scope.reserve_array::<opcua_types::#kind>(1)?; opcua_types::Variant::#kind(Box::new(#value))}},
        )
    }

    fn array_variant(
        &self,
        name: &str,
        values: &[TokenStream],
    ) -> Result<TokenStream, CodeGenError> {
        let kind: syn::Ident = syn::parse_str(name)?;
        let values = literal::vector(values);
        Ok(
            quote! {{__scope.reserve_array::<opcua_types::array::Array>(1)?;
            opcua_types::Variant::Array(Box::new(opcua_types::array::Array::from(opcua_types::array::values::Values::#kind(#values))))}},
        )
    }

    fn date_literal(&self, value: &chrono::DateTime<chrono::Utc>) -> TokenStream {
        let seconds = value.timestamp();
        let nanos = value.timestamp_subsec_nanos();
        quote! {opcua_types::DateTime::from(opcua_types::DateTimeUtc::from_timestamp(#seconds,#nanos)
        .ok_or_else(||opcua_types::Error::decoding("Generated timestamp is outside its native range"))?)}
    }

    fn byte_literal(&self, value: &str) -> Result<TokenStream, CodeGenError> {
        let lexical = value
            .chars()
            .filter(|value| !value.is_whitespace())
            .collect::<String>();
        let bytes = base64::engine::general_purpose::STANDARD
            .decode(lexical)
            .map_err(|error| {
                CodeGenError::other(format!("Invalid generated ByteString literal: {error}"))
            })?;
        let count = bytes.len();
        Ok(
            quote! {{let mut bytes=__scope.vector::<u8>(#count)?;bytes.extend_from_slice(&[#(#bytes),*]);opcua_types::ByteString::from(bytes)}},
        )
    }

    fn render_variant(&self, value: &Variant) -> Result<TokenStream, CodeGenError> {
        Ok(match value {
            Variant::Boolean(value)=>quote!{opcua_types::Variant::Boolean(#value)},
            Variant::ListOfBoolean(values)=>self.array_variant("Boolean",&values.iter().map(|value|quote!{#value}).collect::<Vec<_>>())?,
            Variant::SByte(value)=>quote!{opcua_types::Variant::SByte(#value)},
            Variant::ListOfSByte(values)=>self.array_variant("SByte",&values.iter().map(|value|quote!{#value}).collect::<Vec<_>>())?,
            Variant::Byte(value)=>quote!{opcua_types::Variant::Byte(#value)},
            Variant::ListOfByte(values)=>self.array_variant("Byte",&values.iter().map(|value|quote!{#value}).collect::<Vec<_>>())?,
            Variant::Int16(value)=>quote!{opcua_types::Variant::Int16(#value)},
            Variant::ListOfInt16(values)=>self.array_variant("Int16",&values.iter().map(|value|quote!{#value}).collect::<Vec<_>>())?,
            Variant::UInt16(value)=>quote!{opcua_types::Variant::UInt16(#value)},
            Variant::ListOfUInt16(values)=>self.array_variant("UInt16",&values.iter().map(|value|quote!{#value}).collect::<Vec<_>>())?,
            Variant::Int32(value)=>quote!{opcua_types::Variant::Int32(#value)},
            Variant::ListOfInt32(values)=>self.array_variant("Int32",&values.iter().map(|value|quote!{#value}).collect::<Vec<_>>())?,
            Variant::UInt32(value)=>quote!{opcua_types::Variant::UInt32(#value)},
            Variant::ListOfUInt32(values)=>self.array_variant("UInt32",&values.iter().map(|value|quote!{#value}).collect::<Vec<_>>())?,
            Variant::Int64(value)=>quote!{opcua_types::Variant::Int64(#value)},
            Variant::ListOfInt64(values)=>self.array_variant("Int64",&values.iter().map(|value|quote!{#value}).collect::<Vec<_>>())?,
            Variant::UInt64(value)=>quote!{opcua_types::Variant::UInt64(#value)},
            Variant::ListOfUInt64(values)=>self.array_variant("UInt64",&values.iter().map(|value|quote!{#value}).collect::<Vec<_>>())?,
            Variant::Float(value)=>{let value=Self::float_literal_f32(*value);quote!{opcua_types::Variant::Float(#value)}},
            Variant::ListOfFloat(values)=>self.array_variant("Float",&values.iter().map(|value|Self::float_literal_f32(*value)).collect::<Vec<_>>())?,
            Variant::Double(value)=>{let value=Self::float_literal_f64(*value);quote!{opcua_types::Variant::Double(#value)}},
            Variant::ListOfDouble(values)=>self.array_variant("Double",&values.iter().map(|value|Self::float_literal_f64(*value)).collect::<Vec<_>>())?,
            Variant::String(value)=>{let value=literal::text(value);quote!{opcua_types::Variant::String(#value)}},
            Variant::ListOfString(values)=>self.array_variant("String",&values.iter().map(|value|literal::text(value)).collect::<Vec<_>>())?,
            Variant::DateTime(value)=>self.boxed_variant("DateTime",self.date_literal(value))?,
            Variant::ListOfDateTime(values)=>self.array_variant("DateTime",&values.iter().map(|value|self.date_literal(value)).collect::<Vec<_>>())?,
            Variant::Guid(value)=>{let bytes=value.as_bytes();self.boxed_variant("Guid",quote!{opcua_types::guid::Guid::from([#(#bytes),*])})?},
            Variant::ListOfGuid(values)=>{let values=values.iter().map(|value|{let bytes=value.as_bytes();quote!{opcua_types::guid::Guid::from([#(#bytes),*])}}).collect::<Vec<_>>();self.array_variant("Guid",&values)?},
            Variant::ByteString(value)=>{let value=self.byte_literal(value)?;quote!{opcua_types::Variant::ByteString(#value)}},
            Variant::ListOfByteString(values)=>{let values=values.iter().map(|value|self.byte_literal(value)).collect::<Result<Vec<_>,_>>()?;self.array_variant("ByteString",&values)?},
            Variant::XmlElement(_)|Variant::ListOfXmlElement(_)=>return Err(CodeGenError::other("XmlElement literal requires original ordered XML source; refusing lossy reconstruction")),
            Variant::QualifiedName(value)=>self.boxed_variant("QualifiedName",self.render_qualified_value(value)?)?,
            Variant::ListOfQualifiedName(values)=>{let values=values.iter().map(|value|self.render_qualified_value(value)).collect::<Result<Vec<_>,_>>()?;self.array_variant("QualifiedName",&values)?},
            Variant::LocalizedText(value)=>self.boxed_variant("LocalizedText",literal::localized(value.locale.as_deref().unwrap_or(""),value.text.as_deref().unwrap_or("")))?,
            Variant::ListOfLocalizedText(values)=>{let values=values.iter().map(|value|literal::localized(value.locale.as_deref().unwrap_or(""),value.text.as_deref().unwrap_or(""))).collect::<Vec<_>>();self.array_variant("LocalizedText",&values)?},
            Variant::NodeId(value)=>self.boxed_variant("NodeId",self.namespaces.node_id(value.identifier.as_deref().unwrap_or("i=0"))?.render_scoped()?)?,
            Variant::ListOfNodeId(values)=>{let values=values.iter().map(|value|self.namespaces.node_id(value.identifier.as_deref().unwrap_or("i=0"))?.render_scoped()).collect::<Result<Vec<_>,_>>()?;self.array_variant("NodeId",&values)?},
            Variant::ExpandedNodeId(value)=>{let value=self.namespaces.node_id(value.identifier.as_deref().unwrap_or("i=0"))?.render_scoped()?;self.boxed_variant("ExpandedNodeId",quote!{opcua_types::ExpandedNodeId::from(#value)})?},
            Variant::ListOfExpandedNodeId(values)=>{let values=values.iter().map(|value|{let value=self.namespaces.node_id(value.identifier.as_deref().unwrap_or("i=0"))?.render_scoped()?;Ok(quote!{opcua_types::ExpandedNodeId::from(#value)})}).collect::<Result<Vec<_>,CodeGenError>>()?;self.array_variant("ExpandedNodeId",&values)?},
            Variant::ExtensionObject(value)=>{let value=self.render_extension_object(value)?;quote!{opcua_types::Variant::ExtensionObject(#value)}},
            Variant::ListOfExtensionObject(values)=>{let values=values.iter().map(|value|self.render_extension_object(value)).collect::<Result<Vec<_>,_>>()?;self.array_variant("ExtensionObject",&values)?},
            Variant::Variant(value)=>self.render_variant(value)?,
            Variant::ListOfVariant(values)=>{let values=values.iter().map(|value|self.render_variant(value)).collect::<Result<Vec<_>,_>>()?;self.array_variant("Variant",&values)?},
            Variant::StatusCode(value)=>{let value=value.code;quote!{opcua_types::Variant::StatusCode(opcua_types::StatusCode::from(#value))}},
            Variant::ListOfStatusCode(values)=>{let values=values.iter().map(|value|{let value=value.code;quote!{opcua_types::StatusCode::from(#value)}}).collect::<Vec<_>>();self.array_variant("StatusCode",&values)?},
        })
    }

    fn float_literal_f32(value: f32) -> TokenStream {
        if value.is_nan() {
            quote! {f32::NAN}
        } else if value == f32::INFINITY {
            quote! {f32::INFINITY}
        } else if value == f32::NEG_INFINITY {
            quote! {f32::NEG_INFINITY}
        } else {
            quote! {#value}
        }
    }

    fn float_literal_f64(value: f64) -> TokenStream {
        if value.is_nan() {
            quote! {f64::NAN}
        } else if value == f64::INFINITY {
            quote! {f64::INFINITY}
        } else if value == f64::NEG_INFINITY {
            quote! {f64::NEG_INFINITY}
        } else {
            quote! {#value}
        }
    }

    fn render_extension_object(&self, obj: &ExtensionObject) -> Result<TokenStream, CodeGenError> {
        let Some(data) = obj.body.as_ref().and_then(|b| b.data.as_ref()) else {
            return Ok(quote::quote! {
                opcua_types::extension_object::ExtensionObject::null()
            });
        };

        let content = self.render_extension_object_inner(data)?;

        Ok(quote! {
            opcua_types::extension_object::ExtensionObject::build(__scope.child()?, |__scope| Ok(#content))?
        })
    }

    fn render_extension_object_inner(
        &self,
        data: &XmlElement,
    ) -> Result<TokenStream, CodeGenError> {
        // Rendering the body of an extension object:
        //  - First, obtain the type of the body. This is given by the name of the
        //    tag in the only item in the Body.
        //  - If the type is an enum, try to interpret the content of the tag as the
        //    enum value. There aren't actually any examples of this in the base nodeset, but looking
        //    at other standards, the value should be on the form Key_0, so pull the key out and
        //    use it on the enum type as obtained from the nodeset.
        //  - If the type is a struct, make an instance by trying to resolve each value in the type.
        //    This is recursive, so we can try to resolve even complex structures.
        //    When considering nested types we also have to handle primitives.

        // This field must have a name that matches the type name as defined in the xsd file.
        let name = data.name();
        let ty = name.local;

        // Is the type a ListOf type? We don't support that at all in this position, since the standard
        // doesn't actually define data types for the ListOf items.
        if ty.starts_with("ListOf") {
            return Err(CodeGenError::other("Got ListOf type inside extension object, this is not supported, use ListOfExtensionObject instead.".to_string()));
        }

        let Some(typ) = self.types.get(name) else {
            return Err(CodeGenError::other(format!("Unknown type {ty}")));
        };
        // First, we need to evaluate the type
        let type_ref = self.make_type_ref(typ).map_err(CodeGenError::other)?;

        // Now for rendering the type itself,
        self.render_complex_type(&type_ref, data)
    }

    fn render_complex_type(
        &self,
        ty: &TypeRef,
        node: &XmlElement,
    ) -> Result<TokenStream, CodeGenError> {
        match ty {
            TypeRef::Enum(e) => {
                let Identifier { ident, renamed: _ } =
                    Identifier::from_schema(e.name, NameRole::Item)?;
                // An enum must have content
                let val = node.scalar_text()?.trim_matches([' ', '\t', '\r', '\n']);

                if e.variants.is_empty() {
                    // If the enum is empty, assume it is an option set and try to parse the
                    // value as a number.
                    let val = val
                        .parse::<i64>()
                        .map_err(|e| CodeGenError::parse_int("Content".to_owned(), e))?;
                    let path = e.path;
                    Ok(quote! {
                        #path::#ident::from_bits_truncate(#val.try_into().map_err(opcua_types::Error::decoding)?)
                    })
                } else {
                    // Else it should be on the form Key_0, parse it
                    let Some(end) = val.rfind("_") else {
                        return Err(CodeGenError::other(format!(
                            "Invalid enum value: {val}, should be on the form Key_0"
                        )));
                    };
                    let key = &val[..end];
                    let Identifier {
                        ident: key_ident,
                        renamed: _,
                    } = Identifier::from_schema(key, NameRole::Item)?;
                    let path = e.path;
                    Ok(quote! {
                        #path::#ident::#key_ident
                    })
                }
            }
            TypeRef::Struct(e) => {
                // We expand the value into an actual struct instantiation, i.e.
                // MyStruct { field1: val1, field2: val2, ... }
                // Each field is rendered recursively, and may itself be a struct.
                // Note that, at this point, we don't actually use the same info we used to generate
                // these types to begin with, if they were created using codegen.
                // Instead, we use the XML schema to handle it, which likely has problems.
                // It means that opaque types are unlikely to work, for instance.

                // We don't really have a choice, since the XML schema decides the _layout_ of the type
                // in the NodeSet2 file.
                let Identifier { ident, renamed: _ } =
                    Identifier::from_schema(e.name, NameRole::Item)?;
                let mut fields = quote! {};
                for (name, field) in &e.fields {
                    let rendered = self.render_field(name, field, node)?;
                    let Identifier {
                        ident: snake_name,
                        renamed: _,
                    } = Identifier::from_schema(
                        &name.local().to_case(Case::Snake),
                        NameRole::Member,
                    )?;
                    fields.extend(quote! {
                        #snake_name: #rendered,
                    })
                }
                let path = e.path;
                Ok(quote! {
                    #path::#ident {
                        #fields
                    }
                })
            }
        }
    }

    fn render_field(
        &self,
        name: &QName,
        field: &Element,
        node: &XmlElement,
    ) -> Result<TokenStream, CodeGenError> {
        let is_array = field
            .max_occurs
            .as_ref()
            .is_some_and(|m| !matches!(m, MaxOccurs::Count(1)));
        let type_name = field
            .r#type
            .as_ref()
            .ok_or_else(|| CodeGenError::other("XML field is missing its type"))?;
        let type_name_view = XmlName::from(type_name);
        let primitive = Self::is_primitive(type_name_view);
        let list_type = (type_name.namespace()
            == Some("http://opcfoundation.org/UA/2008/02/Types.xsd"))
        .then(|| type_name.local().strip_prefix("ListOf"))
        .flatten();
        let lookup = XmlName {
            namespace: type_name.namespace(),
            local: list_type.unwrap_or(type_name.local()),
        };
        let ty = self
            .types
            .get(lookup)
            .map(|ty| self.make_type_ref(ty))
            .transpose()
            .map_err(CodeGenError::other)?;
        if is_array {
            let mut items = Vec::new();
            for item in node.children_named(XmlName::from(name)) {
                let value = if primitive {
                    self.render_primitive(&item, type_name.local())?
                } else {
                    let ty = ty
                        .as_ref()
                        .ok_or_else(|| CodeGenError::other("unknown qualified XML field type"))?;
                    if let Some(element) = list_type {
                        self.render_list(
                            ty,
                            &item,
                            XmlName {
                                namespace: type_name.namespace(),
                                local: element,
                            },
                        )?
                    } else {
                        self.render_complex_type(ty, &item)?
                    }
                };
                items.push(value);
            }
            if items.is_empty() {
                Ok(quote! {None})
            } else {
                let items = literal::vector(&items);
                Ok(quote! {Some(#items)})
            }
        } else {
            let Some(item) = node.child_named(XmlName::from(name))? else {
                if field.min_occurs.unwrap_or(1) != 0 {
                    return Err(CodeGenError::other("missing required qualified XML field"));
                }
                return Ok(quote! {Default::default()});
            };
            if primitive {
                self.render_primitive(&item, type_name.local())
            } else {
                let ty = ty
                    .as_ref()
                    .ok_or_else(|| CodeGenError::other("unknown qualified XML field type"))?;
                if let Some(element) = list_type {
                    self.render_list(
                        ty,
                        &item,
                        XmlName {
                            namespace: type_name.namespace(),
                            local: element,
                        },
                    )
                } else {
                    self.render_complex_type(ty, &item)
                }
            }
        }
    }

    fn render_list(
        &self,
        ty: &TypeRef,
        node: &XmlElement,
        list_type: XmlName<'_>,
    ) -> Result<TokenStream, CodeGenError> {
        let items = node
            .children_named(list_type)
            .map(|item| self.render_complex_type(ty, &item))
            .collect::<Result<Vec<_>, _>>()?;
        if items.is_empty() {
            Ok(quote! {None})
        } else {
            let items = literal::vector(&items);
            Ok(quote! {Some(#items)})
        }
    }

    fn is_primitive(name: XmlName<'_>) -> bool {
        if !matches!(
            name.namespace,
            Some(
                "http://www.w3.org/2001/XMLSchema"
                    | "http://opcfoundation.org/UA/2008/02/Types.xsd"
            )
        ) {
            return false;
        }
        let type_name = name.local;
        matches!(
            type_name,
            "boolean"
                | "byte"
                | "unsignedByte"
                | "short"
                | "unsignedShort"
                | "int"
                | "unsignedInt"
                | "long"
                | "unsignedLong"
                | "float"
                | "double"
                | "string"
                | "dateTime"
                | "Guid"
                | "base64Binary"
                | "QualifiedName"
                | "LocalizedText"
                | "NodeId"
                | "ExpandedNodeId"
                | "ExtensionObject"
                | "Variant"
                | "StatusCode"
        ) || type_name.strip_prefix("ListOf").is_some_and(|e| {
            matches!(
                e,
                "Boolean"
                    | "SByte"
                    | "Byte"
                    | "Int16"
                    | "UInt16"
                    | "Int32"
                    | "UInt32"
                    | "Int64"
                    | "UInt64"
                    | "Float"
                    | "Double"
                    | "String"
                    | "DateTime"
                    | "Guid"
                    | "ByteString"
                    | "QualifiedName"
                    | "LocalizedText"
                    | "NodeId"
                    | "ExpandedNodeId"
                    | "ExtensionObject"
                    | "Variant"
                    | "StatusCode"
            )
        })
    }

    fn render_primitive(&self, node: &XmlElement, ty: &str) -> Result<TokenStream, CodeGenError> {
        if let Some(element_name) = ty.strip_prefix("ListOf") {
            let field_type = match element_name {
                "Boolean" => "boolean",
                "SByte" => "byte",
                "Byte" => "unsignedByte",
                "Int16" => "short",
                "UInt16" => "unsignedShort",
                "Int32" => "int",
                "UInt32" => "unsignedInt",
                "Int64" => "long",
                "UInt64" => "unsignedLong",
                "Float" => "float",
                "Double" => "double",
                "String" => "string",
                "DateTime" => "dateTime",
                "Guid" => "Guid",
                "ByteString" => "base64Binary",
                "QualifiedName" => "QualifiedName",
                "LocalizedText" => "LocalizedText",
                "NodeId" => "NodeId",
                "ExpandedNodeId" => "ExpandedNodeId",
                "ExtensionObject" => "ExtensionObject",
                "Variant" => "Variant",
                "StatusCode" => "StatusCode",
                _ => {
                    return Err(CodeGenError::other(format!(
                        "ListOf type {ty} is not supported, use ListOfExtensionObject instead"
                    )))
                }
            };
            let items = node
                .children_named(XmlName {
                    namespace: Some("http://opcfoundation.org/UA/2008/02/Types.xsd"),
                    local: element_name,
                })
                .map(|item| self.render_primitive(&item, field_type))
                .collect::<Result<Vec<_>, _>>()?;
            return if items.is_empty() {
                Ok(quote! {None})
            } else {
                let items = literal::vector(&items);
                Ok(quote! {Some(#items)})
            };
        }

        const UA_TYPES: &str = "http://opcfoundation.org/UA/2008/02/Types.xsd";
        match ty {
            "Guid" => {
                let child = node.child_named(XmlName {
                    namespace: Some(UA_TYPES),
                    local: "String",
                })?;
                if let Some(child) = child {
                    let uuid = uuid::Uuid::parse_str(
                        child.scalar_text()?.trim_matches([' ', '\t', '\r', '\n']),
                    )
                    .map_err(|error| CodeGenError::other(format!("invalid XML Guid: {error}")))?;
                    let bytes = uuid.as_bytes();
                    return Ok(quote! {::opcua_types::guid::Guid::from([#(#bytes),*])});
                }
                return Ok(quote! {opcua_types::Guid::nil()});
            }
            "QualifiedName" => {
                let index = node.child_named(XmlName {
                    namespace: Some(UA_TYPES),
                    local: "NamespaceIndex",
                })?;
                let index = index
                    .as_ref()
                    .map(XmlElement::scalar_text)
                    .transpose()?
                    .map(|value| value.trim_matches([' ', '\t', '\r', '\n']).parse::<u16>())
                    .transpose()?
                    .unwrap_or_default();
                let name = node.child_named(XmlName {
                    namespace: Some(UA_TYPES),
                    local: "Name",
                })?;
                let value = opcua_xml::schema::opc_ua_types::QualifiedName {
                    namespace_index: Some(index),
                    name: name
                        .as_ref()
                        .map(XmlElement::scalar_text)
                        .transpose()?
                        .map(str::to_owned),
                };
                return self.render_qualified_value(&value);
            }
            "LocalizedText" => {
                let locale = node.child_named(XmlName {
                    namespace: Some(UA_TYPES),
                    local: "Locale",
                })?;
                let text = node.child_named(XmlName {
                    namespace: Some(UA_TYPES),
                    local: "Text",
                })?;
                return Ok(literal::localized(
                    locale
                        .as_ref()
                        .map(XmlElement::scalar_text)
                        .transpose()?
                        .unwrap_or(""),
                    text.as_ref()
                        .map(XmlElement::scalar_text)
                        .transpose()?
                        .unwrap_or(""),
                ));
            }
            "NodeId" | "ExpandedNodeId" => {
                let identifier = node.child_named(XmlName {
                    namespace: Some(UA_TYPES),
                    local: "Identifier",
                })?;
                let identifier = identifier
                    .as_ref()
                    .map(XmlElement::scalar_text)
                    .transpose()?
                    .unwrap_or("i=0");
                let value = self.namespaces.node_id(identifier)?.render_scoped()?;
                return if ty == "ExpandedNodeId" {
                    Ok(quote! {opcua_types::ExpandedNodeId::new(#value)})
                } else {
                    Ok(value)
                };
            }
            "StatusCode" => {
                let code = node.child_named(XmlName {
                    namespace: Some(UA_TYPES),
                    local: "Code",
                })?;
                let code = code
                    .as_ref()
                    .map(XmlElement::scalar_text)
                    .transpose()?
                    .unwrap_or("0")
                    .trim_matches([' ', '\t', '\r', '\n'])
                    .parse::<u32>()?;
                return Ok(quote! {opcua_types::StatusCode::from(#code)});
            }
            "Variant" | "ExtensionObject" => {
                return Err(CodeGenError::other(
                    "nested typed XML value requires its complete schema owner",
                ))
            }
            _ => {}
        }
        let original = node.scalar_text()?;
        let data = original.trim_matches([' ', '\t', '\r', '\n']);
        match ty {
            "boolean" => match data {
                "true" | "1" => Ok(quote! {true}),
                "false" | "0" => Ok(quote! {false}),
                _ => Err(CodeGenError::other("invalid XML boolean lexical value")),
            },
            "byte" => Ok(data.parse::<i8>()?.to_token_stream()),
            "unsignedByte" => Ok(data.parse::<u8>()?.to_token_stream()),
            "short" => Ok(data.parse::<i16>()?.to_token_stream()),
            "unsignedShort" => Ok(data.parse::<u16>()?.to_token_stream()),
            "int" => Ok(data.parse::<i32>()?.to_token_stream()),
            "unsignedInt" => Ok(data.parse::<u32>()?.to_token_stream()),
            "long" => Ok(data.parse::<i64>()?.to_token_stream()),
            "unsignedLong" => Ok(data.parse::<u64>()?.to_token_stream()),
            "float" => Ok(Self::float_literal_f32(data.parse::<f32>()?)),
            "double" => Ok(Self::float_literal_f64(data.parse::<f64>()?)),
            "string" => Ok(literal::text(original)),
            "dateTime" => {
                let value = chrono::DateTime::parse_from_rfc3339(data)
                    .map_err(|error| {
                        CodeGenError::other(format!("invalid generated date: {error}"))
                    })?
                    .with_timezone(&chrono::Utc);
                Ok(self.date_literal(&value))
            }
            "base64Binary" => self.byte_literal(data),
            _ => Err(CodeGenError::other("unsupported XML primitive type")),
        }
    }

    fn make_type_ref(&self, ty: &'a XsdTypeWithPath<'a>) -> Result<TypeRef<'a>, String> {
        // There are three scenarios we are willing to consider, this may be extended, but the number of
        // ways to define a type in xml is so huge that it's impractical to cover all of them.

        match ty.ty {
            XsdFileItem::SimpleType(s) => {
                // First, a simple type containing a restriction.
                let Some(SimpleDerivation::Restriction(r)) = &s.content else {
                    return Err(format!(
                        "Type {} is simple but does not contain a restriction",
                        s.name.as_deref().unwrap_or("")
                    ));
                };
                let mut variants = Vec::with_capacity(r.facets.len());
                for facet in r.facets.iter() {
                    if let Facet::Enumeration(e) = facet {
                        variants.push(e);
                    }
                }
                Ok(TypeRef::Enum(EnumRef {
                    name: s.name.as_deref().unwrap_or(""),
                    variants,
                    path: &ty.path,
                }))
            }
            XsdFileItem::ComplexType(c) => {
                let Some(name) = c.name.as_ref() else {
                    return Err("Type has no name".to_string());
                };
                let (parent, sequence) = match &c.content {
                    // A complex type containing a complexcontent containing an extension is
                    // a struct that inherits fields from another struct.
                    Some(ComplexTypeContents::Complex(ComplexContent::Extension(e))) => {
                        let base_type = self
                            .types
                            .get(XmlName::from(&e.base))
                            .ok_or_else(|| format!("qualified base type of {name} not found"))?;
                        let TypeRef::Struct(base_type) = self.make_type_ref(base_type)? else {
                            return Err(format!("Base type of struct {name} must be a struct"));
                        };
                        let s = e
                            .content
                            .iter()
                            .filter_map(|p| match p {
                                TypeDefParticle::Sequence(s) => Some(s),
                                _ => None,
                            })
                            .next()
                            .ok_or_else(|| {
                                format!("Type {name} extension does not contain a sequence")
                            })?;

                        (Some(base_type), s)
                    }
                    None => {
                        // If there's no extension, the sequence should live on the top object.
                        let TypeDefParticle::Sequence(s) = c
                            .particle
                            .as_ref()
                            .ok_or_else(|| format!("Type {name} does not contain a particle"))?
                        else {
                            return Err(format!(
                                "Type is complex but does not contain a sequence: {name}"
                            ));
                        };
                        (None, s)
                    }
                    Some(_) => return Err(format!("Unsupported content type of type {name}")),
                };

                // The sequence should be a list of elements, we only care about those.
                let mut fields = parent.map(|parent| parent.fields).unwrap_or_default();
                let mut names: std::collections::HashSet<&str> =
                    fields.iter().map(|(name, _)| name.local()).collect();
                for item in &sequence.content {
                    let NestedParticle::Element(element) = item else {
                        return Err(format!("unsupported non-element particle in {name}"));
                    };
                    let field_name = element
                        .name
                        .as_ref()
                        .ok_or_else(|| format!("unnamed field in {name}"))?;
                    if !names.insert(field_name.local()) {
                        return Err(format!(
                            "duplicate or conflicting Rust field identity in {name}"
                        ));
                    }
                    fields.push((field_name, element));
                }

                Ok(TypeRef::Struct(StructRef {
                    name,
                    fields,
                    path: &ty.path,
                }))
            }
            XsdFileItem::Element(_) => Err("global element is not a type declaration".into()),
        }
    }
}

struct EnumRef<'a> {
    variants: Vec<&'a FacetValue>,
    name: &'a str,
    path: &'a Path,
}

struct StructRef<'a> {
    fields: Vec<(&'a QName, &'a Element)>,
    name: &'a str,
    path: &'a Path,
}

enum TypeRef<'a> {
    Enum(EnumRef<'a>),
    Struct(StructRef<'a>),
}

#[cfg(test)]
mod guid_contracts {
    use super::ValueBuilder;
    use crate::nodeset::XsdTypeCatalog;
    use crate::{input::namespaces::NamespaceTable, test_support};
    use opcua_xml::schema::opc_ua_types::Variant;
    use std::error::Error;
    use syn::Expr;
    use uuid::Uuid;
    fn constructor_bytes(expression: &Expr) -> Result<Vec<u8>, Box<dyn Error>> {
        let Expr::Call(call) = expression else {
            return Err("Guid constructor is not a call".into());
        };
        let Expr::Path(path) = call.func.as_ref() else {
            return Err("Guid owner is not explicit".into());
        };
        assert_eq!(
            path.path
                .segments
                .iter()
                .map(|segment| segment.ident.to_string())
                .collect::<Vec<_>>(),
            ["opcua_types", "guid", "Guid", "from"]
        );
        let Some(Expr::Array(bytes)) = call.args.first() else {
            return Err("Guid constructor lacks canonical array".into());
        };
        bytes
            .elems
            .iter()
            .map(|byte| match byte {
                Expr::Lit(value) => match &value.lit {
                    syn::Lit::Int(value) => Ok(value.base10_parse::<u8>()?),
                    _ => Err("not byte literal".into()),
                },
                _ => Err("not byte expression".into()),
            })
            .collect()
    }
    #[test]
    fn guid_templates_keep_canonical_bytes_and_linear_list_length() -> Result<(), Box<dyn Error>> {
        let namespaces = NamespaceTable::capture(&[], test_support::context()?, 64, 4096)?;
        let types = XsdTypeCatalog::default();
        let builder = ValueBuilder {
            types: &types,
            namespaces: &namespaces,
        };
        let first = Uuid::parse_str("72962b91-fa75-4ae6-8d28-b404dc7daf63")?;
        let second = Uuid::parse_str("09087e75-8e5e-499b-954f-f2a9603db28a")?;
        struct GuidCalls {
            bytes: Vec<Vec<u8>>,
            error: Option<String>,
        }
        impl syn::visit_mut::VisitMut for GuidCalls {
            fn visit_expr_mut(&mut self, expression: &mut Expr) {
                if let Expr::Call(call) = expression {
                    if let Expr::Path(path) = call.func.as_ref() {
                        let names = path
                            .path
                            .segments
                            .iter()
                            .map(|segment| segment.ident.to_string())
                            .collect::<Vec<_>>();
                        if names == ["opcua_types", "guid", "Guid", "from"] {
                            match constructor_bytes(expression) {
                                Ok(bytes) => self.bytes.push(bytes),
                                Err(error) => self.error = Some(error.to_string()),
                            }
                        }
                    }
                }
                syn::visit_mut::visit_expr_mut(self, expression);
            }
        }
        let mut scalar = syn::parse2::<Expr>(builder.render_variant(&Variant::Guid(first))?)?;
        let mut calls = GuidCalls {
            bytes: Vec::new(),
            error: None,
        };
        syn::visit_mut::VisitMut::visit_expr_mut(&mut calls, &mut scalar);
        assert_eq!(calls.error, None);
        assert_eq!(calls.bytes, vec![first.as_bytes().to_vec()]);
        let mut list = syn::parse2::<Expr>(
            builder.render_variant(&Variant::ListOfGuid(vec![first, second]))?,
        )?;
        let mut calls = GuidCalls {
            bytes: Vec::new(),
            error: None,
        };
        syn::visit_mut::VisitMut::visit_expr_mut(&mut calls, &mut list);
        assert_eq!(calls.error, None);
        assert_eq!(
            calls.bytes,
            vec![first.as_bytes().to_vec(), second.as_bytes().to_vec()]
        );
        Ok(())
    }
}
