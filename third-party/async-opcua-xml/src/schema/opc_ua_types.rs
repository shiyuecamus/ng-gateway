//! Definition of types for representing values in a NodeSet2 file.
//!
//! These use a slightly different schema than similar fields in the rest of the file.

use crate::element::XmlElement;

use chrono::Utc;
use roxmltree::Node;
use uuid::Uuid;

use crate::{
    ext::{
        children_of_type, children_with_name, first_child_of_type, first_child_with_name_opt,
        value_from_contents_opt,
    },
    XmlError, XmlLoad,
};
/// Owned XML element, simplified greatly.

#[derive(Debug)]
/// Variant as defined in a NodeSet2 file.
pub enum Variant {
    /// Boolean
    Boolean(bool),
    /// List of boolean
    ListOfBoolean(Vec<bool>),
    /// Signed byte
    SByte(i8),
    /// List of signed bytes
    ListOfSByte(Vec<i8>),
    /// Byte
    Byte(u8),
    /// List of bytes
    ListOfByte(Vec<u8>),
    /// Signed 16 bit int
    Int16(i16),
    /// List of signed 16 bit ints
    ListOfInt16(Vec<i16>),
    /// Unsigned 16 bit int
    UInt16(u16),
    /// List of unsigned 16 bit ints
    ListOfUInt16(Vec<u16>),
    /// Signed 32 bit int
    Int32(i32),
    /// List of signed 32 bit ints
    ListOfInt32(Vec<i32>),
    /// Unsigned 32 bit int
    UInt32(u32),
    /// List of unsigned 32 bit ints
    ListOfUInt32(Vec<u32>),
    /// Signed 64 bit int
    Int64(i64),
    /// List of signed 64 bit ints
    ListOfInt64(Vec<i64>),
    /// Unsigned 64 bit int
    UInt64(u64),
    /// List of unsigned 64 bit ints
    ListOfUInt64(Vec<u64>),
    /// 32 bit floating point number
    Float(f32),
    /// List of 32 bit floating point numbers
    ListOfFloat(Vec<f32>),
    /// 64 bit floating point number.
    Double(f64),
    /// List of 64 bit floating point numbers.
    ListOfDouble(Vec<f64>),
    /// String
    String(String),
    /// List of strings
    ListOfString(Vec<String>),
    /// DateTime
    DateTime(chrono::DateTime<Utc>),
    /// List of DateTimes
    ListOfDateTime(Vec<chrono::DateTime<Utc>>),
    /// GUID
    Guid(uuid::Uuid),
    /// List of GUIDs
    ListOfGuid(Vec<uuid::Uuid>),
    /// ByteString
    ByteString(String),
    /// List of ByteStrings
    ListOfByteString(Vec<String>),
    /// XmlElement
    XmlElement(Vec<XmlElement>),
    /// List of XmlElements
    ListOfXmlElement(Vec<Vec<XmlElement>>),
    /// QualifiedName
    QualifiedName(QualifiedName),
    /// List of QualifiedNames
    ListOfQualifiedName(Vec<QualifiedName>),
    /// LocalizedText
    LocalizedText(LocalizedText),
    /// List of LocalizedTexts
    ListOfLocalizedText(Vec<LocalizedText>),
    /// NodeId
    NodeId(NodeId),
    /// List of NodeIds
    ListOfNodeId(Vec<NodeId>),
    /// ExpandedNodeId
    ExpandedNodeId(NodeId),
    /// List of ExpandedNodeIds
    ListOfExpandedNodeId(Vec<NodeId>),
    /// ExtensionObject
    ExtensionObject(ExtensionObject),
    /// List of ExtensionObjects
    ListOfExtensionObject(Vec<ExtensionObject>),
    /// Variant
    Variant(Box<Variant>),
    /// List of Variants
    ListOfVariant(Vec<Variant>),
    /// StatusCode
    StatusCode(StatusCode),
    /// List of StatusCodes
    ListOfStatusCode(Vec<StatusCode>),
}

