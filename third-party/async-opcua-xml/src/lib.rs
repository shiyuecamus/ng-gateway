#![warn(missing_docs)]

//! Core utilities for working with various OPC-UA XML schemas.
//!
//! This crate defines methods for decoding.
//!
//! - A subset of the XMLSchema schema in [schema::xml_schema].
//! - XML schema for OPC-UA BSD files in [schema::opc_binary_schema]
//! - XML schema for OPC-UA types defined in XSD files in [schema::opc_ua_types]
//! - XML schema for NodeSet2 files in [schema::ua_node_set]
//!
//! XML parsing is done with the `roxmltree` crate.

use std::borrow::Cow;

use ext::NodeExt;
use roxmltree::Node;

/// XML identity, ordered contents and original source ownership.
pub mod element;
/// Native streaming XML encoding owners.
pub mod encoding;
/// Typed document and schema loading errors.
pub mod error;
mod ext;
/// Expanded XML names and authoritative QName resolution.
pub mod name;
pub mod schema;
mod source;

use error::XmlError;

/// Get a type by loading it from a string containing an XML document.
pub fn from_str<'a, T: XmlLoad<'a>>(data: &'a str) -> Result<T, XmlError> {
    let doc = source::Document::try_from(data)?;
    T::load(&doc.root_element())
}

/// Trait for types that can be loaded from an XML node.
pub trait XmlLoad<'input>: Sized {
    /// Load Self from an XML node.
    fn load(node: &Node<'_, 'input>) -> Result<Self, XmlError>;
}

/// Trait for types that can be loaded from an XML node body.
pub trait FromValue: Sized {
    /// Load Self from the body of a node. `v` is the value being parsed, `attr` and `node` are
    /// given for context and error handling.
    fn from_value(node: &Node<'_, '_>, attr: &str, v: Cow<'_, str>) -> Result<Self, XmlError>;
}

macro_rules! from_int {
    ($ty:ident) => {
        impl FromValue for $ty {
            fn from_value(
                node: &Node<'_, '_>,
                attr: &str,
                v: Cow<'_, str>,
            ) -> Result<Self, XmlError> {
                trim_xml_space(&v)
                    .parse()
                    .map_err(|e| XmlError::parse_int(node, attr, e))
            }
        }
    };
}

from_int!(i64);
from_int!(u64);
from_int!(i32);
from_int!(u32);
from_int!(i16);
from_int!(u16);
from_int!(i8);
from_int!(u8);

impl FromValue for String {
    fn from_value(_node: &Node<'_, '_>, _attr: &str, v: Cow<'_, str>) -> Result<Self, XmlError> {
        Ok(v.into_owned())
    }
}

impl FromValue for f64 {
    fn from_value(node: &Node<'_, '_>, attr: &str, v: Cow<'_, str>) -> Result<Self, XmlError> {
        trim_xml_space(&v)
            .parse()
            .map_err(|e| XmlError::parse_float(node, attr, e))
    }
}

impl FromValue for f32 {
    fn from_value(node: &Node<'_, '_>, attr: &str, v: Cow<'_, str>) -> Result<Self, XmlError> {
        trim_xml_space(&v)
            .parse()
            .map_err(|e| XmlError::parse_float(node, attr, e))
    }
}

impl FromValue for bool {
    fn from_value(node: &Node<'_, '_>, attr: &str, v: Cow<'_, str>) -> Result<Self, XmlError> {
        match trim_xml_space(&v) {
            "1" => Ok(true),
            "0" => Ok(false),
            value => value
                .parse()
                .map_err(|e| XmlError::parse_bool(node, attr, e)),
        }
    }
}

impl<'input, T> XmlLoad<'input> for T
where
    T: FromValue + Default,
{
    fn load(node: &Node<'_, 'input>) -> Result<Self, XmlError> {
        let content = match node.try_contents() {
            Ok(content) => content,
            Err(error) if matches!(error.error, error::XmlErrorInner::MissingContent) => {
                Cow::Borrowed("")
            }
            Err(error) => return Err(error),
        };
        T::from_value(node, "content", content)
    }
}

/// Apply XML's four-character whitespace policy to typed lexical values.
pub(crate) fn trim_xml_space(value: &str) -> &str {
    value.trim_matches(|character| matches!(character, ' ' | '\t' | '\r' | '\n'))
}
