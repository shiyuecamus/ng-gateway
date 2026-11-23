//! Expanded XML names and namespace-authoritative lexical QName resolution.

use std::borrow::Cow;

use roxmltree::Node;
use thiserror::Error;

use crate::{error::XmlError, FromValue};

/// Borrowed expanded identity; an empty namespace denotes no namespace.
#[derive(Clone, Copy, Debug)]
pub struct XmlName<'a> {
    /// Exact namespace URI, absent for an unqualified name.
    pub namespace: Option<&'a str>,
    /// Local XML name.
    pub local: &'a str,
}

impl PartialEq for XmlName<'_> {
    fn eq(&self, other: &Self) -> bool {
        self.local == other.local
            && self.namespace.filter(|uri| !uri.is_empty())
                == other.namespace.filter(|uri| !uri.is_empty())
    }
}

impl Eq for XmlName<'_> {}

/// Invalid lexical XML name.
#[derive(Clone, Copy, Debug, Error)]
#[error("invalid XML NCName")]
pub struct NameError;

/// Borrowed lexical QName whose prefix and local part satisfy the XML1.0 NCName grammar.
#[derive(Clone, Copy, Debug)]
pub struct LexicalQName<'a> {
    prefix: Option<&'a str>,
    local: &'a str,
}

impl<'a> TryFrom<&'a str> for LexicalQName<'a> {
    type Error = NameError;
    fn try_from(value: &'a str) -> Result<Self, Self::Error> {
        let (prefix, local) = match value.split_once(':') {
            Some((prefix, local)) if ncname(prefix) => (Some(prefix), local),
            Some(_) => return Err(NameError),
            None => (None, value),
        };
        if !ncname(local) {
            return Err(NameError);
        }
        Ok(Self { prefix, local })
    }
}

impl<'a> TryFrom<&'a [u8]> for LexicalQName<'a> {
    type Error = NameError;
    fn try_from(value: &'a [u8]) -> Result<Self, Self::Error> {
        Self::try_from(std::str::from_utf8(value).map_err(|_| NameError)?)
    }
}

/// Owned expanded QName; lexical prefixes are resolved before this value is stored.
#[derive(Clone, Debug, Hash, PartialEq, Eq)]
pub struct QName {
    namespace: Option<Box<str>>,
    local: Box<str>,
}

impl QName {
    /// Construct a declaration identity after checking its NCName.
    pub fn new(namespace: Option<&str>, local: &str) -> Result<Self, NameError> {
        if !ncname(local) {
            return Err(NameError);
        }
        Ok(Self {
            namespace: namespace.filter(|uri| !uri.is_empty()).map(Box::from),
            local: local.into(),
        })
    }

    /// Resolve a lexical QName using this exact source node's namespace authority.
    pub fn resolve(node: &Node<'_, '_>, lexical: &str) -> Result<Self, XmlError> {
        let lexical = crate::trim_xml_space(lexical);
        let LexicalQName { prefix, local } = LexicalQName::try_from(lexical)
            .map_err(|_| XmlError::other(node, "invalid XML QName"))?;
        let namespace = if prefix == Some("xml") {
            Some("http://www.w3.org/XML/1998/namespace")
        } else {
            let namespace = node.lookup_namespace_uri(prefix);
            if prefix.is_some() && namespace.is_none_or(str::is_empty) {
                return Err(XmlError::other(node, "undeclared XML QName prefix"));
            }
            namespace
        };
        Ok(Self {
            namespace: namespace.filter(|uri| !uri.is_empty()).map(Box::from),
            local: local.into(),
        })
    }

    /// Borrow the exact namespace URI.
    pub fn namespace(&self) -> Option<&str> {
        self.namespace.as_deref()
    }

    /// Borrow the validated local name.
    pub fn local(&self) -> &str {
        &self.local
    }
}

impl<'a> From<&'a QName> for XmlName<'a> {
    fn from(name: &'a QName) -> Self {
        Self {
            namespace: name.namespace(),
            local: name.local(),
        }
    }
}

impl FromValue for QName {
    fn from_value(
        node: &Node<'_, '_>,
        _attribute: &str,
        value: Cow<'_, str>,
    ) -> Result<Self, XmlError> {
        Self::resolve(node, &value)
    }
}

/// Check the XML1.0 NCName grammar; a prefix separator is never part of a local name.
fn ncname(name: &str) -> bool {
    let mut characters = name.chars();
    characters.next().is_some_and(name_start)
        && characters.all(|character| {
            name_start(character)
                || matches!(character,
            '-' | '.' | '0'..='9' | '\u{B7}' | '\u{300}'..='\u{36F}' | '\u{203F}'..='\u{2040}')
        })
}

/// XML1.0 NameStartChar excluding the namespace separator.
fn name_start(character: char) -> bool {
    matches!(character,
        '_' | 'A'..='Z' | 'a'..='z'
        | '\u{C0}'..='\u{D6}' | '\u{D8}'..='\u{F6}' | '\u{F8}'..='\u{2FF}'
        | '\u{370}'..='\u{37D}' | '\u{37F}'..='\u{1FFF}' | '\u{200C}'..='\u{200D}'
        | '\u{2070}'..='\u{218F}' | '\u{2C00}'..='\u{2FEF}' | '\u{3001}'..='\u{D7FF}'
        | '\u{F900}'..='\u{FDCF}' | '\u{FDF0}'..='\u{FFFD}' | '\u{10000}'..='\u{EFFFF}')
}
