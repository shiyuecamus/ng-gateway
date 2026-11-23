//! Checked event identities, field namespace declarations and actual owner paths.
use crate::utils::{expect_struct, ItemAttr, StructItem};
use base64::Engine;
use std::str::FromStr;
use syn::{parse::Parse, DeriveInput, Ident, LitStr, Path, Token, Type};
use uuid::Uuid;

/// Exact compile-time namespace identity; no URL normalization changes its equality.
#[derive(Debug, Clone)]
pub(super) struct NamespaceUri(String);
impl NamespaceUri {
    pub(super) fn as_str(&self) -> &str {
        &self.0
    }
}
impl TryFrom<LitStr> for NamespaceUri {
    type Error = syn::Error;
    fn try_from(literal: LitStr) -> Result<Self, Self::Error> {
        let value = literal.value();
        if value.len() > 4096 || iri_string::types::UriStr::new(&value).is_err() {
            return Err(syn::Error::new_spanned(
                literal,
                "namespace must be an absolute URI of at most4096 bytes",
            ));
        }
        Ok(Self(value))
    }
}

#[derive(Default, Debug)]
pub(super) struct EventFieldAttribute {
    pub ignore: bool,
    pub rename: Option<String>,
    pub placeholder: bool,
    pub namespace: Option<NamespaceUri>,
    duplicate: bool,
}
impl EventFieldAttribute {
    pub(super) fn validate(&self, field: &Ident) -> syn::Result<()> {
        if self.duplicate {
            return Err(syn::Error::new_spanned(
                field,
                "duplicate event field attribute",
            ));
        }
        if self.ignore && (self.rename.is_some() || self.namespace.is_some() || self.placeholder) {
            return Err(syn::Error::new_spanned(
                field,
                "ignored event field cannot declare a name, namespace or placeholder",
            ));
        }
        Ok(())
    }
    pub(super) fn is_implicit(&self) -> bool {
        !self.ignore && self.rename.is_none() && self.namespace.is_none() && !self.placeholder
    }
}
impl Parse for EventFieldAttribute {
    fn parse(input: syn::parse::ParseStream) -> syn::Result<Self> {
        let mut value = Self::default();
        while !input.is_empty() {
            let key: Ident = input.parse()?;
            match key.to_string().as_str() {
                "ignore" => {
                    if value.ignore {
                        return Err(syn::Error::new_spanned(key, "duplicate ignore"));
                    }
                    value.ignore = true;
                }
                "placeholder" => {
                    if value.placeholder {
                        return Err(syn::Error::new_spanned(key, "duplicate placeholder"));
                    }
                    value.placeholder = true;
                }
                "rename" => {
                    if value.rename.is_some() {
                        return Err(syn::Error::new_spanned(key, "duplicate rename"));
                    }
                    input.parse::<Token![=]>()?;
                    let literal: LitStr = input.parse()?;
                    let name = literal.value();
                    if name.is_empty()
                        || name.chars().count() > 512
                        || name.chars().any(char::is_control)
                    {
                        return Err(syn::Error::new_spanned(
                            literal,
                            "event BrowseName requires1..512 non-control characters",
                        ));
                    }
                    value.rename = Some(name);
                }
                "namespace" => {
                    if value.namespace.is_some() {
                        return Err(syn::Error::new_spanned(key, "duplicate namespace"));
                    }
                    input.parse::<Token![=]>()?;
                    value.namespace = Some(NamespaceUri::try_from(input.parse::<LitStr>()?)?);
                }
                _ => {
                    return Err(syn::Error::new_spanned(
                        key,
                        "unknown event field attribute",
                    ))
                }
            }
            if input.is_empty() {
                break;
            }
            input.parse::<Token![,]>()?;
        }
        Ok(value)
    }
}
impl ItemAttr for EventFieldAttribute {
    fn combine(&mut self, other: Self) {
        self.duplicate |= other.duplicate
            || (self.ignore && other.ignore)
            || (self.placeholder && other.placeholder);
        self.ignore |= other.ignore;
        self.placeholder |= other.placeholder;
        if other.rename.is_some() {
            self.duplicate |= self.rename.is_some();
            self.rename = other.rename;
        }
        if other.namespace.is_some() {
            self.duplicate |= self.namespace.is_some();
            self.namespace = other.namespace;
        }
    }
}

