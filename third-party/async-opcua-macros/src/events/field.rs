//! Namespace-exact event selection emitted against the real trait owner.
use super::parse::EventFieldAttribute;
use crate::utils::{expect_struct, EmptyAttribute, StructField, StructItem};
use convert_case::{Case, Casing};
use proc_macro2::TokenStream;
use quote::quote;
use std::collections::HashSet;
use syn::DeriveInput;

pub(crate) type EventFieldStruct = StructItem<EventFieldAttribute, EmptyAttribute>;
pub(crate) fn parse_event_field_struct(input: DeriveInput) -> syn::Result<EventFieldStruct> {
    let event = EventFieldStruct::from_input(expect_struct(input.data)?, input.attrs, input.ident)?;
    for field in &event.fields {
        field.attr.validate(&field.ident)?;
    }
    Ok(event)
}

/// One selector body for root events and nested object/variable fields.
pub(super) fn selector_body(
    fields: &[StructField<EventFieldAttribute>],
) -> syn::Result<TokenStream> {
    let mut arms = TokenStream::new();
    let mut empty = TokenStream::new();
    let mut placeholders = TokenStream::new();
    let mut seen = HashSet::new();
    let mut fallback = quote! {Ok(::opcua_types::admission::DecodeScope::new(namespaces.allocation_budget()).finish(::opcua_types::variant::Variant::Empty))};
    for field in fields {
        if field.attr.ignore {
            continue;
        }
        let ident = &field.ident;
        if field.attr.placeholder {
            placeholders.extend(quote! {
                if let Some(value)=self.#ident.field(namespaces,field){
                    if selected.is_some(){return Ok(::opcua_types::admission::DecodeScope::new(namespaces.allocation_budget()).finish(::opcua_types::variant::Variant::Empty));}
                    selected=Some(value);
                }
            });
            continue;
        }
        if field.attr.is_implicit() {
            match ident.to_string().as_str() {
                "base" => {
                    fallback = quote! {::opcua_types::event_field::EventField::select_value(&self.base,namespaces,attribute_id,index_range,browse_path)};
                    continue;
                }
                "node_id" => {
                    empty.extend(quote!{if attribute_id==::opcua_types::attribute::AttributeId::NodeId{return ::opcua_types::event_field::EventField::select_value(&self.node_id,namespaces,::opcua_types::attribute::AttributeId::Value,index_range,browse_path);}});
                    continue;
                }
                "value" => {
                    empty.extend(quote!{if attribute_id==::opcua_types::attribute::AttributeId::Value{return ::opcua_types::event_field::EventField::select_value(&self.value,namespaces,attribute_id,index_range,browse_path);}});
                    continue;
                }
                _ => {}
            }
        }
        let raw = ident.to_string();
        let name = field
            .attr
            .rename
            .clone()
            .unwrap_or_else(|| raw.strip_prefix("r#").unwrap_or(&raw).to_case(Case::Pascal));
        let namespace = field
            .attr
            .namespace
            .as_ref()
            .map_or("http://opcfoundation.org/UA/", |v| v.as_str());
        if !seen.insert((namespace.to_owned(), name.clone())) {
            return Err(syn::Error::new_spanned(
                ident,
                "duplicate event QualifiedName",
            ));
        }
        let guard = if namespace == "http://opcfoundation.org/UA/" {
            quote! {field.namespace_index==0}
        } else {
            quote! {namespaces.get_index(#namespace)==Some(field.namespace_index)}
        };
        arms.extend(quote!{#name if #guard=>::opcua_types::event_field::EventField::select_value(&self.#ident,namespaces,attribute_id,index_range,remaining),});
    }
    let pattern = if arms.is_empty() && placeholders.is_empty() {
        quote! {(field,_)}
    } else {
        quote! {(field,remaining)}
    };
    let final_value = if placeholders.is_empty() {
        fallback
    } else {
        quote! {
            let mut selected:Option<&dyn ::opcua_types::event_field::EventField>=None;
            #placeholders
            if let Some(value)=selected{::opcua_types::event_field::EventField::select_value(value,namespaces,attribute_id,index_range,remaining)}else{#fallback}
        }
    };
    Ok(quote! {
        let Some(#pattern)=browse_path.split_first()else{#empty return Ok(::opcua_types::admission::DecodeScope::new(namespaces.allocation_budget()).finish(::opcua_types::variant::Variant::Empty));};
        match field.name.as_ref(){
            #arms
            _=>{#final_value}
        }
    })
}
pub(crate) fn generate_event_field_impls(event: EventFieldStruct) -> syn::Result<TokenStream> {
    let body = selector_body(&event.fields)?;
    let ident = &event.ident;
    Ok(quote! {
        impl ::opcua_types::event_field::EventField for #ident{
            fn select_value(&self,namespaces:&::opcua_types::namespaces::NamespaceMap,attribute_id: ::opcua_types::attribute::AttributeId,index_range:&::opcua_types::numeric_range::NumericRange,browse_path:&[::opcua_types::qualified_name::QualifiedName])->::opcua_types::encoding::EncodingResult<::opcua_types::admission::Decoded<::opcua_types::variant::Variant>>{#body}
        }
    })
}
