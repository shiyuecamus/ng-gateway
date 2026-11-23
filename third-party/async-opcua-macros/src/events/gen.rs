//! Event metadata constructors and selection use their real owners and original map.
use super::{
    field::selector_body,
    parse::{EventStruct, Identifier},
};
use proc_macro2::TokenStream;
use quote::quote;

pub(crate) fn generate_event_impls(event: EventStruct) -> syn::Result<TokenStream> {
    let ident = &event.ident;
    let body = selector_body(&event.fields)?;
    let nodes = event
        .attribute
        .nodes
        .clone()
        .unwrap_or_else(|| syn::parse_quote!(::opcua_nodes));
    let base = event
        .attribute
        .base_type
        .as_ref()
        .ok_or_else(|| syn::Error::new_spanned(ident, "event base type is missing"))?;
    let identifier = event
        .attribute
        .identifier
        .as_ref()
        .ok_or_else(|| syn::Error::new_spanned(ident, "event requires an identifier"))?;
    let identifier = match identifier {
        Identifier::Number(value) => quote! {#value},
        Identifier::String(value) => quote! {#value},
        Identifier::Guid(value) => {
            let bytes = value.as_bytes();
            quote! {::opcua_types::guid::Guid::from([#(#bytes),*])}
        }
        Identifier::ByteString(bytes) => {
            quote! {::opcua_types::byte_string::ByteString::from(&[#(#bytes),*][..])}
        }
    };
    let namespace_uri = event
        .attribute
        .namespace
        .as_ref()
        .map(|uri| uri.as_str())
        .filter(|uri| *uri != "http://opcfoundation.org/UA/");
    let namespace = if let Some(uri) = namespace_uri {
        quote! {namespaces.get_index(#uri).ok_or_else(||::opcua_types::encoding::Error::new(::opcua_types::status_code::StatusCode::BadNodeIdUnknown,"event type namespace is not registered"))?}
    } else {
        quote! {0u16}
    };
    let validate_namespace = if namespace_uri.is_some() {
        quote! {let _=#namespace;}
    } else {
        quote! {}
    };
    let init = event
        .fields
        .iter()
        .filter(|field| field.ident != "base")
        .map(|field| {
            let ident = &field.ident;
            quote! {#ident:Default::default(),}
        });
    let type_id = if namespace_uri.is_some() {
        quote! {
            /// Resolve this declared type in the supplied original namespace table.
            pub fn event_type_id(namespaces:&::opcua_types::namespaces::NamespaceMap)->::opcua_types::encoding::EncodingResult<::opcua_types::node_id::NodeId>{Ok(::opcua_types::node_id::NodeId::new(#namespace,#identifier))}
        }
    } else {
        quote! {
            /// Canonical standard namespace identity of this declared event type.
            pub fn event_type_id()->::opcua_types::node_id::NodeId{::opcua_types::node_id::NodeId::new(0,#identifier)}
        }
    };
    Ok(quote! {
        impl #nodes::events::event::Event for #ident{
            fn time(&self)->&::opcua_types::date_time::DateTime{#nodes::events::event::Event::time(&self.base)}
            fn event_type_id(&self)->&::opcua_types::node_id::NodeId{#nodes::events::event::Event::event_type_id(&self.base)}
        }
        impl ::opcua_types::event_field::EventField for #ident{
            fn select_value(&self,namespaces:&::opcua_types::namespaces::NamespaceMap,attribute_id: ::opcua_types::attribute::AttributeId,index_range:&::opcua_types::numeric_range::NumericRange,browse_path:&[::opcua_types::qualified_name::QualifiedName])->::opcua_types::encoding::EncodingResult<::opcua_types::admission::Decoded<::opcua_types::variant::Variant>>{#body}
        }
        impl #ident{
            /// Construct this field set with an explicit original time and validated namespace authority.
            pub fn new_event(type_id: ::opcua_types::node_id::NodeId,event_id: ::opcua_types::byte_string::ByteString,message:impl Into<::opcua_types::localized_text::LocalizedText>,namespaces:&::opcua_types::namespaces::NamespaceMap,time: ::opcua_types::date_time::DateTime)->::opcua_types::encoding::EncodingResult<Self>{
                #validate_namespace
                Ok(Self{base:<#base>::new_event(type_id,event_id,message,namespaces,time)?,#(#init)*})
            }
            #type_id
        }
    })
}
