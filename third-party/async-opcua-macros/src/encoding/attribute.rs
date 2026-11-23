use proc_macro2::Span;
use syn::{parse::Parse, spanned::Spanned, Ident, LitStr, Path, Token};

use crate::utils::ItemAttr;

#[derive(Debug, Default)]
pub(crate) struct EncodingFieldAttribute {
    pub rename: Option<String>,
    pub ignore: bool,
    pub no_default: bool,
    pub optional: bool,
}

impl Parse for EncodingFieldAttribute {
    fn parse(input: syn::parse::ParseStream) -> syn::Result<Self> {
        let mut slf = Self::default();

        loop {
            let ident: Ident = input.parse()?;
            match ident.to_string().as_str() {
                "rename" => {
                    input.parse::<Token![=]>()?;
                    let val: LitStr = input.parse()?;
                    slf.rename = Some(val.value());
                }
                "ignore" => {
                    slf.ignore = true;
                }
                "no_default" => {
                    slf.no_default = true;
                }
                "optional" => {
                    slf.optional = true;
                }
                _ => return Err(syn::Error::new_spanned(ident, "Unknown attribute value")),
            }
            if !input.peek(Token![,]) {
                break;
            }
            input.parse::<Token![,]>()?;
        }
        Ok(slf)
    }
}

impl ItemAttr for EncodingFieldAttribute {
    fn combine(&mut self, other: Self) {
        self.rename = other.rename;
        self.ignore |= other.ignore;
        self.no_default |= other.no_default;
        self.optional |= other.optional;
    }
}

#[derive(Debug, Default)]
pub(crate) struct EncodingVariantAttribute {
    pub rename: Option<String>,
    pub default: bool,
}

impl ItemAttr for EncodingVariantAttribute {
    fn combine(&mut self, other: Self) {
        self.rename = other.rename;
        self.default |= other.default;
    }
}

impl Parse for EncodingVariantAttribute {
    fn parse(input: syn::parse::ParseStream) -> syn::Result<Self> {
        let mut slf = Self::default();

        loop {
            let ident: Ident = input.parse()?;
            match ident.to_string().as_str() {
                "rename" => {
                    input.parse::<Token![=]>()?;
                    let val: LitStr = input.parse()?;
                    slf.rename = Some(val.value());
                }
                "default" => {
                    slf.default = true;
                }
                _ => return Err(syn::Error::new_spanned(ident, "Unknown attribute value")),
            }
            if !input.peek(Token![,]) {
                break;
            }
            input.parse::<Token![,]>()?;
        }
        Ok(slf)
    }
}

#[derive(Default)]
pub(crate) struct EncodingItemAttribute {
    /// Explicit schema item name, independent of its Rust projection.
    pub(crate) rename: Option<String>,
    /// Checked actual types owner for self, foreign and renamed consumers.
    pub(crate) types: Option<Path>,
    /// Checked proc-macro owner, independent of the runtime types library target.
    pub(crate) macros: Option<Path>,
    /// Multiple item attributes cannot silently replace a previously selected owner.
    duplicate_owner: Option<Span>,
    duplicate_macros: Option<Span>,
    /// Ambiguous item names fail before any encoding implementation is emitted.
    duplicate_rename: Option<Span>,
}

impl std::fmt::Debug for EncodingItemAttribute {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("EncodingItemAttribute")
            .field("rename", &self.rename)
            .field("has_types_owner", &self.types.is_some())
            .field("has_macros_owner", &self.macros.is_some())
            .finish_non_exhaustive()
    }
}

impl ItemAttr for EncodingItemAttribute {
    fn combine(&mut self, other: Self) {
        if let Some(types) = other.types {
            if self.types.is_some() {
                self.duplicate_owner = Some(types.span());
            } else {
                self.types = Some(types);
            }
        }
        if let Some(macros) = other.macros {
            if self.macros.is_some() {
                self.duplicate_macros = Some(macros.span());
            } else {
                self.macros = Some(macros);
            }
        }
        if let Some(rename) = other.rename {
            if self.rename.is_some() {
                self.duplicate_rename = Some(Span::call_site());
            } else {
                self.rename = Some(rename);
            }
        }
    }
}

impl EncodingItemAttribute {
    fn validate(&self) -> syn::Result<()> {
        if let Some(span) = self.duplicate_owner {
            return Err(syn::Error::new(
                span,
                "Encoding types owner is specified more than once",
            ));
        }
        if let Some(span) = self.duplicate_rename {
            return Err(syn::Error::new(
                span,
                "Encoding item rename is specified more than once",
            ));
        }
        if let Some(span) = self.duplicate_macros {
            return Err(syn::Error::new(
                span,
                "Encoding macros owner is specified more than once",
            ));
        }
        Ok(())
    }

    /// Select one real crate/module path without introducing a generated facade.
    pub(crate) fn types_path(&self) -> syn::Result<Path> {
        self.validate()?;
        Ok(self
            .types
            .clone()
            .unwrap_or_else(|| syn::parse_quote!(::opcua_types)))
    }

    /// Expanded derive attributes resolve the real proc-macro crate directly.
    pub(crate) fn macros_path(&self) -> syn::Result<Path> {
        self.validate()?;
        Ok(self
            .macros
            .clone()
            .unwrap_or_else(|| syn::parse_quote!(::opcua_macros)))
    }
}

impl Parse for EncodingItemAttribute {
    fn parse(input: syn::parse::ParseStream) -> syn::Result<Self> {
        let mut slf = Self::default();

        loop {
            let ident: Ident = input.parse()?;
            match ident.to_string().as_str() {
                "rename" => {
                    if slf.rename.is_some() {
                        return Err(syn::Error::new_spanned(
                            ident,
                            "Duplicate encoding item rename",
                        ));
                    }
                    input.parse::<Token![=]>()?;
                    let val: LitStr = input.parse()?;
                    slf.rename = Some(val.value());
                }
                "types" => {
                    if slf.types.is_some() {
                        return Err(syn::Error::new_spanned(
                            ident,
                            "Duplicate encoding types owner",
                        ));
                    }
                    input.parse::<Token![=]>()?;
                    slf.types = Some(input.call(Path::parse_mod_style)?);
                }
                "macros" => {
                    if slf.macros.is_some() {
                        return Err(syn::Error::new_spanned(
                            ident,
                            "Duplicate encoding macros owner",
                        ));
                    }
                    input.parse::<Token![=]>()?;
                    slf.macros = Some(input.call(Path::parse_mod_style)?);
                }
                _ => return Err(syn::Error::new_spanned(ident, "Unknown attribute value")),
            }
            if !input.peek(Token![,]) {
                break;
            }
            input.parse::<Token![,]>()?;
        }
        Ok(slf)
    }
}
