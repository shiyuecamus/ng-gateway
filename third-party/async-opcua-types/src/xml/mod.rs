//! Enabled with the "xml" feature.
//!
//! Core utilities for working with decoding OPC UA types from NodeSet2 XML files.

mod builtins;
/// Runtime XML codec traits and contextful read/write behavior.
pub mod encoding;

pub use encoding::{from_bytes, to_bytes, to_string};

use crate::{Context, EncodingResult, Error};

use std::io::{Cursor, Read};

use opcua_xml::element::XmlElement;

use crate::namespaces::mapper::UninitializedIndex;
use crate::{
    admission::{
        buffer::{ByteBuffer, StagedVec},
        DecodeScope, Decoded,
    },
    array::{values::Values, Array},
    extension_object::ExtensionObject,
};
use crate::{
    ByteString, DateTime, ExpandedNodeId, Guid, LocalizedText, NodeId, QualifiedName, StatusCode,
    UAString, Variant,
};

impl From<UninitializedIndex> for Error {
    fn from(value: UninitializedIndex) -> Self {
        Self::decoding(format!("Uninitialized index {}", value.0))
    }
}

fn mk_node_id(node_id: &opc_ua_types::NodeId, ctx: &Context<'_>) -> Result<NodeId, Error> {
    let Some(idf) = &node_id.identifier else {
        return Ok(NodeId::null());
    };
    let scope = ctx.options().allocation.ok_or_else(|| {
        Error::new(
            StatusCode::BadInternalError,
            "NodeSet value parser requires its retained scope",
        )
    })?;
    let mut parsed = NodeId::parse_scoped(ctx.resolve_alias(idf), scope, ctx.options())?;
    parsed.namespace = ctx.resolve_namespace_index(parsed.namespace)?;
    Ok(parsed)
}

use {
    opcua_xml::schema::opc_ua_types, opcua_xml::schema::opc_ua_types::Variant as XmlVariant,
    quick_xml::events::Event,
};

/// Retain a copied start-tag name only for the actual loader call that borrows it.
pub(crate) fn enter_first_tag(
    stream: &mut opcua_xml::encoding::reader::XmlStreamReader<&mut dyn Read>,
    context: &Context<'_>,
) -> EncodingResult<Option<Decoded<String>>> {
    loop {
        match stream.next_event()? {
            Event::Start(s) => {
                let local_name = s.local_name();
                let name = local_name.as_ref();
                if name.len() > context.options().max_string_length {
                    return Err(Error::new(
                        StatusCode::BadEncodingLimitsExceeded,
                        "XML body tag exceeds string limit",
                    ));
                }
                let scope = context.allocation_scope()?;
                let name = UAString::copy_from(name, &scope)?;
                return Ok(Some(scope.finish(String::from(name))));
            }
            Event::End(_) | Event::Eof | Event::Empty(_) => return Ok(None),
            _ => (),
        }
    }
}

fn mk_extension_object(
    val: &opc_ua_types::ExtensionObject,
    ctx: &Context<'_>,
) -> EncodingResult<ExtensionObject> {
    let Some(body) = &val.body else {
        return Ok(ExtensionObject::null());
    };
    let Some(data) = &body.data else {
        return Ok(ExtensionObject::null());
    };
    let Some(type_id) = &val.type_id else {
        return Err(Error::decoding("Extension object missing type ID"));
    };
    let header = ctx.allocation_scope()?;
    let node_id = mk_node_id(type_id, &ctx.with_decode_scope(&header))?;
    // Preserve the source's ordered contents and inherited namespace bindings in admitted scratch.
    let mut encoded = ByteBuffer::new(&header, ctx.options().max_string_length)?;
    if let Err(error) = data.write_xml(&mut encoded) {
        return Err(encoded.failure().map_or_else(
            || Error::encoding(error),
            |status| {
                Error::new(
                    status,
                    "ExtensionObject XML scratch exceeds original admission",
                )
            },
        ));
    }
    let encoded = encoded.finish()?;
    let mut cursor = Cursor::new(encoded.as_slice());
    let mut stream =
        opcua_xml::encoding::reader::XmlStreamReader::new(&mut cursor as &mut dyn Read);
    // Read the entry tag, as this is how extension objects are parsed
    if let Some(name) = enter_first_tag(&mut stream, ctx)? {
        ctx.load_from_xml(&node_id, &mut stream, &name)
    } else {
        Ok(ExtensionObject::null())
    }
}

fn nodeset_text(value: &str, ctx: &Context<'_>, scope: &DecodeScope) -> EncodingResult<UAString> {
    if value.len() > ctx.options().max_string_length {
        return Err(Error::new(
            StatusCode::BadEncodingLimitsExceeded,
            "NodeSet text exceeds string limit",
        ));
    }
    UAString::copy_from(value, scope)
}

