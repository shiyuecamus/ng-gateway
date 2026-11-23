use proc_macro2::TokenStream;
use syn::{Attribute, DataEnum, Ident, LitInt, Variant};

use crate::utils::ItemAttr;
use quote::{quote, ToTokens};

use super::attribute::{EncodingItemAttribute, EncodingVariantAttribute};

pub(crate) struct SimpleEnumVariant {
    pub value: LitInt,
    pub name: Ident,
    pub attr: EncodingVariantAttribute,
}

pub(crate) struct SimpleEnum {
    pub repr: Ident,
    pub variants: Vec<SimpleEnumVariant>,
    pub ident: Ident,
    pub attr: EncodingItemAttribute,
}

impl SimpleEnumVariant {
    pub(super) fn from_variant(variant: Variant) -> syn::Result<Self> {
        let Some((_, value)) = variant.discriminant else {
            return Err(syn::Error::new_spanned(
                variant,
                "Enum variant must have explicit discriminant",
            ));
        };
        let value = syn::parse2(value.into_token_stream())?;
        if !variant.fields.is_empty() {
            return Err(syn::Error::new_spanned(
                variant.fields,
                "Macro not applicable to enums with content",
            ));
        }
        let mut final_attr = EncodingVariantAttribute::default();
        for attr in variant.attrs {
            if attr.path().segments.len() == 1
                && attr
                    .path()
                    .segments
                    .first()
                    .is_some_and(|s| s.ident == "opcua")
            {
                let data: EncodingVariantAttribute = attr.parse_args()?;
                final_attr.combine(data);
            }
        }
        Ok(Self {
            value,
            name: variant.ident,
            attr: final_attr,
        })
    }
}

impl SimpleEnum {
    pub(super) fn from_input(
        input: DataEnum,
        attributes: Vec<Attribute>,
        ident: Ident,
    ) -> syn::Result<Self> {
        let variants = input
            .variants
            .into_iter()
            .map(SimpleEnumVariant::from_variant)
            .collect::<Result<Vec<_>, _>>()?;

        let mut repr: Option<Ident> = None;
        let mut final_attr = EncodingItemAttribute::default();
        for attr in attributes {
            if attr.path().segments.len() != 1 {
                continue;
            }
            let seg = attr.path().segments.first();
            if seg.is_some_and(|s| s.ident == "repr") {
                if repr.is_some() {
                    return Err(syn::Error::new_spanned(
                        attr,
                        "OPC UA enums require one fixed-width integer repr",
                    ));
                }
                let parsed: Ident = attr.parse_args()?;
                if !matches!(
                    parsed.to_string().as_str(),
                    "i8" | "u8" | "i16" | "u16" | "i32" | "u32" | "i64" | "u64"
                ) {
                    return Err(syn::Error::new_spanned(
                        parsed,
                        "OPC UA enum repr must be a fixed-width integer from 8 through 64 bits",
                    ));
                }
                repr = Some(parsed);
            }
            if seg.is_some_and(|s| s.ident == "opcua") {
                let data: EncodingItemAttribute = attr.parse_args()?;
                final_attr.combine(data);
            }
        }

        let Some(repr) = repr else {
            return Err(syn::Error::new_spanned(
                ident,
                "Enum must be annotated with an explicit #[repr(...)] attribute",
            ));
        };

        Ok(Self {
            repr,
            variants,
            ident,
            attr: final_attr,
        })
    }
}