impl<'input> XmlLoad<'input> for Variant {
    fn load(node: &Node<'_, 'input>) -> Result<Self, XmlError> {
        Ok(match node.tag_name().name() {
            "Boolean" => Variant::Boolean(XmlLoad::load(node)?),
            "ListOfBoolean" => Variant::ListOfBoolean(children_with_name(node, "Boolean")?),
            "SByte" => Variant::SByte(XmlLoad::load(node)?),
            "ListOfSByte" => Variant::ListOfSByte(children_with_name(node, "SByte")?),
            "Byte" => Variant::Byte(XmlLoad::load(node)?),
            "ListOfByte" => Variant::ListOfByte(children_with_name(node, "Byte")?),
            "Int16" => Variant::Int16(XmlLoad::load(node)?),
            "ListOfInt16" => Variant::ListOfInt16(children_with_name(node, "Int16")?),
            "UInt16" => Variant::UInt16(XmlLoad::load(node)?),
            "ListOfUInt16" => Variant::ListOfUInt16(children_with_name(node, "UInt16")?),
            "Int32" => Variant::Int32(XmlLoad::load(node)?),
            "ListOfInt32" => Variant::ListOfInt32(children_with_name(node, "Int32")?),
            "UInt32" => Variant::UInt32(XmlLoad::load(node)?),
            "ListOfUInt32" => Variant::ListOfUInt32(children_with_name(node, "UInt32")?),
            "Int64" => Variant::Int64(XmlLoad::load(node)?),
            "ListOfInt64" => Variant::ListOfInt64(children_with_name(node, "Int64")?),
            "UInt64" => Variant::UInt64(XmlLoad::load(node)?),
            "ListOfUInt64" => Variant::ListOfUInt64(children_with_name(node, "UInt64")?),
            "Float" => Variant::Float(XmlLoad::load(node)?),
            "ListOfFloat" => Variant::ListOfFloat(children_with_name(node, "Float")?),
            "Double" => Variant::Double(XmlLoad::load(node)?),
            "ListOfDouble" => Variant::ListOfDouble(children_with_name(node, "Double")?),
            "String" => Variant::String(value_from_contents_opt(node)?.unwrap_or_default()),
            "ListOfString" => Variant::ListOfString(children_with_name(node, "String")?),
            "DateTime" => Variant::DateTime(XmlLoad::load(node)?),
            "ListOfDateTime" => Variant::ListOfDateTime(children_with_name(node, "DateTime")?),
            "Guid" => Variant::Guid(XmlLoad::load(node)?),
            "ListOfGuid" => Variant::ListOfGuid(children_with_name(node, "Guid")?),
            "ByteString" => Variant::ByteString(XmlLoad::load(node)?),
            "ListOfByteString" => {
                Variant::ListOfByteString(children_with_name(node, "ByteString")?)
            }
            "XmlElement" => Variant::XmlElement(children_of_type(node)?),
            "ListOfXmlElement" => Variant::ListOfXmlElement(
                node.children()
                    .filter(|n| n.tag_name().name() == "XmlElement")
                    .map(|n| children_of_type(&n))
                    .collect::<Result<Vec<_>, _>>()?,
            ),
            "QualifiedName" => Variant::QualifiedName(XmlLoad::load(node)?),
            "ListOfQualifiedName" => {
                Variant::ListOfQualifiedName(children_with_name(node, "QualifiedName")?)
            }
            "LocalizedText" => Variant::LocalizedText(XmlLoad::load(node)?),
            "ListOfLocalizedText" => {
                Variant::ListOfLocalizedText(children_with_name(node, "LocalizedText")?)
            }
            "NodeId" => Variant::NodeId(XmlLoad::load(node)?),
            "ListOfNodeId" => Variant::ListOfNodeId(children_with_name(node, "NodeId")?),
            "ExpandedNodeId" => Variant::ExpandedNodeId(XmlLoad::load(node)?),
            "ListOfExpandedNodeId" => {
                Variant::ListOfExpandedNodeId(children_with_name(node, "ExpandedNodeId")?)
            }
            "ExtensionObject" => Variant::ExtensionObject(XmlLoad::load(node)?),
            "ListOfExtensionObject" => {
                Variant::ListOfExtensionObject(children_with_name(node, "ExtensionObject")?)
            }
            "Variant" => Variant::Variant(Box::new(XmlLoad::load(node)?)),
            "ListOfVariant" => Variant::ListOfVariant(children_with_name(node, "Variant")?),
            "StatusCode" => Variant::StatusCode(XmlLoad::load(node)?),
            "ListOfStatusCode" => {
                Variant::ListOfStatusCode(children_with_name(node, "StatusCode")?)
            }
            r => return Err(XmlError::other(node, &format!("Unknown variant type: {r}"))),
        })
    }
}