fn nodeset_qname(
    value: &opc_ua_types::QualifiedName,
    ctx: &Context<'_>,
    scope: &DecodeScope,
) -> EncodingResult<QualifiedName> {
    Ok(QualifiedName {
        namespace_index: ctx.resolve_namespace_index(value.namespace_index.unwrap_or(0))?,
        name: nodeset_text(value.name.as_deref().unwrap_or(""), ctx, scope)?,
    })
}

fn nodeset_localized(
    value: &opc_ua_types::LocalizedText,
    ctx: &Context<'_>,
    scope: &DecodeScope,
) -> EncodingResult<LocalizedText> {
    Ok(LocalizedText {
        locale: nodeset_text(value.locale.as_deref().unwrap_or(""), ctx, scope)?,
        text: nodeset_text(value.text.as_deref().unwrap_or(""), ctx, scope)?,
    })
}

fn nodeset_bytes(
    value: &str,
    ctx: &Context<'_>,
    scope: &DecodeScope,
) -> EncodingResult<ByteString> {
    let temporary = scope.child()?;
    let lexical = nodeset_text(value, ctx, &temporary)?;
    // Normalization consumes its admitted lexical backing; only output survives in the parent.
    let lexical = temporary.finish(lexical).map(String::from);
    ByteString::decode_base64(lexical, scope, ctx.options().max_byte_string_length)
}

fn nodeset_xml(
    values: &[XmlElement],
    ctx: &Context<'_>,
    scope: &DecodeScope,
) -> EncodingResult<crate::XmlElement> {
    let mut buffer = ByteBuffer::new(scope, ctx.options().max_string_length)?;
    for value in values {
        if let Err(error) = value.write_xml(&mut buffer) {
            return Err(buffer.failure().map_or_else(
                || Error::encoding(error),
                |status| Error::new(status, "NodeSet XML exceeds original admission"),
            ));
        }
    }
    let text = buffer
        .finish()?
        .try_map(|bytes| String::from_utf8(bytes).map_err(|_| StatusCode::BadDecodingError))
        .map_err(|status| Error::new(status, "NodeSet XML output is not UTF-8"))?;
    Ok(scope.adopt(text)?.into())
}

fn nodeset_array<S, T>(
    values: &[S],
    ctx: &Context<'_>,
    scope: &DecodeScope,
    mut convert: impl FnMut(&S) -> EncodingResult<T>,
) -> EncodingResult<Variant>
where
    Values: From<Vec<T>>,
{
    if values.len() > ctx.options().max_array_length {
        return Err(Error::new(
            StatusCode::BadEncodingLimitsExceeded,
            "NodeSet value exceeds array limit",
        ));
    }
    scope.reserve_array::<Array>(1)?;
    let mut storage = StagedVec::new(scope, values.len())?;
    let mut input = values.iter();
    storage.fill_with(values.len(), || {
        convert(input.next().ok_or_else(|| {
            Error::new(
                StatusCode::BadInternalError,
                "NodeSet array source changed during conversion",
            )
        })?)
    })?;
    Ok(Variant::Array(Box::new(Array::from(
        scope.adopt(storage.finish()?)?,
    ))))
}

impl Variant {
    /// Convert a borrowed NodeSet value while retaining all native backing in its original domain.
    /// The original context policy, namespaces, aliases and active depth remain authoritative.
    pub fn from_nodeset(value: &XmlVariant, ctx: &Context<'_>) -> EncodingResult<Decoded<Self>> {
        let scope = ctx.allocation_scope()?;
        let value = Self::decode_nodeset(value, &ctx.with_decode_scope(&scope), &scope)?;
        Ok(scope.finish(value))
    }