pub(super) fn derive_ua_enum_impl(en: SimpleEnum) -> syn::Result<TokenStream> {
    let types = en.attr.types_path()?;
    let ident = en.ident;
    let repr = en.repr;

    let mut try_from_arms = quote! {};
    let mut as_str_arms = quote! {};
    let mut from_str_arms = quote! {};
    let mut field_value_arms = quote! {};
    let mut default_ident: Option<Ident> = None;

    for variant in en.variants {
        if variant.attr.default {
            if default_ident.is_some() {
                return Err(syn::Error::new_spanned(
                    variant.name,
                    "Enum may only have one default variant",
                ));
            }

            default_ident = Some(variant.name.clone());
        }

        let val = variant.value;
        let name = variant.name;
        let name_str = if let Some(rename) = variant.attr.rename {
            format!("{}_{}", rename, val.base10_digits())
        } else {
            format!("{}_{}", name, val.base10_digits())
        };
        try_from_arms.extend(quote! {
            #val => Self::#name,
        });
        as_str_arms.extend(quote! {
            Self::#name => #name_str,
        });
        from_str_arms.extend(quote! {
            #name_str => Self::#name,
        });
        field_value_arms.extend(quote! { Self::#name => #val, });
    }

    let error_msg = format!("Got unexpected value for enum {ident}: {{}}");

    let default_impl = if let Some(default_ident) = default_ident {
        quote! {
            impl Default for #ident {
                fn default() -> Self {
                    Self::#default_ident
                }
            }
        }
    } else {
        quote! {}
    };

    Ok(quote! {
        impl From<#ident> for #repr {
            fn from(value: #ident) -> #repr {
                value as #repr
            }
        }

        #default_impl

        impl #types::IntoVariant for #ident {
            fn into_variant(self) -> #types::Variant {
                #types::IntoVariant::into_variant(self as #repr)
            }
        }

        impl #types::event_field::EventField for #ident {
            fn select_value(&self, namespaces: &#types::namespaces::NamespaceMap,
                attribute_id: #types::AttributeId, index_range: &#types::numeric_range::NumericRange,
                remaining_path: &[#types::qualified_name::QualifiedName],
            ) -> #types::EncodingResult<#types::admission::Decoded<#types::variant::Variant>> {
                let value: #repr = match self { #field_value_arms };
                #types::event_field::EventField::select_value(&value, namespaces, attribute_id, index_range, remaining_path)
            }
        }

        impl TryFrom<#repr> for #ident {
            type Error = #types::Error;
            fn try_from(value: #repr) -> Result<Self, #types::Error> {
                Ok(match value {
                    #try_from_arms
                    r => {
                        return Err(#types::Error::decoding(format!(
                            #error_msg, r
                        )))
                    }
                })
            }
        }

        impl #types::UaEnum for #ident {
            type Repr = #repr;

            fn from_repr(repr: Self::Repr) -> Result<Self, #types::Error> {
                Self::try_from(repr)
            }

            fn into_repr(self) -> Self::Repr {
                self.into()
            }

            fn as_str(&self) -> &'static str {
                match self {
                    #as_str_arms
                }
            }

            fn from_str(val: &str) -> Result<Self, #types::Error> {
                Ok(match val {
                    #from_str_arms
                    r => {
                        return Err(#types::Error::decoding(format!(
                            #error_msg, r
                        )))
                    }
                })
            }
        }
    })
}

#[cfg(test)]
mod representation_tests {
    use super::SimpleEnum;
    use quote::quote;

    #[test]
    fn non_wire_representations_are_rejected_with_precise_diagnostics() -> syn::Result<()> {
        for representation in ["C", "usize", "isize", "u128", "i128", "Unknown"] {
            let representation: syn::Ident = syn::parse_str(representation)?;
            let input: syn::DeriveInput = syn::parse2(quote! {
                #[repr(#representation)]
                enum Contract { Value = 7 }
            })?;
            let syn::Data::Enum(data) = input.data else {
                return Err(syn::Error::new_spanned(input.ident, "enum fixture"));
            };
            let error = SimpleEnum::from_input(data, input.attrs, input.ident)
                .err()
                .ok_or_else(|| {
                    syn::Error::new(proc_macro2::Span::call_site(), "invalid wire repr accepted")
                })?;
            assert_eq!(
                error.to_string(),
                "OPC UA enum repr must be a fixed-width integer from 8 through 64 bits"
            );
        }
        Ok(())
    }

    #[test]
    fn multiple_wire_widths_cannot_silently_choose_the_last_attribute() -> syn::Result<()> {
        let input: syn::DeriveInput = syn::parse2(quote! {
            #[repr(u16)]
            #[repr(u32)]
            enum Contract { Value = 7 }
        })?;
        let syn::Data::Enum(data) = input.data else {
            return Err(syn::Error::new_spanned(input.ident, "enum fixture"));
        };
        let error = SimpleEnum::from_input(data, input.attrs, input.ident)
            .err()
            .ok_or_else(|| {
                syn::Error::new(proc_macro2::Span::call_site(), "multiple repr accepted")
            })?;
        assert_eq!(
            error.to_string(),
            "OPC UA enums require one fixed-width integer repr"
        );
        Ok(())
    }
}