impl<'input> XmlLoad<'input> for uuid::Uuid {
    fn load(node: &Node<'_, 'input>) -> Result<Self, XmlError> {
        let Some(content): Option<String> = first_child_with_name_opt(node, "String")? else {
            return Ok(Uuid::nil());
        };

        Uuid::try_parse(&content).map_err(|e| XmlError::parse_uuid(node, "content", e))
    }
}

#[derive(Debug)]
/// Node ID as defined in a data type.
pub struct NodeId {
    /// Node ID identifier or alias.
    pub identifier: Option<String>,
}

impl<'input> XmlLoad<'input> for NodeId {
    fn load(node: &roxmltree::Node<'_, 'input>) -> Result<Self, crate::XmlError> {
        Ok(Self {
            identifier: first_child_with_name_opt(node, "Identifier")?,
        })
    }
}

#[derive(Debug)]
/// Status code.
pub struct StatusCode {
    /// Status code numeric value.
    pub code: u32,
}

impl<'input> XmlLoad<'input> for StatusCode {
    fn load(node: &roxmltree::Node<'_, 'input>) -> Result<Self, crate::XmlError> {
        Ok(Self {
            code: first_child_with_name_opt(node, "Code")?.unwrap_or(0),
        })
    }
}

impl<'input> XmlLoad<'input> for Option<XmlElement> {
    fn load(node: &Node<'_, 'input>) -> Result<Self, XmlError> {
        if !node.is_element() {
            return Ok(None);
        }
        XmlElement::try_from(*node).map(Some)
    }
}

#[derive(Debug)]
/// Qualified name in an OPC-UA type.
pub struct QualifiedName {
    /// Namespace index, defaults to 0.
    pub namespace_index: Option<u16>,
    /// Qualified name value.
    pub name: Option<String>,
}

impl<'input> XmlLoad<'input> for QualifiedName {
    fn load(node: &Node<'_, 'input>) -> Result<Self, XmlError> {
        Ok(Self {
            namespace_index: first_child_with_name_opt(node, "NamespaceIndex")?,
            name: first_child_with_name_opt(node, "Name")?,
        })
    }
}

#[derive(Debug)]
/// Localized text in an OPC-UA type.
pub struct LocalizedText {
    /// Locale.
    pub locale: Option<String>,
    /// Body.
    pub text: Option<String>,
}

impl<'input> XmlLoad<'input> for LocalizedText {
    fn load(node: &Node<'_, 'input>) -> Result<Self, XmlError> {
        Ok(Self {
            locale: first_child_with_name_opt(node, "Locale")?,
            text: first_child_with_name_opt(node, "Text")?,
        })
    }
}

#[derive(Debug)]
/// Body of an extension object.
pub struct ExtensionObjectBody {
    /// Raw extension object body, just an XML node.
    pub data: Option<XmlElement>,
}

impl<'input> XmlLoad<'input> for ExtensionObjectBody {
    fn load(node: &Node<'_, 'input>) -> Result<Self, XmlError> {
        Ok(Self {
            data: first_child_of_type(node)?,
        })
    }
}

#[derive(Debug)]
/// Extension object, containing some custom type resolved later.
pub struct ExtensionObject {
    /// Extension object type ID.
    pub type_id: Option<NodeId>,
    /// Extension object body.
    pub body: Option<ExtensionObjectBody>,
}

impl<'input> XmlLoad<'input> for ExtensionObject {
    fn load(node: &Node<'_, 'input>) -> Result<Self, XmlError> {
        Ok(Self {
            type_id: first_child_with_name_opt(node, "TypeId")?,
            body: first_child_with_name_opt(node, "Body")?,
        })
    }
}
