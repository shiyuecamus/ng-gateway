use convert_case::{Case, Casing};
use proc_macro2::{Span, TokenStream};
use syn::Ident;

use quote::quote;

use super::{
    attribute::EncodingItemAttribute, enums::SimpleEnum, unions::AdvancedEnum, EncodingStruct,
};

pub(super) fn generate_xml_encode_impl(strct: EncodingStruct) -> syn::Result<TokenStream> {
    let types = strct.attribute.types_path()?;
    let ident = strct.ident;
    let mut body = TokenStream::new();

    let any_optional = strct
        .fields
        .iter()
        .any(|f| f.attr.optional && !f.attr.ignore);

    if any_optional {
        let mut optional_index = 0;
        body.extend(quote! {
            let mut encoding_mask = 0u32;
        });
        for field in &strct.fields {
            if !field.attr.optional || field.attr.ignore {
                continue;
            }
            let ident = &field.ident;
            body.extend(quote! {
                if self.#ident.as_ref().is_some() {
                    encoding_mask |= 1 << #optional_index;
                }
            });
            optional_index += 1;
        }
        body.extend(quote! {
            #types::xml::encoding::XmlWriteExt::encode_child(stream, "EncodingMask", &encoding_mask, ctx)?;
        });
    }

    for field in strct.fields {
        if field.attr.ignore {
            continue;
        }

        let name = field
            .attr
            .rename
            .unwrap_or_else(|| field.ident.to_string().to_case(Case::Pascal));

        let ident = field.ident;
        if field.attr.optional {
            body.extend(quote! {
                if let Some(item) = &self.#ident {
                    if !#types::UaNullable::is_ua_null(item) {
                        #types::xml::encoding::XmlWriteExt::encode_child(stream, #name, item, ctx)?;
                    }
                }
            });
        } else {
            body.extend(quote! {
                if !#types::UaNullable::is_ua_null(&self.#ident) {
                    #types::xml::encoding::XmlWriteExt::encode_child(stream, #name, &self.#ident, ctx)?;
                }
            });
        }
    }

    Ok(quote! {
        impl #types::xml::encoding::XmlEncodable for #ident {
            fn encode(
                &self,
                stream: &mut opcua_xml::encoding::writer::XmlStreamWriter<&mut dyn std::io::Write>,
                ctx: &#types::Context<'_>,
            ) -> #types::EncodingResult<()> {
                #body
                Ok(())
            }
        }
    })
}

pub(super) fn generate_xml_decode_impl(strct: EncodingStruct) -> syn::Result<TokenStream> {
    let types = strct.attribute.types_path()?;
    let ident = strct.ident;
    let mut items = quote! {};
    let mut items_match = quote! {};
    let mut build = quote! {};

    let has_header = strct.fields.iter().any(|i| {
        matches!(
            i.ident.to_string().as_str(),
            "request_header" | "response_header"
        )
    });

    if has_header {
        items.extend(quote! {
            let mut __request_handle = None;
        });
    }

    for field in strct.fields {
        if field.attr.ignore {
            let ident = field.ident;

            build.extend(quote! {
                #ident: Default::default(),
            });
            continue;
        }

        let name = field
            .attr
            .rename
            .unwrap_or_else(|| field.ident.to_string().to_case(Case::Pascal));
        let is_header = matches!(name.as_str(), "RequestHeader" | "ResponseHeader");

        let ident = field.ident;
        items.extend(quote! {
            let mut #ident = None;
        });
        if is_header {
            let ty = Ident::new(&name, Span::call_site());
            items_match.extend(quote! {
                #name => {
                    let __header: #types::#ty = #types::xml::encoding::XmlDecodable::decode(stream, ctx)?;
                    __request_handle = Some(__header.request_handle);
                }
            });
        } else if has_header {
            items_match.extend(quote! {
                #name => {
                    #ident = Some(#types::xml::encoding::XmlDecodable::decode(stream, ctx)
                        .map_err(|e| e.maybe_with_request_handle(__request_handle))?);
                }
            });
        } else {
            items_match.extend(quote! {
                #name => {
                    #ident = Some(#types::xml::encoding::XmlDecodable::decode(stream, ctx)?);
                }
            });
        }

        if field.attr.no_default {
            let err = format!("Missing required field {name}");
            let handle = if has_header {
                quote! {
                    .map_err(|e| e.maybe_with_request_handle(__request_handle))?
                }
            } else {
                quote! {}
            };
            build.extend(quote! {
                #ident: #ident.unwrap_or_else(|| {
                    #types::Error::decoding(#err)#handle
                })?,
            });
        } else {
            build.extend(quote! {
                #ident: #ident.unwrap_or_default(),
            });
        }
    }

    Ok(quote! {
        impl #types::xml::encoding::XmlDecodable for #ident {
            fn decode(
                stream: &mut opcua_xml::encoding::reader::XmlStreamReader<&mut dyn std::io::Read>,
                ctx: &#types::Context<'_>,
            ) -> #types::EncodingResult<Self> {
                #items
                #types::xml::encoding::XmlReadExt::iter_children(stream, |__key, stream, ctx| {
                    match __key.as_str() {
                        #items_match
                        _ => {
                            stream.skip_value()?;
                        }
                    }
                    Ok(())
                }, ctx)?;

                Ok(Self {
                    #build
                })
            }
        }
    })
}