#[derive(Debug)]
pub(super) enum Identifier {
    Number(u32),
    String(String),
    Guid(Uuid),
    ByteString(Vec<u8>),
}
impl FromStr for Identifier {
    type Err = &'static str;
    fn from_str(text: &str) -> Result<Self, Self::Err> {
        let (kind, value) = text
            .split_once('=')
            .ok_or("identifier must use i=, s=, g= or b=")?;
        match kind {
            "i" => {
                if !value.bytes().all(|byte| byte.is_ascii_digit()) {
                    return Err("numeric identifier must be unsigned ASCII decimal");
                }
                Ok(Self::Number(if value.is_empty() {
                    0
                } else {
                    value
                        .parse()
                        .map_err(|_| "numeric identifier exceeds UInt32")?
                }))
            }
            "s" => {
                if value.chars().count() > 4096 || value.chars().any(char::is_control) {
                    return Err("String identifier exceeds4096 characters or contains controls");
                }
                Ok(Self::String(value.to_owned()))
            }
            "g" => {
                if value.len() != 36
                    || !value.bytes().enumerate().all(|(i, b)| {
                        if matches!(i, 8 | 13 | 18 | 23) {
                            b == b'-'
                        } else {
                            b.is_ascii_hexdigit()
                        }
                    })
                {
                    return Err("GUID identifier requires8-4-4-4-12 hex");
                }
                Ok(Self::Guid(
                    Uuid::parse_str(value).map_err(|_| "invalid GUID identifier")?,
                ))
            }
            "b" => {
                if value.len() > 4096usize.div_ceil(3) * 4 {
                    return Err("Opaque identifier exceeds4096 bytes");
                }
                let mut bytes = [0u8; 4098];
                let size = base64::engine::general_purpose::STANDARD
                    .decode_slice(value, &mut bytes)
                    .map_err(|_| "invalid Opaque identifier base64")?;
                if size > 4096 {
                    return Err("Opaque identifier exceeds4096 bytes");
                }
                let mut owned = Vec::new();
                owned
                    .try_reserve_exact(size)
                    .map_err(|_| "Opaque identifier allocation refused")?;
                owned.extend_from_slice(&bytes[..size]);
                Ok(Self::ByteString(owned))
            }
            _ => Err("identifier must use i=, s=, g= or b="),
        }
    }
}