    fn decode_nodeset(
        value: &XmlVariant,
        ctx: &Context<'_>,
        scope: &DecodeScope,
    ) -> EncodingResult<Self> {
        let _depth = ctx.options().depth_lock()?;
        Ok(match value {
            XmlVariant::Boolean(value) => Self::Boolean(*value),
            XmlVariant::ListOfBoolean(values) => {
                nodeset_array(values, ctx, scope, |value| Ok(*value))?
            }
            XmlVariant::SByte(value) => Self::SByte(*value),
            XmlVariant::ListOfSByte(values) => {
                nodeset_array(values, ctx, scope, |value| Ok(*value))?
            }
            XmlVariant::Byte(value) => Self::Byte(*value),
            XmlVariant::ListOfByte(values) => {
                nodeset_array(values, ctx, scope, |value| Ok(*value))?
            }
            XmlVariant::Int16(value) => Self::Int16(*value),
            XmlVariant::ListOfInt16(values) => {
                nodeset_array(values, ctx, scope, |value| Ok(*value))?
            }
            XmlVariant::UInt16(value) => Self::UInt16(*value),
            XmlVariant::ListOfUInt16(values) => {
                nodeset_array(values, ctx, scope, |value| Ok(*value))?
            }
            XmlVariant::Int32(value) => Self::Int32(*value),
            XmlVariant::ListOfInt32(values) => {
                nodeset_array(values, ctx, scope, |value| Ok(*value))?
            }
            XmlVariant::UInt32(value) => Self::UInt32(*value),
            XmlVariant::ListOfUInt32(values) => {
                nodeset_array(values, ctx, scope, |value| Ok(*value))?
            }
            XmlVariant::Int64(value) => Self::Int64(*value),
            XmlVariant::ListOfInt64(values) => {
                nodeset_array(values, ctx, scope, |value| Ok(*value))?
            }
            XmlVariant::UInt64(value) => Self::UInt64(*value),
            XmlVariant::ListOfUInt64(values) => {
                nodeset_array(values, ctx, scope, |value| Ok(*value))?
            }
            XmlVariant::Float(value) => Self::Float(*value),
            XmlVariant::ListOfFloat(values) => {
                nodeset_array(values, ctx, scope, |value| Ok(*value))?
            }
            XmlVariant::Double(value) => Self::Double(*value),
            XmlVariant::ListOfDouble(values) => {
                nodeset_array(values, ctx, scope, |value| Ok(*value))?
            }
            XmlVariant::String(value) => Self::String(nodeset_text(value, ctx, scope)?),
            XmlVariant::ListOfString(values) => {
                nodeset_array(values, ctx, scope, |value| nodeset_text(value, ctx, scope))?
            }
            XmlVariant::DateTime(value) => {
                scope.reserve_array::<DateTime>(1)?;
                Self::DateTime(Box::new((*value).into()))
            }
            XmlVariant::ListOfDateTime(values) => {
                nodeset_array(values, ctx, scope, |value| Ok(DateTime::from(*value)))?
            }
            XmlVariant::Guid(value) => {
                scope.reserve_array::<Guid>(1)?;
                Self::Guid(Box::new((*value).into()))
            }
            XmlVariant::ListOfGuid(values) => {
                nodeset_array(values, ctx, scope, |value| Ok(Guid::from(*value)))?
            }
            XmlVariant::ByteString(value) => Self::ByteString(nodeset_bytes(value, ctx, scope)?),
            XmlVariant::ListOfByteString(values) => {
                nodeset_array(values, ctx, scope, |value| nodeset_bytes(value, ctx, scope))?
            }
            XmlVariant::XmlElement(values) => Self::XmlElement(nodeset_xml(values, ctx, scope)?),
            XmlVariant::ListOfXmlElement(values) => {
                nodeset_array(values, ctx, scope, |value| nodeset_xml(value, ctx, scope))?
            }
            XmlVariant::QualifiedName(value) => {
                scope.reserve_array::<QualifiedName>(1)?;
                Self::QualifiedName(Box::new(nodeset_qname(value, ctx, scope)?))
            }
            XmlVariant::ListOfQualifiedName(values) => {
                nodeset_array(values, ctx, scope, |value| nodeset_qname(value, ctx, scope))?
            }
            XmlVariant::LocalizedText(value) => {
                scope.reserve_array::<LocalizedText>(1)?;
                Self::LocalizedText(Box::new(nodeset_localized(value, ctx, scope)?))
            }
            XmlVariant::ListOfLocalizedText(values) => {
                nodeset_array(values, ctx, scope, |value| {
                    nodeset_localized(value, ctx, scope)
                })?
            }
            XmlVariant::NodeId(value) => {
                scope.reserve_array::<NodeId>(1)?;
                Self::NodeId(Box::new(mk_node_id(value, ctx)?))
            }
            XmlVariant::ListOfNodeId(values) => {
                nodeset_array(values, ctx, scope, |value| mk_node_id(value, ctx))?
            }
            XmlVariant::ExpandedNodeId(value) => {
                scope.reserve_array::<ExpandedNodeId>(1)?;
                Self::ExpandedNodeId(Box::new(ExpandedNodeId::new(mk_node_id(value, ctx)?)))
            }
            XmlVariant::ListOfExpandedNodeId(values) => {
                nodeset_array(values, ctx, scope, |value| {
                    Ok(ExpandedNodeId::new(mk_node_id(value, ctx)?))
                })?
            }
            XmlVariant::ExtensionObject(value) => {
                Self::ExtensionObject(mk_extension_object(value, ctx)?)
            }
            XmlVariant::ListOfExtensionObject(values) => {
                nodeset_array(values, ctx, scope, |value| mk_extension_object(value, ctx))?
            }
            XmlVariant::Variant(value) => Self::decode_nodeset(value, ctx, scope)?,
            XmlVariant::ListOfVariant(values) => nodeset_array(values, ctx, scope, |value| {
                Self::decode_nodeset(value, ctx, scope)
            })?,
            XmlVariant::StatusCode(value) => Self::StatusCode(StatusCode::from(value.code)),
            XmlVariant::ListOfStatusCode(values) => {
                nodeset_array(values, ctx, scope, |value| Ok(StatusCode::from(value.code)))?
            }
        })
    }
}
