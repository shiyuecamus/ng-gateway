//! Explicit scoped clone derives copy logical fields without a codec round-trip.

use super::EncodingInput;
use proc_macro2::TokenStream;
use quote::quote;

/// Emit only the requested clone capability; ordinary non-Clone payloads remain valid.
pub(super) fn generate(input: EncodingInput) -> syn::Result<TokenStream> {
    let types = input.types_path()?;
    let (ident, body, uses_scope) = match input {
        EncodingInput::Struct(value) => {
            let fields = value.fields.iter().map(|field| {
                let name = &field.ident;
                quote! { #name: #types::admission::cloning::AdmittedClone::try_clone(&self.#name, scope)? }
            });
            let uses_scope = !value.fields.is_empty();
            (
                value.ident,
                quote! { Ok(Self { #(#fields),* }) },
                uses_scope,
            )
        }
        EncodingInput::SimpleEnum(value) => {
            let arms = value.variants.iter().map(|variant| {
                let name = &variant.name;
                quote! { Self::#name => Ok(Self::#name) }
            });
            (value.ident, quote! { match self { #(#arms),* } }, false)
        }
        EncodingInput::AdvancedEnum(value) => {
            let arms = value.variants.iter().map(|variant| {
                let name = &variant.name;
                if variant.is_null {
                    quote! { Self::#name => Ok(Self::#name) }
                } else {
                    quote! { Self::#name(value) => Ok(Self::#name(#types::admission::cloning::AdmittedClone::try_clone(value, scope)?)) }
                }
            });
            let uses_scope = value.variants.iter().any(|variant| !variant.is_null);
            (
                value.ident,
                quote! { match self { #(#arms),* } },
                uses_scope,
            )
        }
    };
    let scope_argument = if uses_scope {
        quote!(scope)
    } else {
        quote!(_scope)
    };
    Ok(quote! {
        impl #types::admission::cloning::AdmittedClone for #ident {
            fn try_clone(&self, #scope_argument: &#types::admission::DecodeScope) -> #types::EncodingResult<Self> {
                #body
            }
        }
    })
}