pub(super) fn generate_simple_enum_xml_decode_impl(en: SimpleEnum) -> syn::Result<TokenStream> {
    let types = en.attr.types_path()?;
    let ident = en.ident;

    Ok(quote! {
        impl #types::xml::encoding::XmlDecodable for #ident {
            fn decode(
                stream: &mut opcua_xml::encoding::reader::XmlStreamReader<&mut dyn std::io::Read>,
                ctx: &#types::Context<'_>,
            ) -> #types::EncodingResult<Self> {
                let val = stream.read_scalar_text()?;
                <Self as #types::UaEnum>::from_str(val.trim_matches([' ', '\t', '\r', '\n']))
            }
        }
    })
}

pub(super) fn generate_simple_enum_xml_encode_impl(en: SimpleEnum) -> syn::Result<TokenStream> {
    let types = en.attr.types_path()?;
    let ident = en.ident;

    Ok(quote! {
        impl #types::xml::encoding::XmlEncodable for #ident {
            fn encode(
                &self,
                stream: &mut opcua_xml::encoding::writer::XmlStreamWriter<&mut dyn std::io::Write>,
                _ctx: &#types::Context<'_>,
            ) -> #types::EncodingResult<()> {
                stream.write_text(#types::UaEnum::as_str(self))?;
                Ok(())
            }
        }
    })
}

pub(super) fn generate_xml_type_impl(
    idt: Ident,
    attr: EncodingItemAttribute,
) -> syn::Result<TokenStream> {
    let types = attr.types_path()?;
    let name = attr.rename.unwrap_or_else(|| idt.to_string());
    Ok(quote! {
        impl #types::xml::encoding::XmlType for #idt {
            const TAG: &'static str = #name;
        }
    })
}

pub(super) fn generate_union_xml_decode_impl(en: AdvancedEnum) -> syn::Result<TokenStream> {
    let types = en.attr.types_path()?;
    let ident = en.ident;

    let mut decode_arms = quote! {};

    for variant in en.variants {
        if variant.is_null {
            continue;
        }

        let name = variant
            .attr
            .rename
            .unwrap_or_else(|| variant.name.to_string());
        let var_idt = variant.name;

        decode_arms.extend(quote! {
            #name => value = Some(Self::#var_idt(#types::xml::encoding::XmlDecodable::decode(stream, ctx)?)),
        });
    }

    let fallback = if let Some(null_variant) = en.null_variant {
        quote! {
            Ok(Self::#null_variant)
        }
    } else {
        quote! {
            Err(#types::Error::decoding(format!("Missing union value")))
        }
    };

    Ok(quote! {
        impl #types::xml::encoding::XmlDecodable for #ident {
            fn decode(
                stream: &mut opcua_xml::encoding::reader::XmlStreamReader<&mut dyn std::io::Read>,
                ctx: &#types::Context<'_>,
            ) -> #types::EncodingResult<Self> {

                let mut value = None;
                #types::xml::encoding::XmlReadExt::iter_children(stream, |__key, stream, ctx| {
                    match __key.as_str() {
                        #decode_arms
                        _ => {
                            stream.skip_value()?;
                        }
                    }
                    Ok(())
                }, ctx)?;

                let Some(value) = value else {
                    return #fallback;
                };

                Ok(value)
            }
        }
    })
}

pub(super) fn generate_union_xml_encode_impl(en: AdvancedEnum) -> syn::Result<TokenStream> {
    let types = en.attr.types_path()?;
    let ident = en.ident;

    let mut encode_arms = quote! {};

    let mut idx = 0u32;
    for variant in en.variants {
        let name = variant
            .attr
            .rename
            .unwrap_or_else(|| variant.name.to_string());
        let var_idt = variant.name;
        if variant.is_null {
            encode_arms.extend(quote! {
                Self::#var_idt => {
                    #types::xml::encoding::XmlWriteExt::encode_child(stream, "SwitchField", &0u32, ctx)?;
                }
            });
            continue;
        }

        idx += 1;

        encode_arms.extend(quote! {
            Self::#var_idt(inner) => {
                #types::xml::encoding::XmlWriteExt::encode_child(stream, "SwitchField", &#idx, ctx)?;
                #types::xml::encoding::XmlWriteExt::encode_child(stream, #name, inner, ctx)?;
            },
        });
    }

    Ok(quote! {
        impl #types::xml::encoding::XmlEncodable for #ident {
            fn encode(
                &self,
                stream: &mut opcua_xml::encoding::writer::XmlStreamWriter<&mut dyn std::io::Write>,
                ctx: &#types::Context<'_>
            ) -> #types::EncodingResult<()> {

                match self {
                    #encode_arms
                }

                Ok(())
            }
        }
    })
}
