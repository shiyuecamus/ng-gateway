use proc_macro2::TokenStream;
use quote::quote;

use super::{enums::SimpleEnum, unions::AdvancedEnum, EncodingStruct};

pub(super) fn generate_binary_encode_impl(strct: EncodingStruct) -> syn::Result<TokenStream> {
    let types = strct.attribute.types_path()?;
    let optional_count = strct.binary_optional_field_count()?;
    let mut byte_len = if optional_count == 0 {
        None
    } else {
        Some(quote!(4usize))
    };
    let mut encode_body = quote! {};
    if optional_count != 0 {
        encode_body.extend(quote! {
            let mut __opcua_mask = #types::encoding::optional_fields::OptionalFieldMask::try_from((0, #optional_count)).map_err(#types::Error::encoding)?;
        });
        for (index, field) in strct
            .fields
            .iter()
            .filter(|field| field.attr.optional && !field.attr.ignore)
            .enumerate()
        {
            let ident = &field.ident;
            encode_body.extend(quote! {
                if self.#ident.is_some() {
                    __opcua_mask.insert(#index).map_err(#types::Error::encoding)?;
                }
            });
        }
        encode_body.extend(quote! {
            #types::BinaryEncodable::encode(&u32::from(__opcua_mask), _stream, _ctx)?;
        });
    }
    for field in strct.fields {
        if field.attr.ignore {
            continue;
        }
        let ident = field.ident;
        let term;
        if field.attr.optional {
            term = quote! { self.#ident.as_ref().map_or(0usize, |item| #types::BinaryEncodable::byte_len(item, _ctx)) };
            encode_body.extend(quote! {
                if let Some(item) = &self.#ident { #types::BinaryEncodable::encode(item, _stream, _ctx)?; }
            });
        } else {
            term = quote! { #types::BinaryEncodable::byte_len(&self.#ident, _ctx) };
            encode_body
                .extend(quote! { #types::BinaryEncodable::encode(&self.#ident, _stream, _ctx)?; });
        }
        byte_len = Some(match byte_len {
            Some(prior) => quote! { #prior + #term },
            None => term,
        });
    }
    let byte_len = byte_len.unwrap_or_else(|| quote!(0usize));
    let ident = strct.ident;
    Ok(quote! {
        impl #types::BinaryEncodable for #ident {
            fn byte_len(&self, _ctx: &#types::Context<'_>) -> usize { #byte_len }
            fn encode<S: std::io::Write + ?Sized>(&self, _stream: &mut S, _ctx: &#types::Context<'_>) -> #types::EncodingResult<()> {
                #encode_body
                Ok(())
            }
        }
    })
}

pub(super) fn generate_binary_decode_impl(strct: EncodingStruct) -> syn::Result<TokenStream> {
    let types = strct.attribute.types_path()?;
    let mut decode_impl = quote! {};
    let mut decode_build = quote! {};

    let mut has_context = false;
    let optional_count = strct.binary_optional_field_count()?;
    if optional_count != 0 {
        decode_impl.extend(quote! {
            let encoding_mask = #types::encoding::optional_fields::OptionalFieldMask::try_from((<u32 as #types::BinaryDecodable>::decode(_stream, _ctx)?, #optional_count)).map_err(#types::Error::decoding)?;
        });
    }

    let mut optional_idx = 0;
    for field in strct.fields {
        if field.attr.ignore {
            let ident = field.ident;
            decode_build.extend(quote! { #ident: Default::default(), });
            continue;
        }

        let ident = field.ident;
        let ident_string = ident.to_string();
        let inner = if ident_string == "request_header" {
            decode_impl.extend(quote! {
                let request_header: #types::RequestHeader = #types::BinaryDecodable::decode(_stream, _ctx)?;
                let __request_handle = request_header.request_handle;
            });
            decode_build.extend(quote! {
                request_header,
            });
            has_context = true;
            continue;
        } else if ident_string == "response_header" {
            decode_impl.extend(quote! {
                let response_header: #types::ResponseHeader = #types::BinaryDecodable::decode(_stream, _ctx)?;
                let __request_handle = response_header.request_handle;
            });
            decode_build.extend(quote! {
                response_header,
            });
            has_context = true;
            continue;
        } else if has_context {
            quote! {
                #types::BinaryDecodable::decode(_stream, _ctx)
                    .map_err(|e| e.with_request_handle(__request_handle))?
            }
        } else {
            quote! {
                #types::BinaryDecodable::decode(_stream, _ctx)?
            }
        };

        if field.attr.optional {
            decode_build.extend(quote! {
                #ident: if (u32::from(encoding_mask) & (1u32 << #optional_idx)) != 0 {
                    Some(#inner)
                } else {
                    None
                },
            });
            optional_idx += 1;
        } else {
            decode_build.extend(quote! {
                #ident: #inner,
            });
        }
    }

    let ident = strct.ident;

    Ok(quote! {
        impl #types::BinaryDecodable for #ident {
                        fn decode<S: std::io::Read + ?Sized>(_stream: &mut S, _ctx: &#types::Context<'_>) -> #types::EncodingResult<Self> {
                #decode_impl
                Ok(Self {
                    #decode_build
                })
            }
        }
    })
}

pub(super) fn generate_simple_enum_binary_decode_impl(en: SimpleEnum) -> syn::Result<TokenStream> {
    let types = en.attr.types_path()?;
    let ident = en.ident;
    let repr = en.repr;

    Ok(quote! {
        impl #types::BinaryDecodable for #ident {
                        fn decode<S: std::io::Read + ?Sized>(_stream: &mut S, _ctx: &#types::Context<'_>) -> #types::EncodingResult<Self> {
                let val = <#repr as #types::BinaryDecodable>::decode(_stream, _ctx)?;
                Self::try_from(val)
            }
        }
    })
}

pub(super) fn generate_simple_enum_binary_encode_impl(en: SimpleEnum) -> syn::Result<TokenStream> {
    let types = en.attr.types_path()?;
    let ident = en.ident;
    let repr = en.repr;

    Ok(quote! {
        impl #types::BinaryEncodable for #ident {
                        fn byte_len(&self, _ctx: &#types::Context<'_>) -> usize {
                (*self as #repr).byte_len(_ctx)
            }
                        fn encode<S: std::io::Write + ?Sized>(
                &self,
                _stream: &mut S,
                _ctx: &#types::Context<'_>,
            ) -> #types::EncodingResult<()> {
                #types::BinaryEncodable::encode(&(*self as #repr), _stream, _ctx)
            }
        }
    })
}

pub(super) fn generate_union_binary_decode_impl(en: AdvancedEnum) -> syn::Result<TokenStream> {
    let types = en.attr.types_path()?;
    let ident = en.ident;

    let mut decode_arms = quote! {};

    let mut idx = 0u32;

    for variant in en.variants {
        if variant.is_null {
            continue;
        }
        idx += 1;

        let name = &variant.name;

        decode_arms.extend(quote! {
            #idx => Self::#name(#types::BinaryDecodable::decode(_stream, _ctx)?),
        });
    }

    if let Some(null_variant) = en.null_variant {
        decode_arms.extend(quote! {
            0u32 => Self::#null_variant,
        });
    }

    Ok(quote! {
        impl #types::BinaryDecodable for #ident {
                        fn decode<S: std::io::Read + ?Sized>(_stream: &mut S, _ctx: &#types::Context<'_>) -> #types::EncodingResult<Self> {
                let disc = <u32 as #types::BinaryDecodable>::decode(_stream, _ctx)?;
                Ok(match disc {
                    #decode_arms
                    _ => return Err(#types::Error::decoding(format!("Unknown discriminant: {disc}"))),
                })
            }
        }
    })
}

pub(super) fn generate_union_binary_encode_impl(en: AdvancedEnum) -> syn::Result<TokenStream> {
    let types = en.attr.types_path()?;
    let ident = en.ident;

    let mut byte_len_arms = quote! {};
    let mut encode_arms = quote! {};

    let mut idx = 0u32;

    for variant in en.variants {
        let name = &variant.name;
        if variant.is_null {
            encode_arms.extend(quote! {
                Self::#name => {
                    #types::BinaryEncodable::encode(&0u32, _stream, _ctx)?;
                }
            });
            byte_len_arms.extend(quote! {
                Self::#name => 0,
            });
            continue;
        }
        idx += 1;

        byte_len_arms.extend(quote! {
            Self::#name(inner) => inner.byte_len(_ctx),
        });

        encode_arms.extend(quote! {
            Self::#name(inner) => {
                #types::BinaryEncodable::encode(&#idx, _stream, _ctx)?;
                #types::BinaryEncodable::encode(inner, _stream, _ctx)?;
            },
        });
    }

    Ok(quote! {
        impl #types::BinaryEncodable for #ident {
                        fn byte_len(&self, _ctx: &#types::Context<'_>) -> usize {
                4usize + match self {
                    #byte_len_arms
                }
            }
                        fn encode<S: std::io::Write + ?Sized>(
                &self,
                _stream: &mut S,
                _ctx: &#types::Context<'_>,
            ) -> #types::EncodingResult<()> {
                match self {
                    #encode_arms
                }
                Ok(())
            }
        }
    })
}