#[derive(Default)]
pub(super) struct EventAttribute {
    pub identifier: Option<Identifier>,
    pub namespace: Option<NamespaceUri>,
    pub base_type: Option<Type>,
    /// Only actual internal owner derives override the canonical external nodes crate.
    pub nodes: Option<Path>,
    duplicate: bool,
}
impl Parse for EventAttribute {
    fn parse(input: syn::parse::ParseStream) -> syn::Result<Self> {
        let mut value = Self::default();
        while !input.is_empty() {
            let key: Ident = input.parse()?;
            input.parse::<Token![=]>()?;
            match key.to_string().as_str() {
                "identifier" => {
                    if value.identifier.is_some() {
                        return Err(syn::Error::new_spanned(key, "duplicate identifier"));
                    }
                    let literal: LitStr = input.parse()?;
                    value.identifier = Some(
                        Identifier::from_str(&literal.value())
                            .map_err(|e| syn::Error::new_spanned(literal, e))?,
                    );
                }
                "namespace" => {
                    if value.namespace.is_some() {
                        return Err(syn::Error::new_spanned(key, "duplicate namespace"));
                    }
                    value.namespace = Some(NamespaceUri::try_from(input.parse::<LitStr>()?)?);
                }
                "nodes" => {
                    if value.nodes.is_some() {
                        return Err(syn::Error::new_spanned(key, "duplicate nodes owner"));
                    }
                    value.nodes = Some(input.parse()?);
                }
                _ => return Err(syn::Error::new_spanned(key, "unknown event attribute")),
            }
            if input.is_empty() {
                break;
            }
            input.parse::<Token![,]>()?;
        }
        Ok(value)
    }
}
impl ItemAttr for EventAttribute {
    fn combine(&mut self, other: Self) {
        self.duplicate |= other.duplicate;
        if other.identifier.is_some() {
            self.duplicate |= self.identifier.is_some();
            self.identifier = other.identifier;
        }
        if other.namespace.is_some() {
            self.duplicate |= self.namespace.is_some();
            self.namespace = other.namespace;
        }
        if other.nodes.is_some() {
            self.duplicate |= self.nodes.is_some();
            self.nodes = other.nodes;
        }
    }
}
pub(crate) type EventStruct = StructItem<EventFieldAttribute, EventAttribute>;
pub(crate) fn parse_event_struct(input: DeriveInput) -> syn::Result<EventStruct> {
    let mut event = EventStruct::from_input(expect_struct(input.data)?, input.attrs, input.ident)?;
    if event.attribute.duplicate {
        return Err(syn::Error::new_spanned(
            &event.ident,
            "duplicate event attribute",
        ));
    }
    for field in &event.fields {
        field.attr.validate(&field.ident)?;
        if field.ident == "own_namespace_index" {
            return Err(syn::Error::new_spanned(&field.ident,"own_namespace_index was removed; the actual event type and original TypeTree own namespace identity"));
        }
        if field.ident == "base" {
            if !field.attr.is_implicit() {
                return Err(syn::Error::new_spanned(
                    &field.ident,
                    "event base must be an unmodified Event field",
                ));
            }
            event.attribute.base_type = Some(field.typ.clone());
        }
    }
    if event.attribute.base_type.is_none() {
        return Err(syn::Error::new_spanned(
            &event.ident,
            "event requires a base field implementing Event",
        ));
    }
    let standard = event
        .attribute
        .namespace
        .as_ref()
        .is_none_or(|uri| uri.as_str() == "http://opcfoundation.org/UA/");
    if standard
        && event
            .attribute
            .identifier
            .as_ref()
            .is_some_and(|id| match id {
                Identifier::Number(n) => *n == 0,
                Identifier::String(s) => s.is_empty(),
                Identifier::Guid(g) => g.is_nil(),
                Identifier::ByteString(b) => b.is_empty(),
            })
    {
        return Err(syn::Error::new_spanned(
            &event.ident,
            "event type declaration cannot use a null NodeId",
        ));
    }
    Ok(event)
}

#[cfg(test)]
mod tests {
    use super::{parse_event_struct, EventFieldAttribute, Identifier};
    use std::str::FromStr;
    #[test]
    fn identifiers_are_utf8_safe_bounded_and_preserve_all_standard_kinds() {
        for text in [
            "水",
            "i=+1",
            "i=4294967296",
            "s=A\tB",
            "g=09087e758e5e499b954ff2a9603db28a",
            "o=AQID",
            "b=!!!!",
        ] {
            assert!(Identifier::from_str(text).is_err(), "{text}");
        }
        assert!(matches!(
            Identifier::from_str("i="),
            Ok(Identifier::Number(0))
        ));
        assert!(
            matches!(Identifier::from_str("b=AQID"),Ok(Identifier::ByteString(bytes))if bytes==[1,2,3])
        );
        assert!(Identifier::from_str(&format!("s={}", "水".repeat(4096))).is_ok());
        assert!(Identifier::from_str(&format!("s={}", "水".repeat(4097))).is_err());
        assert!(Identifier::from_str("g=09087e75-8e5e-499b-954f-f2a9603db28a").is_ok());
    }
    #[test]
    fn namespace_metadata_and_duplicate_attributes_are_checked() {
        assert!(
            syn::parse_str::<EventFieldAttribute>("namespace=\"urn:source\",rename=\"Name\"")
                .is_ok()
        );
        for text in [
            "namespace=\"relative\"",
            "namespace=\"urn:A\",namespace=\"urn:B\"",
            "rename=\"\"",
            "rename=\"A\",rename=\"B\"",
        ] {
            assert!(syn::parse_str::<EventFieldAttribute>(text).is_err());
        }
        let input = syn::parse_quote! {#[opcua(identifier="i=1")]#[opcua(identifier="i=2")]struct Duplicate{base:Base}};
        assert!(parse_event_struct(input).is_err());
        let input = syn::parse_quote! {#[opcua(identifier="i=1")]#[opcua(namespace="urn:A")]struct Split{base:Base}};
        assert!(parse_event_struct(input).is_ok());
    }
}
