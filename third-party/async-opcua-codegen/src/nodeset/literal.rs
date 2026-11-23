//! Emit native literal factories whose original scope admits backing before construction.

use proc_macro2::TokenStream;
use quote::quote;

pub(super) fn vector(values: &[TokenStream]) -> TokenStream {
    let count = values.len();
    if count == 0 {
        return quote! { __scope.vector(0usize)? };
    }
    quote! {{
        let mut values = __scope.vector(#count)?;
        #(values.push(#values);)*
        values
    }}
}

pub(super) fn owned(value: TokenStream) -> TokenStream {
    quote! {{
        let scope = opcua_types::admission::DecodeScope::new(ns_map.namespaces().allocation_budget());
        let __scope = &scope;
        let value = #value;
        scope.finish(value)
    }}
}

pub(super) fn text(value: &str) -> TokenStream {
    quote! { opcua_types::UAString::copy_from(#value, __scope)? }
}

pub(super) fn localized(locale: &str, value: &str) -> TokenStream {
    let locale = text(locale);
    let text = text(value);
    quote! { opcua_types::LocalizedText { locale: #locale, text: #text } }
}
