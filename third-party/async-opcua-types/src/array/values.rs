//! Homogeneous UA array storage without per-element Variant tags or scalar boxes.

use super::selection::Blocks;
use crate::extension_object::ExtensionObject;
#[cfg(feature = "xml")]
use crate::xml::encoding::XmlWriteExt;
use crate::{
    BinaryDecodable, BinaryEncodable, ByteString, Context, DataValue, DateTime, DiagnosticInfo,
    EncodingResult, Error, ExpandedNodeId, Guid, LocalizedText, NodeId, QualifiedName, StatusCode,
    UAString, Variant, VariantScalarTypeId, XmlElement,
};
use std::{
    io::{Read, Write},
    iter::FusedIterator,
    mem::size_of,
};

/// Exact homogeneous native element storage; only Variant arrays carry element tags.
#[derive(Debug, Clone, PartialEq)]
pub enum Values {
    /// Native Boolean elements.
    Boolean(Vec<bool>),
    /// Native SByte elements.
    SByte(Vec<i8>),
    /// Native Byte elements.
    Byte(Vec<u8>),
    /// Native Int16 elements.
    Int16(Vec<i16>),
    /// Native UInt16 elements.
    UInt16(Vec<u16>),
    /// Native Int32 elements.
    Int32(Vec<i32>),
    /// Native UInt32 elements.
    UInt32(Vec<u32>),
    /// Native Int64 elements.
    Int64(Vec<i64>),
    /// Native UInt64 elements.
    UInt64(Vec<u64>),
    /// Native Float elements.
    Float(Vec<f32>),
    /// Native Double elements.
    Double(Vec<f64>),
    /// Native String elements.
    String(Vec<UAString>),
    /// Native DateTime elements.
    DateTime(Vec<DateTime>),
    /// Native Guid elements.
    Guid(Vec<Guid>),
    /// Native ByteString elements.
    ByteString(Vec<ByteString>),
    /// Native XmlElement elements.
    XmlElement(Vec<XmlElement>),
    /// Native NodeId elements.
    NodeId(Vec<NodeId>),
    /// Native ExpandedNodeId elements.
    ExpandedNodeId(Vec<ExpandedNodeId>),
    /// Native StatusCode elements.
    StatusCode(Vec<StatusCode>),
    /// Native QualifiedName elements.
    QualifiedName(Vec<QualifiedName>),
    /// Native LocalizedText elements.
    LocalizedText(Vec<LocalizedText>),
    /// Native ExtensionObject elements.
    ExtensionObject(Vec<ExtensionObject>),
    /// Native DataValue elements.
    DataValue(Vec<DataValue>),
    /// Native Variant elements.
    Variant(Vec<Variant>),
    /// Native DiagnosticInfo elements.
    DiagnosticInfo(Vec<DiagnosticInfo>),
}

impl Values {
    /// Number of logical elements.
    pub fn len(&self) -> usize {
        match self {
            Self::Boolean(values) => values.len(),
            Self::SByte(values) => values.len(),
            Self::Byte(values) => values.len(),
            Self::Int16(values) => values.len(),
            Self::UInt16(values) => values.len(),
            Self::Int32(values) => values.len(),
            Self::UInt32(values) => values.len(),
            Self::Int64(values) => values.len(),
            Self::UInt64(values) => values.len(),
            Self::Float(values) => values.len(),
            Self::Double(values) => values.len(),
            Self::String(values) => values.len(),
            Self::DateTime(values) => values.len(),
            Self::Guid(values) => values.len(),
            Self::ByteString(values) => values.len(),
            Self::XmlElement(values) => values.len(),
            Self::NodeId(values) => values.len(),
            Self::ExpandedNodeId(values) => values.len(),
            Self::StatusCode(values) => values.len(),
            Self::QualifiedName(values) => values.len(),
            Self::LocalizedText(values) => values.len(),
            Self::ExtensionObject(values) => values.len(),
            Self::DataValue(values) => values.len(),
            Self::Variant(values) => values.len(),
            Self::DiagnosticInfo(values) => values.len(),
        }
    }
    /// Whether the sequence has no elements.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
    /// The wire type is derived from storage and cannot disagree with its values.
    pub fn value_type(&self) -> VariantScalarTypeId {
        match self {
            Self::Boolean(_) => VariantScalarTypeId::Boolean,
            Self::SByte(_) => VariantScalarTypeId::SByte,
            Self::Byte(_) => VariantScalarTypeId::Byte,
            Self::Int16(_) => VariantScalarTypeId::Int16,
            Self::UInt16(_) => VariantScalarTypeId::UInt16,
            Self::Int32(_) => VariantScalarTypeId::Int32,
            Self::UInt32(_) => VariantScalarTypeId::UInt32,
            Self::Int64(_) => VariantScalarTypeId::Int64,
            Self::UInt64(_) => VariantScalarTypeId::UInt64,
            Self::Float(_) => VariantScalarTypeId::Float,
            Self::Double(_) => VariantScalarTypeId::Double,
            Self::String(_) => VariantScalarTypeId::String,
            Self::DateTime(_) => VariantScalarTypeId::DateTime,
            Self::Guid(_) => VariantScalarTypeId::Guid,
            Self::ByteString(_) => VariantScalarTypeId::ByteString,
            Self::XmlElement(_) => VariantScalarTypeId::XmlElement,
            Self::NodeId(_) => VariantScalarTypeId::NodeId,
            Self::ExpandedNodeId(_) => VariantScalarTypeId::ExpandedNodeId,
            Self::StatusCode(_) => VariantScalarTypeId::StatusCode,
            Self::QualifiedName(_) => VariantScalarTypeId::QualifiedName,
            Self::LocalizedText(_) => VariantScalarTypeId::LocalizedText,
            Self::ExtensionObject(_) => VariantScalarTypeId::ExtensionObject,
            Self::DataValue(_) => VariantScalarTypeId::DataValue,
            Self::Variant(_) => VariantScalarTypeId::Variant,
            Self::DiagnosticInfo(_) => VariantScalarTypeId::DiagnosticInfo,
        }
    }
    /// Owned element-vector layout, excluding nested allocations and allocator overhead.
    pub fn element_capacity_bytes(&self) -> Option<usize> {
        match self {
            Self::Boolean(values) => values.capacity().checked_mul(size_of::<bool>()),
            Self::SByte(values) => values.capacity().checked_mul(size_of::<i8>()),
            Self::Byte(values) => values.capacity().checked_mul(size_of::<u8>()),
            Self::Int16(values) => values.capacity().checked_mul(size_of::<i16>()),
            Self::UInt16(values) => values.capacity().checked_mul(size_of::<u16>()),
            Self::Int32(values) => values.capacity().checked_mul(size_of::<i32>()),
            Self::UInt32(values) => values.capacity().checked_mul(size_of::<u32>()),
            Self::Int64(values) => values.capacity().checked_mul(size_of::<i64>()),
            Self::UInt64(values) => values.capacity().checked_mul(size_of::<u64>()),
            Self::Float(values) => values.capacity().checked_mul(size_of::<f32>()),
            Self::Double(values) => values.capacity().checked_mul(size_of::<f64>()),
            Self::String(values) => values.capacity().checked_mul(size_of::<UAString>()),
            Self::DateTime(values) => values.capacity().checked_mul(size_of::<DateTime>()),
            Self::Guid(values) => values.capacity().checked_mul(size_of::<Guid>()),
            Self::ByteString(values) => values.capacity().checked_mul(size_of::<ByteString>()),
            Self::XmlElement(values) => values.capacity().checked_mul(size_of::<XmlElement>()),
            Self::NodeId(values) => values.capacity().checked_mul(size_of::<NodeId>()),
            Self::ExpandedNodeId(values) => {
                values.capacity().checked_mul(size_of::<ExpandedNodeId>())
            }
            Self::StatusCode(values) => values.capacity().checked_mul(size_of::<StatusCode>()),
            Self::QualifiedName(values) => {
                values.capacity().checked_mul(size_of::<QualifiedName>())
            }
            Self::LocalizedText(values) => {
                values.capacity().checked_mul(size_of::<LocalizedText>())
            }
            Self::ExtensionObject(values) => {
                values.capacity().checked_mul(size_of::<ExtensionObject>())
            }
            Self::DataValue(values) => values.capacity().checked_mul(size_of::<DataValue>()),
            Self::Variant(values) => values.capacity().checked_mul(size_of::<Variant>()),
            Self::DiagnosticInfo(values) => {
                values.capacity().checked_mul(size_of::<DiagnosticInfo>())
            }
        }
    }
    /// Borrow elements without constructing temporary owned Variants.
    pub fn iter(&self) -> Iter<'_> {
        match self {
            Self::Boolean(values) => Iter::Boolean(values.iter()),
            Self::SByte(values) => Iter::SByte(values.iter()),
            Self::Byte(values) => Iter::Byte(values.iter()),
            Self::Int16(values) => Iter::Int16(values.iter()),
            Self::UInt16(values) => Iter::UInt16(values.iter()),
            Self::Int32(values) => Iter::Int32(values.iter()),
            Self::UInt32(values) => Iter::UInt32(values.iter()),
            Self::Int64(values) => Iter::Int64(values.iter()),
            Self::UInt64(values) => Iter::UInt64(values.iter()),
            Self::Float(values) => Iter::Float(values.iter()),
            Self::Double(values) => Iter::Double(values.iter()),
            Self::String(values) => Iter::String(values.iter()),
            Self::DateTime(values) => Iter::DateTime(values.iter()),
            Self::Guid(values) => Iter::Guid(values.iter()),
            Self::ByteString(values) => Iter::ByteString(values.iter()),
            Self::XmlElement(values) => Iter::XmlElement(values.iter()),
            Self::NodeId(values) => Iter::NodeId(values.iter()),
            Self::ExpandedNodeId(values) => Iter::ExpandedNodeId(values.iter()),
            Self::StatusCode(values) => Iter::StatusCode(values.iter()),
            Self::QualifiedName(values) => Iter::QualifiedName(values.iter()),
            Self::LocalizedText(values) => Iter::LocalizedText(values.iter()),
            Self::ExtensionObject(values) => Iter::ExtensionObject(values.iter()),
            Self::DataValue(values) => Iter::DataValue(values.iter()),
            Self::Variant(values) => Iter::Variant(values.iter()),
            Self::DiagnosticInfo(values) => Iter::DiagnosticInfo(values.iter()),
        }
    }
    /// Decode a previously validated count into its actual native element vector.
    pub(crate) fn decode<S: Read + ?Sized>(
        kind: VariantScalarTypeId,
        count: usize,
        stream: &mut S,
        ctx: &Context<'_>,
    ) -> EncodingResult<Self> {
        let _depth = if kind == VariantScalarTypeId::Variant && count != 0 {
            Some(ctx.options().depth_lock()?)
        } else {
            None
        };
        match kind {
            VariantScalarTypeId::Boolean => {
                read_values::<bool, S>(count, stream, ctx).map(Self::Boolean)
            }
            VariantScalarTypeId::SByte => read_values::<i8, S>(count, stream, ctx).map(Self::SByte),
            VariantScalarTypeId::Byte => read_values::<u8, S>(count, stream, ctx).map(Self::Byte),
            VariantScalarTypeId::Int16 => {
                read_values::<i16, S>(count, stream, ctx).map(Self::Int16)
            }
            VariantScalarTypeId::UInt16 => {
                read_values::<u16, S>(count, stream, ctx).map(Self::UInt16)
            }
            VariantScalarTypeId::Int32 => {
                read_values::<i32, S>(count, stream, ctx).map(Self::Int32)
            }
            VariantScalarTypeId::UInt32 => {
                read_values::<u32, S>(count, stream, ctx).map(Self::UInt32)
            }
            VariantScalarTypeId::Int64 => {
                read_values::<i64, S>(count, stream, ctx).map(Self::Int64)
            }
            VariantScalarTypeId::UInt64 => {
                read_values::<u64, S>(count, stream, ctx).map(Self::UInt64)
            }
            VariantScalarTypeId::Float => {
                read_values::<f32, S>(count, stream, ctx).map(Self::Float)
            }
            VariantScalarTypeId::Double => {
                read_values::<f64, S>(count, stream, ctx).map(Self::Double)
            }
            VariantScalarTypeId::String => {
                read_values::<UAString, S>(count, stream, ctx).map(Self::String)
            }
            VariantScalarTypeId::DateTime => {
                read_values::<DateTime, S>(count, stream, ctx).map(Self::DateTime)
            }
            VariantScalarTypeId::Guid => read_values::<Guid, S>(count, stream, ctx).map(Self::Guid),
            VariantScalarTypeId::ByteString => {
                read_values::<ByteString, S>(count, stream, ctx).map(Self::ByteString)
            }
            VariantScalarTypeId::XmlElement => {
                read_values::<XmlElement, S>(count, stream, ctx).map(Self::XmlElement)
            }
            VariantScalarTypeId::NodeId => {
                read_values::<NodeId, S>(count, stream, ctx).map(Self::NodeId)
            }
            VariantScalarTypeId::ExpandedNodeId => {
                read_values::<ExpandedNodeId, S>(count, stream, ctx).map(Self::ExpandedNodeId)
            }
            VariantScalarTypeId::StatusCode => {
                read_values::<StatusCode, S>(count, stream, ctx).map(Self::StatusCode)
            }
            VariantScalarTypeId::QualifiedName => {
                read_values::<QualifiedName, S>(count, stream, ctx).map(Self::QualifiedName)
            }
            VariantScalarTypeId::LocalizedText => {
                read_values::<LocalizedText, S>(count, stream, ctx).map(Self::LocalizedText)
            }
            VariantScalarTypeId::ExtensionObject => {
                read_values::<ExtensionObject, S>(count, stream, ctx).map(Self::ExtensionObject)
            }
            VariantScalarTypeId::DataValue => {
                read_values::<DataValue, S>(count, stream, ctx).map(Self::DataValue)
            }
            VariantScalarTypeId::Variant => {
                read_values::<Variant, S>(count, stream, ctx).map(Self::Variant)
            }
            VariantScalarTypeId::DiagnosticInfo => {
                read_values::<DiagnosticInfo, S>(count, stream, ctx).map(Self::DiagnosticInfo)
            }
        }
    }
}

fn read_values<T: BinaryDecodable, S: Read + ?Sized>(
    count: usize,
    stream: &mut S,
    ctx: &Context<'_>,
) -> EncodingResult<Vec<T>> {
    if count > ctx.options().max_array_length {
        return Err(Error::new(
            StatusCode::BadEncodingLimitsExceeded,
            "Array count exceeds native policy",
        ));
    }
    ctx.options().admit_array::<T>(count)?;
    let mut values = Vec::new();
    values.try_reserve_exact(count).map_err(|_| {
        Error::new(
            StatusCode::BadOutOfMemory,
            "Cannot allocate native array elements",
        )
    })?;
    for _ in 0..count {
        values.push(T::decode(stream, ctx)?);
    }
    Ok(values)
}

impl BinaryEncodable for Values {
    fn byte_len(&self, ctx: &Context<'_>) -> usize {
        match self {
            Self::Boolean(values) => values.iter().map(|value| value.byte_len(ctx)).sum(),
            Self::SByte(values) => values.iter().map(|value| value.byte_len(ctx)).sum(),
            Self::Byte(values) => values.iter().map(|value| value.byte_len(ctx)).sum(),
            Self::Int16(values) => values.iter().map(|value| value.byte_len(ctx)).sum(),
            Self::UInt16(values) => values.iter().map(|value| value.byte_len(ctx)).sum(),
            Self::Int32(values) => values.iter().map(|value| value.byte_len(ctx)).sum(),
            Self::UInt32(values) => values.iter().map(|value| value.byte_len(ctx)).sum(),
            Self::Int64(values) => values.iter().map(|value| value.byte_len(ctx)).sum(),
            Self::UInt64(values) => values.iter().map(|value| value.byte_len(ctx)).sum(),
            Self::Float(values) => values.iter().map(|value| value.byte_len(ctx)).sum(),
            Self::Double(values) => values.iter().map(|value| value.byte_len(ctx)).sum(),
            Self::String(values) => values.iter().map(|value| value.byte_len(ctx)).sum(),
            Self::DateTime(values) => values.iter().map(|value| value.byte_len(ctx)).sum(),
            Self::Guid(values) => values.iter().map(|value| value.byte_len(ctx)).sum(),
            Self::ByteString(values) => values.iter().map(|value| value.byte_len(ctx)).sum(),
            Self::XmlElement(values) => values.iter().map(|value| value.byte_len(ctx)).sum(),
            Self::NodeId(values) => values.iter().map(|value| value.byte_len(ctx)).sum(),
            Self::ExpandedNodeId(values) => values.iter().map(|value| value.byte_len(ctx)).sum(),
            Self::StatusCode(values) => values.iter().map(|value| value.byte_len(ctx)).sum(),
            Self::QualifiedName(values) => values.iter().map(|value| value.byte_len(ctx)).sum(),
            Self::LocalizedText(values) => values.iter().map(|value| value.byte_len(ctx)).sum(),
            Self::ExtensionObject(values) => values.iter().map(|value| value.byte_len(ctx)).sum(),
            Self::DataValue(values) => values.iter().map(|value| value.byte_len(ctx)).sum(),
            Self::Variant(values) => values.iter().map(|value| value.byte_len(ctx)).sum(),
            Self::DiagnosticInfo(values) => values.iter().map(|value| value.byte_len(ctx)).sum(),
        }
    }
    fn encode<S: Write + ?Sized>(&self, stream: &mut S, ctx: &Context<'_>) -> EncodingResult<()> {
        match self {
            Self::Boolean(values) => {
                for value in values {
                    value.encode(stream, ctx)?;
                }
            }
            Self::SByte(values) => {
                for value in values {
                    value.encode(stream, ctx)?;
                }
            }
            Self::Byte(values) => {
                for value in values {
                    value.encode(stream, ctx)?;
                }
            }
            Self::Int16(values) => {
                for value in values {
                    value.encode(stream, ctx)?;
                }
            }
            Self::UInt16(values) => {
                for value in values {
                    value.encode(stream, ctx)?;
                }
            }
            Self::Int32(values) => {
                for value in values {
                    value.encode(stream, ctx)?;
                }
            }
            Self::UInt32(values) => {
                for value in values {
                    value.encode(stream, ctx)?;
                }
            }
            Self::Int64(values) => {
                for value in values {
                    value.encode(stream, ctx)?;
                }
            }
            Self::UInt64(values) => {
                for value in values {
                    value.encode(stream, ctx)?;
                }
            }
            Self::Float(values) => {
                for value in values {
                    value.encode(stream, ctx)?;
                }
            }
            Self::Double(values) => {
                for value in values {
                    value.encode(stream, ctx)?;
                }
            }
            Self::String(values) => {
                for value in values {
                    value.encode(stream, ctx)?;
                }
            }
            Self::DateTime(values) => {
                for value in values {
                    value.encode(stream, ctx)?;
                }
            }
            Self::Guid(values) => {
                for value in values {
                    value.encode(stream, ctx)?;
                }
            }
            Self::ByteString(values) => {
                for value in values {
                    value.encode(stream, ctx)?;
                }
            }
            Self::XmlElement(values) => {
                for value in values {
                    value.encode(stream, ctx)?;
                }
            }
            Self::NodeId(values) => {
                for value in values {
                    value.encode(stream, ctx)?;
                }
            }
            Self::ExpandedNodeId(values) => {
                for value in values {
                    value.encode(stream, ctx)?;
                }
            }
            Self::StatusCode(values) => {
                for value in values {
                    value.encode(stream, ctx)?;
                }
            }
            Self::QualifiedName(values) => {
                for value in values {
                    value.encode(stream, ctx)?;
                }
            }
            Self::LocalizedText(values) => {
                for value in values {
                    value.encode(stream, ctx)?;
                }
            }
            Self::ExtensionObject(values) => {
                for value in values {
                    value.encode(stream, ctx)?;
                }
            }
            Self::DataValue(values) => {
                for value in values {
                    value.encode(stream, ctx)?;
                }
            }
            Self::Variant(values) => {
                for value in values {
                    value.encode(stream, ctx)?;
                }
            }
            Self::DiagnosticInfo(values) => {
                for value in values {
                    value.encode(stream, ctx)?;
                }
            }
        }
        Ok(())
    }
}

impl From<Vec<bool>> for Values {
    fn from(values: Vec<bool>) -> Self {
        Self::Boolean(values)
    }
}
impl From<Vec<i8>> for Values {
    fn from(values: Vec<i8>) -> Self {
        Self::SByte(values)
    }
}
impl From<Vec<u8>> for Values {
    fn from(values: Vec<u8>) -> Self {
        Self::Byte(values)
    }
}
impl From<Vec<i16>> for Values {
    fn from(values: Vec<i16>) -> Self {
        Self::Int16(values)
    }
}
impl From<Vec<u16>> for Values {
    fn from(values: Vec<u16>) -> Self {
        Self::UInt16(values)
    }
}
impl From<Vec<i32>> for Values {
    fn from(values: Vec<i32>) -> Self {
        Self::Int32(values)
    }
}
impl From<Vec<u32>> for Values {
    fn from(values: Vec<u32>) -> Self {
        Self::UInt32(values)
    }
}
impl From<Vec<i64>> for Values {
    fn from(values: Vec<i64>) -> Self {
        Self::Int64(values)
    }
}
impl From<Vec<u64>> for Values {
    fn from(values: Vec<u64>) -> Self {
        Self::UInt64(values)
    }
}
impl From<Vec<f32>> for Values {
    fn from(values: Vec<f32>) -> Self {
        Self::Float(values)
    }
}
impl From<Vec<f64>> for Values {
    fn from(values: Vec<f64>) -> Self {
        Self::Double(values)
    }
}
impl From<Vec<UAString>> for Values {
    fn from(values: Vec<UAString>) -> Self {
        Self::String(values)
    }
}
impl From<Vec<DateTime>> for Values {
    fn from(values: Vec<DateTime>) -> Self {
        Self::DateTime(values)
    }
}
impl From<Vec<Guid>> for Values {
    fn from(values: Vec<Guid>) -> Self {
        Self::Guid(values)
    }
}
impl From<Vec<ByteString>> for Values {
    fn from(values: Vec<ByteString>) -> Self {
        Self::ByteString(values)
    }
}
impl From<Vec<XmlElement>> for Values {
    fn from(values: Vec<XmlElement>) -> Self {
        Self::XmlElement(values)
    }
}
impl From<Vec<NodeId>> for Values {
    fn from(values: Vec<NodeId>) -> Self {
        Self::NodeId(values)
    }
}
impl From<Vec<ExpandedNodeId>> for Values {
    fn from(values: Vec<ExpandedNodeId>) -> Self {
        Self::ExpandedNodeId(values)
    }
}
impl From<Vec<StatusCode>> for Values {
    fn from(values: Vec<StatusCode>) -> Self {
        Self::StatusCode(values)
    }
}
impl From<Vec<QualifiedName>> for Values {
    fn from(values: Vec<QualifiedName>) -> Self {
        Self::QualifiedName(values)
    }
}
impl From<Vec<LocalizedText>> for Values {
    fn from(values: Vec<LocalizedText>) -> Self {
        Self::LocalizedText(values)
    }
}
impl From<Vec<ExtensionObject>> for Values {
    fn from(values: Vec<ExtensionObject>) -> Self {
        Self::ExtensionObject(values)
    }
}
impl From<Vec<DataValue>> for Values {
    fn from(values: Vec<DataValue>) -> Self {
        Self::DataValue(values)
    }
}
impl From<Vec<Variant>> for Values {
    fn from(values: Vec<Variant>) -> Self {
        Self::Variant(values)
    }
}
impl From<Vec<DiagnosticInfo>> for Values {
    fn from(values: Vec<DiagnosticInfo>) -> Self {
        Self::DiagnosticInfo(values)
    }
}

impl From<Vec<String>> for Values {
    fn from(values: Vec<String>) -> Self {
        Self::String(values.into_iter().map(UAString::from).collect())
    }
}
impl From<Vec<&str>> for Values {
    fn from(values: Vec<&str>) -> Self {
        Self::String(values.into_iter().map(UAString::from).collect())
    }
}
/// A borrowed native element; creating this view never allocates.
#[derive(Debug, Clone, Copy)]
pub enum Ref<'a> {
    /// Borrowed Boolean value.
    Boolean(&'a bool),
    /// Borrowed SByte value.
    SByte(&'a i8),
    /// Borrowed Byte value.
    Byte(&'a u8),
    /// Borrowed Int16 value.
    Int16(&'a i16),
    /// Borrowed UInt16 value.
    UInt16(&'a u16),
    /// Borrowed Int32 value.
    Int32(&'a i32),
    /// Borrowed UInt32 value.
    UInt32(&'a u32),
    /// Borrowed Int64 value.
    Int64(&'a i64),
    /// Borrowed UInt64 value.
    UInt64(&'a u64),
    /// Borrowed Float value.
    Float(&'a f32),
    /// Borrowed Double value.
    Double(&'a f64),
    /// Borrowed String value.
    String(&'a UAString),
    /// Borrowed DateTime value.
    DateTime(&'a DateTime),
    /// Borrowed Guid value.
    Guid(&'a Guid),
    /// Borrowed ByteString value.
    ByteString(&'a ByteString),
    /// Borrowed XmlElement value.
    XmlElement(&'a XmlElement),
    /// Borrowed NodeId value.
    NodeId(&'a NodeId),
    /// Borrowed ExpandedNodeId value.
    ExpandedNodeId(&'a ExpandedNodeId),
    /// Borrowed StatusCode value.
    StatusCode(&'a StatusCode),
    /// Borrowed QualifiedName value.
    QualifiedName(&'a QualifiedName),
    /// Borrowed LocalizedText value.
    LocalizedText(&'a LocalizedText),
    /// Borrowed ExtensionObject value.
    ExtensionObject(&'a ExtensionObject),
    /// Borrowed DataValue value.
    DataValue(&'a DataValue),
    /// Borrowed Variant value.
    Variant(&'a Variant),
    /// Borrowed DiagnosticInfo value.
    DiagnosticInfo(&'a DiagnosticInfo),
}

/// Borrow the exact native representation without allocating a scalar Box or copying payloads.
impl<'a> From<&'a Variant> for Ref<'a> {
    fn from(value: &'a Variant) -> Self {
        match value {
            Variant::Boolean(value) => Ref::Boolean(value),
            Variant::SByte(value) => Ref::SByte(value),
            Variant::Byte(value) => Ref::Byte(value),
            Variant::Int16(value) => Ref::Int16(value),
            Variant::UInt16(value) => Ref::UInt16(value),
            Variant::Int32(value) => Ref::Int32(value),
            Variant::UInt32(value) => Ref::UInt32(value),
            Variant::Int64(value) => Ref::Int64(value),
            Variant::UInt64(value) => Ref::UInt64(value),
            Variant::Float(value) => Ref::Float(value),
            Variant::Double(value) => Ref::Double(value),
            Variant::StatusCode(value) => Ref::StatusCode(value),
            Variant::String(value) => Ref::String(value),
            Variant::ByteString(value) => Ref::ByteString(value),
            Variant::XmlElement(value) => Ref::XmlElement(value),
            Variant::ExtensionObject(value) => Ref::ExtensionObject(value),
            Variant::DateTime(value) => Ref::DateTime(value.as_ref()),
            Variant::Guid(value) => Ref::Guid(value.as_ref()),
            Variant::NodeId(value) => Ref::NodeId(value.as_ref()),
            Variant::ExpandedNodeId(value) => Ref::ExpandedNodeId(value.as_ref()),
            Variant::QualifiedName(value) => Ref::QualifiedName(value.as_ref()),
            Variant::LocalizedText(value) => Ref::LocalizedText(value.as_ref()),
            Variant::DataValue(value) => Ref::DataValue(value.as_ref()),
            Variant::DiagnosticInfo(value) => Ref::DiagnosticInfo(value.as_ref()),
            Variant::Reserved(_) | Variant::Empty | Variant::Array(_) => Ref::Variant(value),
        }
    }
}

impl From<Ref<'_>> for Variant {
    fn from(value: Ref<'_>) -> Self {
        match value {
            Ref::Boolean(value) => Variant::Boolean(*value),
            Ref::SByte(value) => Variant::SByte(*value),
            Ref::Byte(value) => Variant::Byte(*value),
            Ref::Int16(value) => Variant::Int16(*value),
            Ref::UInt16(value) => Variant::UInt16(*value),
            Ref::Int32(value) => Variant::Int32(*value),
            Ref::UInt32(value) => Variant::UInt32(*value),
            Ref::Int64(value) => Variant::Int64(*value),
            Ref::UInt64(value) => Variant::UInt64(*value),
            Ref::Float(value) => Variant::Float(*value),
            Ref::Double(value) => Variant::Double(*value),
            Ref::String(value) => Variant::String(value.clone()),
            Ref::DateTime(value) => Variant::DateTime(Box::new(*value)),
            Ref::Guid(value) => Variant::Guid(Box::new(*value)),
            Ref::ByteString(value) => Variant::ByteString(value.clone()),
            Ref::XmlElement(value) => Variant::XmlElement(value.clone()),
            Ref::NodeId(value) => Variant::NodeId(Box::new(value.clone())),
            Ref::ExpandedNodeId(value) => Variant::ExpandedNodeId(Box::new(value.clone())),
            Ref::StatusCode(value) => Variant::StatusCode(*value),
            Ref::QualifiedName(value) => Variant::QualifiedName(Box::new(value.clone())),
            Ref::LocalizedText(value) => Variant::LocalizedText(Box::new(value.clone())),
            Ref::ExtensionObject(value) => Variant::ExtensionObject(value.clone()),
            Ref::DataValue(value) => Variant::DataValue(Box::new(value.clone())),
            Ref::Variant(value) => value.clone(),
            Ref::DiagnosticInfo(value) => Variant::DiagnosticInfo(Box::new(value.clone())),
        }
    }
}

/// Exact-size iterator over borrowed native elements.
#[derive(Clone)]
pub enum Iter<'a> {
    /// Boolean iterator.
    Boolean(std::slice::Iter<'a, bool>),
    /// SByte iterator.
    SByte(std::slice::Iter<'a, i8>),
    /// Byte iterator.
    Byte(std::slice::Iter<'a, u8>),
    /// Int16 iterator.
    Int16(std::slice::Iter<'a, i16>),
    /// UInt16 iterator.
    UInt16(std::slice::Iter<'a, u16>),
    /// Int32 iterator.
    Int32(std::slice::Iter<'a, i32>),
    /// UInt32 iterator.
    UInt32(std::slice::Iter<'a, u32>),
    /// Int64 iterator.
    Int64(std::slice::Iter<'a, i64>),
    /// UInt64 iterator.
    UInt64(std::slice::Iter<'a, u64>),
    /// Float iterator.
    Float(std::slice::Iter<'a, f32>),
    /// Double iterator.
    Double(std::slice::Iter<'a, f64>),
    /// String iterator.
    String(std::slice::Iter<'a, UAString>),
    /// DateTime iterator.
    DateTime(std::slice::Iter<'a, DateTime>),
    /// Guid iterator.
    Guid(std::slice::Iter<'a, Guid>),
    /// ByteString iterator.
    ByteString(std::slice::Iter<'a, ByteString>),
    /// XmlElement iterator.
    XmlElement(std::slice::Iter<'a, XmlElement>),
    /// NodeId iterator.
    NodeId(std::slice::Iter<'a, NodeId>),
    /// ExpandedNodeId iterator.
    ExpandedNodeId(std::slice::Iter<'a, ExpandedNodeId>),
    /// StatusCode iterator.
    StatusCode(std::slice::Iter<'a, StatusCode>),
    /// QualifiedName iterator.
    QualifiedName(std::slice::Iter<'a, QualifiedName>),
    /// LocalizedText iterator.
    LocalizedText(std::slice::Iter<'a, LocalizedText>),
    /// ExtensionObject iterator.
    ExtensionObject(std::slice::Iter<'a, ExtensionObject>),
    /// DataValue iterator.
    DataValue(std::slice::Iter<'a, DataValue>),
    /// Variant iterator.
    Variant(std::slice::Iter<'a, Variant>),
    /// DiagnosticInfo iterator.
    DiagnosticInfo(std::slice::Iter<'a, DiagnosticInfo>),
}
impl<'a> Iterator for Iter<'a> {
    type Item = Ref<'a>;
    fn next(&mut self) -> Option<Self::Item> {
        match self {
            Self::Boolean(values) => values.next().map(Ref::Boolean),
            Self::SByte(values) => values.next().map(Ref::SByte),
            Self::Byte(values) => values.next().map(Ref::Byte),
            Self::Int16(values) => values.next().map(Ref::Int16),
            Self::UInt16(values) => values.next().map(Ref::UInt16),
            Self::Int32(values) => values.next().map(Ref::Int32),
            Self::UInt32(values) => values.next().map(Ref::UInt32),
            Self::Int64(values) => values.next().map(Ref::Int64),
            Self::UInt64(values) => values.next().map(Ref::UInt64),
            Self::Float(values) => values.next().map(Ref::Float),
            Self::Double(values) => values.next().map(Ref::Double),
            Self::String(values) => values.next().map(Ref::String),
            Self::DateTime(values) => values.next().map(Ref::DateTime),
            Self::Guid(values) => values.next().map(Ref::Guid),
            Self::ByteString(values) => values.next().map(Ref::ByteString),
            Self::XmlElement(values) => values.next().map(Ref::XmlElement),
            Self::NodeId(values) => values.next().map(Ref::NodeId),
            Self::ExpandedNodeId(values) => values.next().map(Ref::ExpandedNodeId),
            Self::StatusCode(values) => values.next().map(Ref::StatusCode),
            Self::QualifiedName(values) => values.next().map(Ref::QualifiedName),
            Self::LocalizedText(values) => values.next().map(Ref::LocalizedText),
            Self::ExtensionObject(values) => values.next().map(Ref::ExtensionObject),
            Self::DataValue(values) => values.next().map(Ref::DataValue),
            Self::Variant(values) => values.next().map(Ref::Variant),
            Self::DiagnosticInfo(values) => values.next().map(Ref::DiagnosticInfo),
        }
    }
    fn size_hint(&self) -> (usize, Option<usize>) {
        let size = self.len();
        (size, Some(size))
    }
}
impl ExactSizeIterator for Iter<'_> {
    fn len(&self) -> usize {
        match self {
            Self::Boolean(values) => values.len(),
            Self::SByte(values) => values.len(),
            Self::Byte(values) => values.len(),
            Self::Int16(values) => values.len(),
            Self::UInt16(values) => values.len(),
            Self::Int32(values) => values.len(),
            Self::UInt32(values) => values.len(),
            Self::Int64(values) => values.len(),
            Self::UInt64(values) => values.len(),
            Self::Float(values) => values.len(),
            Self::Double(values) => values.len(),
            Self::String(values) => values.len(),
            Self::DateTime(values) => values.len(),
            Self::Guid(values) => values.len(),
            Self::ByteString(values) => values.len(),
            Self::XmlElement(values) => values.len(),
            Self::NodeId(values) => values.len(),
            Self::ExpandedNodeId(values) => values.len(),
            Self::StatusCode(values) => values.len(),
            Self::QualifiedName(values) => values.len(),
            Self::LocalizedText(values) => values.len(),
            Self::ExtensionObject(values) => values.len(),
            Self::DataValue(values) => values.len(),
            Self::Variant(values) => values.len(),
            Self::DiagnosticInfo(values) => values.len(),
        }
    }
}
impl FusedIterator for Iter<'_> {}

/// Consuming iterator converts one element at a time without a temporary Variant vector.
pub enum IntoIter {
    /// Boolean iterator.
    Boolean(std::vec::IntoIter<bool>),
    /// SByte iterator.
    SByte(std::vec::IntoIter<i8>),
    /// Byte iterator.
    Byte(std::vec::IntoIter<u8>),
    /// Int16 iterator.
    Int16(std::vec::IntoIter<i16>),
    /// UInt16 iterator.
    UInt16(std::vec::IntoIter<u16>),
    /// Int32 iterator.
    Int32(std::vec::IntoIter<i32>),
    /// UInt32 iterator.
    UInt32(std::vec::IntoIter<u32>),
    /// Int64 iterator.
    Int64(std::vec::IntoIter<i64>),
    /// UInt64 iterator.
    UInt64(std::vec::IntoIter<u64>),
    /// Float iterator.
    Float(std::vec::IntoIter<f32>),
    /// Double iterator.
    Double(std::vec::IntoIter<f64>),
    /// String iterator.
    String(std::vec::IntoIter<UAString>),
    /// DateTime iterator.
    DateTime(std::vec::IntoIter<DateTime>),
    /// Guid iterator.
    Guid(std::vec::IntoIter<Guid>),
    /// ByteString iterator.
    ByteString(std::vec::IntoIter<ByteString>),
    /// XmlElement iterator.
    XmlElement(std::vec::IntoIter<XmlElement>),
    /// NodeId iterator.
    NodeId(std::vec::IntoIter<NodeId>),
    /// ExpandedNodeId iterator.
    ExpandedNodeId(std::vec::IntoIter<ExpandedNodeId>),
    /// StatusCode iterator.
    StatusCode(std::vec::IntoIter<StatusCode>),
    /// QualifiedName iterator.
    QualifiedName(std::vec::IntoIter<QualifiedName>),
    /// LocalizedText iterator.
    LocalizedText(std::vec::IntoIter<LocalizedText>),
    /// ExtensionObject iterator.
    ExtensionObject(std::vec::IntoIter<ExtensionObject>),
    /// DataValue iterator.
    DataValue(std::vec::IntoIter<DataValue>),
    /// Variant iterator.
    Variant(std::vec::IntoIter<Variant>),
    /// DiagnosticInfo iterator.
    DiagnosticInfo(std::vec::IntoIter<DiagnosticInfo>),
}
impl IntoIterator for Values {
    type Item = Variant;
    type IntoIter = IntoIter;
    fn into_iter(self) -> IntoIter {
        match self {
            Self::Boolean(values) => IntoIter::Boolean(values.into_iter()),
            Self::SByte(values) => IntoIter::SByte(values.into_iter()),
            Self::Byte(values) => IntoIter::Byte(values.into_iter()),
            Self::Int16(values) => IntoIter::Int16(values.into_iter()),
            Self::UInt16(values) => IntoIter::UInt16(values.into_iter()),
            Self::Int32(values) => IntoIter::Int32(values.into_iter()),
            Self::UInt32(values) => IntoIter::UInt32(values.into_iter()),
            Self::Int64(values) => IntoIter::Int64(values.into_iter()),
            Self::UInt64(values) => IntoIter::UInt64(values.into_iter()),
            Self::Float(values) => IntoIter::Float(values.into_iter()),
            Self::Double(values) => IntoIter::Double(values.into_iter()),
            Self::String(values) => IntoIter::String(values.into_iter()),
            Self::DateTime(values) => IntoIter::DateTime(values.into_iter()),
            Self::Guid(values) => IntoIter::Guid(values.into_iter()),
            Self::ByteString(values) => IntoIter::ByteString(values.into_iter()),
            Self::XmlElement(values) => IntoIter::XmlElement(values.into_iter()),
            Self::NodeId(values) => IntoIter::NodeId(values.into_iter()),
            Self::ExpandedNodeId(values) => IntoIter::ExpandedNodeId(values.into_iter()),
            Self::StatusCode(values) => IntoIter::StatusCode(values.into_iter()),
            Self::QualifiedName(values) => IntoIter::QualifiedName(values.into_iter()),
            Self::LocalizedText(values) => IntoIter::LocalizedText(values.into_iter()),
            Self::ExtensionObject(values) => IntoIter::ExtensionObject(values.into_iter()),
            Self::DataValue(values) => IntoIter::DataValue(values.into_iter()),
            Self::Variant(values) => IntoIter::Variant(values.into_iter()),
            Self::DiagnosticInfo(values) => IntoIter::DiagnosticInfo(values.into_iter()),
        }
    }
}
impl Iterator for IntoIter {
    type Item = Variant;
    fn next(&mut self) -> Option<Variant> {
        match self {
            Self::Boolean(values) => values.next().map(Variant::Boolean),
            Self::SByte(values) => values.next().map(Variant::SByte),
            Self::Byte(values) => values.next().map(Variant::Byte),
            Self::Int16(values) => values.next().map(Variant::Int16),
            Self::UInt16(values) => values.next().map(Variant::UInt16),
            Self::Int32(values) => values.next().map(Variant::Int32),
            Self::UInt32(values) => values.next().map(Variant::UInt32),
            Self::Int64(values) => values.next().map(Variant::Int64),
            Self::UInt64(values) => values.next().map(Variant::UInt64),
            Self::Float(values) => values.next().map(Variant::Float),
            Self::Double(values) => values.next().map(Variant::Double),
            Self::String(values) => values.next().map(Variant::String),
            Self::DateTime(values) => values
                .next()
                .map(|value| Variant::DateTime(Box::new(value))),
            Self::Guid(values) => values.next().map(|value| Variant::Guid(Box::new(value))),
            Self::ByteString(values) => values.next().map(Variant::ByteString),
            Self::XmlElement(values) => values.next().map(Variant::XmlElement),
            Self::NodeId(values) => values.next().map(|value| Variant::NodeId(Box::new(value))),
            Self::ExpandedNodeId(values) => values
                .next()
                .map(|value| Variant::ExpandedNodeId(Box::new(value))),
            Self::StatusCode(values) => values.next().map(Variant::StatusCode),
            Self::QualifiedName(values) => values
                .next()
                .map(|value| Variant::QualifiedName(Box::new(value))),
            Self::LocalizedText(values) => values
                .next()
                .map(|value| Variant::LocalizedText(Box::new(value))),
            Self::ExtensionObject(values) => values.next().map(Variant::ExtensionObject),
            Self::DataValue(values) => values
                .next()
                .map(|value| Variant::DataValue(Box::new(value))),
            Self::Variant(values) => values.next(),
            Self::DiagnosticInfo(values) => values
                .next()
                .map(|value| Variant::DiagnosticInfo(Box::new(value))),
        }
    }
    fn size_hint(&self) -> (usize, Option<usize>) {
        let size = self.len();
        (size, Some(size))
    }
}
impl ExactSizeIterator for IntoIter {
    fn len(&self) -> usize {
        match self {
            Self::Boolean(values) => values.len(),
            Self::SByte(values) => values.len(),
            Self::Byte(values) => values.len(),
            Self::Int16(values) => values.len(),
            Self::UInt16(values) => values.len(),
            Self::Int32(values) => values.len(),
            Self::UInt32(values) => values.len(),
            Self::Int64(values) => values.len(),
            Self::UInt64(values) => values.len(),
            Self::Float(values) => values.len(),
            Self::Double(values) => values.len(),
            Self::String(values) => values.len(),
            Self::DateTime(values) => values.len(),
            Self::Guid(values) => values.len(),
            Self::ByteString(values) => values.len(),
            Self::XmlElement(values) => values.len(),
            Self::NodeId(values) => values.len(),
            Self::ExpandedNodeId(values) => values.len(),
            Self::StatusCode(values) => values.len(),
            Self::QualifiedName(values) => values.len(),
            Self::LocalizedText(values) => values.len(),
            Self::ExtensionObject(values) => values.len(),
            Self::DataValue(values) => values.len(),
            Self::Variant(values) => values.len(),
            Self::DiagnosticInfo(values) => values.len(),
        }
    }
}
impl FusedIterator for IntoIter {}

impl<I> TryFrom<(VariantScalarTypeId, I)> for Values
where
    I: IntoIterator<Item = Variant>,
{
    type Error = crate::array::ArrayError;
    fn try_from((kind, values): (VariantScalarTypeId, I)) -> Result<Self, Self::Error> {
        match kind {
            VariantScalarTypeId::Boolean => values
                .into_iter()
                .map(|value| match value {
                    Variant::Boolean(value) => Ok(value),
                    _ => Err(Self::Error::ContentMismatch),
                })
                .collect::<Result<Vec<bool>, _>>()
                .map(Self::Boolean),
            VariantScalarTypeId::SByte => values
                .into_iter()
                .map(|value| match value {
                    Variant::SByte(value) => Ok(value),
                    _ => Err(Self::Error::ContentMismatch),
                })
                .collect::<Result<Vec<i8>, _>>()
                .map(Self::SByte),
            VariantScalarTypeId::Byte => values
                .into_iter()
                .map(|value| match value {
                    Variant::Byte(value) => Ok(value),
                    _ => Err(Self::Error::ContentMismatch),
                })
                .collect::<Result<Vec<u8>, _>>()
                .map(Self::Byte),
            VariantScalarTypeId::Int16 => values
                .into_iter()
                .map(|value| match value {
                    Variant::Int16(value) => Ok(value),
                    _ => Err(Self::Error::ContentMismatch),
                })
                .collect::<Result<Vec<i16>, _>>()
                .map(Self::Int16),
            VariantScalarTypeId::UInt16 => values
                .into_iter()
                .map(|value| match value {
                    Variant::UInt16(value) => Ok(value),
                    _ => Err(Self::Error::ContentMismatch),
                })
                .collect::<Result<Vec<u16>, _>>()
                .map(Self::UInt16),
            VariantScalarTypeId::Int32 => values
                .into_iter()
                .map(|value| match value {
                    Variant::Int32(value) => Ok(value),
                    _ => Err(Self::Error::ContentMismatch),
                })
                .collect::<Result<Vec<i32>, _>>()
                .map(Self::Int32),
            VariantScalarTypeId::UInt32 => values
                .into_iter()
                .map(|value| match value {
                    Variant::UInt32(value) => Ok(value),
                    _ => Err(Self::Error::ContentMismatch),
                })
                .collect::<Result<Vec<u32>, _>>()
                .map(Self::UInt32),
            VariantScalarTypeId::Int64 => values
                .into_iter()
                .map(|value| match value {
                    Variant::Int64(value) => Ok(value),
                    _ => Err(Self::Error::ContentMismatch),
                })
                .collect::<Result<Vec<i64>, _>>()
                .map(Self::Int64),
            VariantScalarTypeId::UInt64 => values
                .into_iter()
                .map(|value| match value {
                    Variant::UInt64(value) => Ok(value),
                    _ => Err(Self::Error::ContentMismatch),
                })
                .collect::<Result<Vec<u64>, _>>()
                .map(Self::UInt64),
            VariantScalarTypeId::Float => values
                .into_iter()
                .map(|value| match value {
                    Variant::Float(value) => Ok(value),
                    _ => Err(Self::Error::ContentMismatch),
                })
                .collect::<Result<Vec<f32>, _>>()
                .map(Self::Float),
            VariantScalarTypeId::Double => values
                .into_iter()
                .map(|value| match value {
                    Variant::Double(value) => Ok(value),
                    _ => Err(Self::Error::ContentMismatch),
                })
                .collect::<Result<Vec<f64>, _>>()
                .map(Self::Double),
            VariantScalarTypeId::String => values
                .into_iter()
                .map(|value| match value {
                    Variant::String(value) => Ok(value),
                    _ => Err(Self::Error::ContentMismatch),
                })
                .collect::<Result<Vec<UAString>, _>>()
                .map(Self::String),
            VariantScalarTypeId::DateTime => values
                .into_iter()
                .map(|value| match value {
                    Variant::DateTime(value) => Ok(*value),
                    _ => Err(Self::Error::ContentMismatch),
                })
                .collect::<Result<Vec<DateTime>, _>>()
                .map(Self::DateTime),
            VariantScalarTypeId::Guid => values
                .into_iter()
                .map(|value| match value {
                    Variant::Guid(value) => Ok(*value),
                    _ => Err(Self::Error::ContentMismatch),
                })
                .collect::<Result<Vec<Guid>, _>>()
                .map(Self::Guid),
            VariantScalarTypeId::ByteString => values
                .into_iter()
                .map(|value| match value {
                    Variant::ByteString(value) => Ok(value),
                    _ => Err(Self::Error::ContentMismatch),
                })
                .collect::<Result<Vec<ByteString>, _>>()
                .map(Self::ByteString),
            VariantScalarTypeId::XmlElement => values
                .into_iter()
                .map(|value| match value {
                    Variant::XmlElement(value) => Ok(value),
                    _ => Err(Self::Error::ContentMismatch),
                })
                .collect::<Result<Vec<XmlElement>, _>>()
                .map(Self::XmlElement),
            VariantScalarTypeId::NodeId => values
                .into_iter()
                .map(|value| match value {
                    Variant::NodeId(value) => Ok(*value),
                    _ => Err(Self::Error::ContentMismatch),
                })
                .collect::<Result<Vec<NodeId>, _>>()
                .map(Self::NodeId),
            VariantScalarTypeId::ExpandedNodeId => values
                .into_iter()
                .map(|value| match value {
                    Variant::ExpandedNodeId(value) => Ok(*value),
                    _ => Err(Self::Error::ContentMismatch),
                })
                .collect::<Result<Vec<ExpandedNodeId>, _>>()
                .map(Self::ExpandedNodeId),
            VariantScalarTypeId::StatusCode => values
                .into_iter()
                .map(|value| match value {
                    Variant::StatusCode(value) => Ok(value),
                    _ => Err(Self::Error::ContentMismatch),
                })
                .collect::<Result<Vec<StatusCode>, _>>()
                .map(Self::StatusCode),
            VariantScalarTypeId::QualifiedName => values
                .into_iter()
                .map(|value| match value {
                    Variant::QualifiedName(value) => Ok(*value),
                    _ => Err(Self::Error::ContentMismatch),
                })
                .collect::<Result<Vec<QualifiedName>, _>>()
                .map(Self::QualifiedName),
            VariantScalarTypeId::LocalizedText => values
                .into_iter()
                .map(|value| match value {
                    Variant::LocalizedText(value) => Ok(*value),
                    _ => Err(Self::Error::ContentMismatch),
                })
                .collect::<Result<Vec<LocalizedText>, _>>()
                .map(Self::LocalizedText),
            VariantScalarTypeId::ExtensionObject => values
                .into_iter()
                .map(|value| match value {
                    Variant::ExtensionObject(value) => Ok(value),
                    _ => Err(Self::Error::ContentMismatch),
                })
                .collect::<Result<Vec<ExtensionObject>, _>>()
                .map(Self::ExtensionObject),
            VariantScalarTypeId::DataValue => values
                .into_iter()
                .map(|value| match value {
                    Variant::DataValue(value) => Ok(*value),
                    _ => Err(Self::Error::ContentMismatch),
                })
                .collect::<Result<Vec<DataValue>, _>>()
                .map(Self::DataValue),
            VariantScalarTypeId::Variant => Ok(Self::Variant(values.into_iter().collect())),
            VariantScalarTypeId::DiagnosticInfo => values
                .into_iter()
                .map(|value| match value {
                    Variant::DiagnosticInfo(value) => Ok(*value),
                    _ => Err(Self::Error::ContentMismatch),
                })
                .collect::<Result<Vec<DiagnosticInfo>, _>>()
                .map(Self::DiagnosticInfo),
        }
    }
}

impl Values {
    /// Copy only the requested native elements and optional text suffix after admission.
    pub(super) fn select(
        &self,
        blocks: Blocks,
        length: usize,
        suffix: Option<(usize, usize)>,
        scope: &crate::admission::DecodeScope,
    ) -> Result<Self, StatusCode> {
        if let Some((first, last)) = suffix {
            let mut found = false;
            let values = match self {
                Self::String(values) => blocks
                    .collect_mapped(values, length, scope, |value, scope| {
                        match value.substring(first, last, scope) {
                            Ok(value) => {
                                found = true;
                                Ok(value)
                            }
                            Err(StatusCode::BadIndexRangeNoData) => Ok(UAString::null()),
                            Err(error) => Err(error),
                        }
                    })
                    .map(Self::String)?,
                Self::ByteString(values) => blocks
                    .collect_mapped(values, length, scope, |value, scope| {
                        match value.substring(first, last, scope) {
                            Ok(value) => {
                                found = true;
                                Ok(value)
                            }
                            Err(StatusCode::BadIndexRangeNoData) => Ok(ByteString::null()),
                            Err(error) => Err(error),
                        }
                    })
                    .map(Self::ByteString)?,
                _ => return Err(StatusCode::BadIndexRangeNoData),
            };
            return if found {
                Ok(values)
            } else {
                Err(StatusCode::BadIndexRangeNoData)
            };
        }
        match self {
            Self::Boolean(values) => blocks
                .collect_values(values, length, scope)
                .map(Self::Boolean),
            Self::SByte(values) => blocks
                .collect_values(values, length, scope)
                .map(Self::SByte),
            Self::Byte(values) => blocks.collect_values(values, length, scope).map(Self::Byte),
            Self::Int16(values) => blocks
                .collect_values(values, length, scope)
                .map(Self::Int16),
            Self::UInt16(values) => blocks
                .collect_values(values, length, scope)
                .map(Self::UInt16),
            Self::Int32(values) => blocks
                .collect_values(values, length, scope)
                .map(Self::Int32),
            Self::UInt32(values) => blocks
                .collect_values(values, length, scope)
                .map(Self::UInt32),
            Self::Int64(values) => blocks
                .collect_values(values, length, scope)
                .map(Self::Int64),
            Self::UInt64(values) => blocks
                .collect_values(values, length, scope)
                .map(Self::UInt64),
            Self::Float(values) => blocks
                .collect_values(values, length, scope)
                .map(Self::Float),
            Self::Double(values) => blocks
                .collect_values(values, length, scope)
                .map(Self::Double),
            Self::String(values) => blocks
                .collect_values(values, length, scope)
                .map(Self::String),
            Self::DateTime(values) => blocks
                .collect_values(values, length, scope)
                .map(Self::DateTime),
            Self::Guid(values) => blocks.collect_values(values, length, scope).map(Self::Guid),
            Self::ByteString(values) => blocks
                .collect_values(values, length, scope)
                .map(Self::ByteString),
            Self::XmlElement(values) => blocks
                .collect_values(values, length, scope)
                .map(Self::XmlElement),
            Self::NodeId(values) => blocks
                .collect_values(values, length, scope)
                .map(Self::NodeId),
            Self::ExpandedNodeId(values) => blocks
                .collect_values(values, length, scope)
                .map(Self::ExpandedNodeId),
            Self::StatusCode(values) => blocks
                .collect_values(values, length, scope)
                .map(Self::StatusCode),
            Self::QualifiedName(values) => blocks
                .collect_values(values, length, scope)
                .map(Self::QualifiedName),
            Self::LocalizedText(values) => blocks
                .collect_values(values, length, scope)
                .map(Self::LocalizedText),
            Self::ExtensionObject(values) => blocks
                .collect_values(values, length, scope)
                .map(Self::ExtensionObject),
            Self::DataValue(values) => blocks
                .collect_values(values, length, scope)
                .map(Self::DataValue),
            Self::Variant(values) => blocks
                .collect_values(values, length, scope)
                .map(Self::Variant),
            Self::DiagnosticInfo(values) => blocks
                .collect_values(values, length, scope)
                .map(Self::DiagnosticInfo),
        }
    }

    /// Construct one complete replacement without mutating the original native storage.
    pub(super) fn with_selection(
        &self,
        other: &Self,
        blocks: Blocks,
        suffix: Option<(usize, usize)>,
        scope: &crate::admission::DecodeScope,
    ) -> Result<Self, StatusCode> {
        if let Some((first, last)) = suffix {
            return match (self, other) {
                (Self::String(values), Self::String(other)) => blocks
                    .replaced_values(values, other, scope, |original, value, scope| {
                        original.replaced_substring(first, last, value, scope)
                    })
                    .map(Self::String),
                (Self::ByteString(values), Self::ByteString(other)) => blocks
                    .replaced_values(values, other, scope, |original, value, scope| {
                        original.replaced_substring(first, last, value, scope)
                    })
                    .map(Self::ByteString),
                _ => Err(StatusCode::BadTypeMismatch),
            };
        }
        match (self, other) {
            (Self::Boolean(values), Self::Boolean(other)) => blocks
                .replaced_values(values, other, scope, |_, value, scope| {
                    crate::admission::cloning::AdmittedClone::try_clone(value, scope)
                        .map_err(|error| error.status())
                })
                .map(Self::Boolean),
            (Self::SByte(values), Self::SByte(other)) => blocks
                .replaced_values(values, other, scope, |_, value, scope| {
                    crate::admission::cloning::AdmittedClone::try_clone(value, scope)
                        .map_err(|error| error.status())
                })
                .map(Self::SByte),
            (Self::Byte(values), Self::Byte(other)) => blocks
                .replaced_values(values, other, scope, |_, value, scope| {
                    crate::admission::cloning::AdmittedClone::try_clone(value, scope)
                        .map_err(|error| error.status())
                })
                .map(Self::Byte),
            (Self::Int16(values), Self::Int16(other)) => blocks
                .replaced_values(values, other, scope, |_, value, scope| {
                    crate::admission::cloning::AdmittedClone::try_clone(value, scope)
                        .map_err(|error| error.status())
                })
                .map(Self::Int16),
            (Self::UInt16(values), Self::UInt16(other)) => blocks
                .replaced_values(values, other, scope, |_, value, scope| {
                    crate::admission::cloning::AdmittedClone::try_clone(value, scope)
                        .map_err(|error| error.status())
                })
                .map(Self::UInt16),
            (Self::Int32(values), Self::Int32(other)) => blocks
                .replaced_values(values, other, scope, |_, value, scope| {
                    crate::admission::cloning::AdmittedClone::try_clone(value, scope)
                        .map_err(|error| error.status())
                })
                .map(Self::Int32),
            (Self::UInt32(values), Self::UInt32(other)) => blocks
                .replaced_values(values, other, scope, |_, value, scope| {
                    crate::admission::cloning::AdmittedClone::try_clone(value, scope)
                        .map_err(|error| error.status())
                })
                .map(Self::UInt32),
            (Self::Int64(values), Self::Int64(other)) => blocks
                .replaced_values(values, other, scope, |_, value, scope| {
                    crate::admission::cloning::AdmittedClone::try_clone(value, scope)
                        .map_err(|error| error.status())
                })
                .map(Self::Int64),
            (Self::UInt64(values), Self::UInt64(other)) => blocks
                .replaced_values(values, other, scope, |_, value, scope| {
                    crate::admission::cloning::AdmittedClone::try_clone(value, scope)
                        .map_err(|error| error.status())
                })
                .map(Self::UInt64),
            (Self::Float(values), Self::Float(other)) => blocks
                .replaced_values(values, other, scope, |_, value, scope| {
                    crate::admission::cloning::AdmittedClone::try_clone(value, scope)
                        .map_err(|error| error.status())
                })
                .map(Self::Float),
            (Self::Double(values), Self::Double(other)) => blocks
                .replaced_values(values, other, scope, |_, value, scope| {
                    crate::admission::cloning::AdmittedClone::try_clone(value, scope)
                        .map_err(|error| error.status())
                })
                .map(Self::Double),
            (Self::String(values), Self::String(other)) => blocks
                .replaced_values(values, other, scope, |_, value, scope| {
                    crate::admission::cloning::AdmittedClone::try_clone(value, scope)
                        .map_err(|error| error.status())
                })
                .map(Self::String),
            (Self::DateTime(values), Self::DateTime(other)) => blocks
                .replaced_values(values, other, scope, |_, value, scope| {
                    crate::admission::cloning::AdmittedClone::try_clone(value, scope)
                        .map_err(|error| error.status())
                })
                .map(Self::DateTime),
            (Self::Guid(values), Self::Guid(other)) => blocks
                .replaced_values(values, other, scope, |_, value, scope| {
                    crate::admission::cloning::AdmittedClone::try_clone(value, scope)
                        .map_err(|error| error.status())
                })
                .map(Self::Guid),
            (Self::ByteString(values), Self::ByteString(other)) => blocks
                .replaced_values(values, other, scope, |_, value, scope| {
                    crate::admission::cloning::AdmittedClone::try_clone(value, scope)
                        .map_err(|error| error.status())
                })
                .map(Self::ByteString),
            (Self::XmlElement(values), Self::XmlElement(other)) => blocks
                .replaced_values(values, other, scope, |_, value, scope| {
                    crate::admission::cloning::AdmittedClone::try_clone(value, scope)
                        .map_err(|error| error.status())
                })
                .map(Self::XmlElement),
            (Self::NodeId(values), Self::NodeId(other)) => blocks
                .replaced_values(values, other, scope, |_, value, scope| {
                    crate::admission::cloning::AdmittedClone::try_clone(value, scope)
                        .map_err(|error| error.status())
                })
                .map(Self::NodeId),
            (Self::ExpandedNodeId(values), Self::ExpandedNodeId(other)) => blocks
                .replaced_values(values, other, scope, |_, value, scope| {
                    crate::admission::cloning::AdmittedClone::try_clone(value, scope)
                        .map_err(|error| error.status())
                })
                .map(Self::ExpandedNodeId),
            (Self::StatusCode(values), Self::StatusCode(other)) => blocks
                .replaced_values(values, other, scope, |_, value, scope| {
                    crate::admission::cloning::AdmittedClone::try_clone(value, scope)
                        .map_err(|error| error.status())
                })
                .map(Self::StatusCode),
            (Self::QualifiedName(values), Self::QualifiedName(other)) => blocks
                .replaced_values(values, other, scope, |_, value, scope| {
                    crate::admission::cloning::AdmittedClone::try_clone(value, scope)
                        .map_err(|error| error.status())
                })
                .map(Self::QualifiedName),
            (Self::LocalizedText(values), Self::LocalizedText(other)) => blocks
                .replaced_values(values, other, scope, |_, value, scope| {
                    crate::admission::cloning::AdmittedClone::try_clone(value, scope)
                        .map_err(|error| error.status())
                })
                .map(Self::LocalizedText),
            (Self::ExtensionObject(values), Self::ExtensionObject(other)) => blocks
                .replaced_values(values, other, scope, |_, value, scope| {
                    crate::admission::cloning::AdmittedClone::try_clone(value, scope)
                        .map_err(|error| error.status())
                })
                .map(Self::ExtensionObject),
            (Self::DataValue(values), Self::DataValue(other)) => blocks
                .replaced_values(values, other, scope, |_, value, scope| {
                    crate::admission::cloning::AdmittedClone::try_clone(value, scope)
                        .map_err(|error| error.status())
                })
                .map(Self::DataValue),
            (Self::Variant(values), Self::Variant(other)) => blocks
                .replaced_values(values, other, scope, |_, value, scope| {
                    crate::admission::cloning::AdmittedClone::try_clone(value, scope)
                        .map_err(|error| error.status())
                })
                .map(Self::Variant),
            (Self::DiagnosticInfo(values), Self::DiagnosticInfo(other)) => blocks
                .replaced_values(values, other, scope, |_, value, scope| {
                    crate::admission::cloning::AdmittedClone::try_clone(value, scope)
                        .map_err(|error| error.status())
                })
                .map(Self::DiagnosticInfo),
            _ => Err(StatusCode::BadTypeMismatch),
        }
    }
}

#[cfg(feature = "json")]
impl crate::json::JsonEncodable for Values {
    fn encode(
        &self,
        stream: &mut crate::json::JsonStreamWriter<&mut dyn Write>,
        ctx: &Context<'_>,
    ) -> EncodingResult<()> {
        match self {
            Self::Boolean(values) => crate::json::JsonEncodable::encode(values, stream, ctx),
            Self::SByte(values) => crate::json::JsonEncodable::encode(values, stream, ctx),
            Self::Byte(values) => crate::json::JsonEncodable::encode(values, stream, ctx),
            Self::Int16(values) => crate::json::JsonEncodable::encode(values, stream, ctx),
            Self::UInt16(values) => crate::json::JsonEncodable::encode(values, stream, ctx),
            Self::Int32(values) => crate::json::JsonEncodable::encode(values, stream, ctx),
            Self::UInt32(values) => crate::json::JsonEncodable::encode(values, stream, ctx),
            Self::Int64(values) => crate::json::JsonEncodable::encode(values, stream, ctx),
            Self::UInt64(values) => crate::json::JsonEncodable::encode(values, stream, ctx),
            Self::Float(values) => crate::json::JsonEncodable::encode(values, stream, ctx),
            Self::Double(values) => crate::json::JsonEncodable::encode(values, stream, ctx),
            Self::String(values) => crate::json::JsonEncodable::encode(values, stream, ctx),
            Self::DateTime(values) => crate::json::JsonEncodable::encode(values, stream, ctx),
            Self::Guid(values) => crate::json::JsonEncodable::encode(values, stream, ctx),
            Self::ByteString(values) => crate::json::JsonEncodable::encode(values, stream, ctx),
            Self::XmlElement(values) => crate::json::JsonEncodable::encode(values, stream, ctx),
            Self::NodeId(values) => crate::json::JsonEncodable::encode(values, stream, ctx),
            Self::ExpandedNodeId(values) => crate::json::JsonEncodable::encode(values, stream, ctx),
            Self::StatusCode(values) => crate::json::JsonEncodable::encode(values, stream, ctx),
            Self::QualifiedName(values) => crate::json::JsonEncodable::encode(values, stream, ctx),
            Self::LocalizedText(values) => crate::json::JsonEncodable::encode(values, stream, ctx),
            Self::ExtensionObject(values) => {
                crate::json::JsonEncodable::encode(values, stream, ctx)
            }
            Self::DataValue(values) => crate::json::JsonEncodable::encode(values, stream, ctx),
            Self::Variant(values) => crate::json::JsonEncodable::encode(values, stream, ctx),
            Self::DiagnosticInfo(values) => crate::json::JsonEncodable::encode(values, stream, ctx),
        }
    }
}

#[cfg(feature = "json")]
impl Ref<'_> {
    /// Encode the actual borrowed element, retaining a Variant element's own type tag.
    pub(crate) fn encode_json_value(
        &self,
        stream: &mut crate::json::JsonStreamWriter<&mut dyn Write>,
        ctx: &Context<'_>,
    ) -> EncodingResult<()> {
        match self {
            Self::Boolean(value) => crate::json::JsonEncodable::encode(*value, stream, ctx),
            Self::SByte(value) => crate::json::JsonEncodable::encode(*value, stream, ctx),
            Self::Byte(value) => crate::json::JsonEncodable::encode(*value, stream, ctx),
            Self::Int16(value) => crate::json::JsonEncodable::encode(*value, stream, ctx),
            Self::UInt16(value) => crate::json::JsonEncodable::encode(*value, stream, ctx),
            Self::Int32(value) => crate::json::JsonEncodable::encode(*value, stream, ctx),
            Self::UInt32(value) => crate::json::JsonEncodable::encode(*value, stream, ctx),
            Self::Int64(value) => crate::json::JsonEncodable::encode(*value, stream, ctx),
            Self::UInt64(value) => crate::json::JsonEncodable::encode(*value, stream, ctx),
            Self::Float(value) => crate::json::JsonEncodable::encode(*value, stream, ctx),
            Self::Double(value) => crate::json::JsonEncodable::encode(*value, stream, ctx),
            Self::String(value) => crate::json::JsonEncodable::encode(*value, stream, ctx),
            Self::DateTime(value) => crate::json::JsonEncodable::encode(*value, stream, ctx),
            Self::Guid(value) => crate::json::JsonEncodable::encode(*value, stream, ctx),
            Self::ByteString(value) => crate::json::JsonEncodable::encode(*value, stream, ctx),
            Self::XmlElement(value) => crate::json::JsonEncodable::encode(*value, stream, ctx),
            Self::NodeId(value) => crate::json::JsonEncodable::encode(*value, stream, ctx),
            Self::ExpandedNodeId(value) => crate::json::JsonEncodable::encode(*value, stream, ctx),
            Self::StatusCode(value) => crate::json::JsonEncodable::encode(*value, stream, ctx),
            Self::QualifiedName(value) => crate::json::JsonEncodable::encode(*value, stream, ctx),
            Self::LocalizedText(value) => crate::json::JsonEncodable::encode(*value, stream, ctx),
            Self::ExtensionObject(value) => crate::json::JsonEncodable::encode(*value, stream, ctx),
            Self::DataValue(value) => crate::json::JsonEncodable::encode(*value, stream, ctx),
            Self::Variant(value) => crate::json::JsonEncodable::encode(*value, stream, ctx),
            Self::DiagnosticInfo(value) => crate::json::JsonEncodable::encode(*value, stream, ctx),
        }
    }
}

#[cfg(feature = "xml")]
impl Ref<'_> {
    pub(crate) fn encode_xml_element(
        &self,
        stream: &mut opcua_xml::encoding::writer::XmlStreamWriter<&mut dyn Write>,
        ctx: &Context<'_>,
    ) -> EncodingResult<()> {
        match self {
            Self::Boolean(value) => {
                stream.encode_child(<bool as crate::xml::encoding::XmlType>::TAG, *value, ctx)
            }
            Self::SByte(value) => {
                stream.encode_child(<i8 as crate::xml::encoding::XmlType>::TAG, *value, ctx)
            }
            Self::Byte(value) => {
                stream.encode_child(<u8 as crate::xml::encoding::XmlType>::TAG, *value, ctx)
            }
            Self::Int16(value) => {
                stream.encode_child(<i16 as crate::xml::encoding::XmlType>::TAG, *value, ctx)
            }
            Self::UInt16(value) => {
                stream.encode_child(<u16 as crate::xml::encoding::XmlType>::TAG, *value, ctx)
            }
            Self::Int32(value) => {
                stream.encode_child(<i32 as crate::xml::encoding::XmlType>::TAG, *value, ctx)
            }
            Self::UInt32(value) => {
                stream.encode_child(<u32 as crate::xml::encoding::XmlType>::TAG, *value, ctx)
            }
            Self::Int64(value) => {
                stream.encode_child(<i64 as crate::xml::encoding::XmlType>::TAG, *value, ctx)
            }
            Self::UInt64(value) => {
                stream.encode_child(<u64 as crate::xml::encoding::XmlType>::TAG, *value, ctx)
            }
            Self::Float(value) => {
                stream.encode_child(<f32 as crate::xml::encoding::XmlType>::TAG, *value, ctx)
            }
            Self::Double(value) => {
                stream.encode_child(<f64 as crate::xml::encoding::XmlType>::TAG, *value, ctx)
            }
            Self::String(value) => stream.encode_child(
                <UAString as crate::xml::encoding::XmlType>::TAG,
                *value,
                ctx,
            ),
            Self::DateTime(value) => stream.encode_child(
                <DateTime as crate::xml::encoding::XmlType>::TAG,
                *value,
                ctx,
            ),
            Self::Guid(value) => {
                stream.encode_child(<Guid as crate::xml::encoding::XmlType>::TAG, *value, ctx)
            }
            Self::ByteString(value) => stream.encode_child(
                <ByteString as crate::xml::encoding::XmlType>::TAG,
                *value,
                ctx,
            ),
            Self::XmlElement(value) => stream.encode_child(
                <XmlElement as crate::xml::encoding::XmlType>::TAG,
                *value,
                ctx,
            ),
            Self::NodeId(value) => {
                stream.encode_child(<NodeId as crate::xml::encoding::XmlType>::TAG, *value, ctx)
            }
            Self::ExpandedNodeId(value) => stream.encode_child(
                <ExpandedNodeId as crate::xml::encoding::XmlType>::TAG,
                *value,
                ctx,
            ),
            Self::StatusCode(value) => stream.encode_child(
                <StatusCode as crate::xml::encoding::XmlType>::TAG,
                *value,
                ctx,
            ),
            Self::QualifiedName(value) => stream.encode_child(
                <QualifiedName as crate::xml::encoding::XmlType>::TAG,
                *value,
                ctx,
            ),
            Self::LocalizedText(value) => stream.encode_child(
                <LocalizedText as crate::xml::encoding::XmlType>::TAG,
                *value,
                ctx,
            ),
            Self::ExtensionObject(value) => stream.encode_child(
                <ExtensionObject as crate::xml::encoding::XmlType>::TAG,
                *value,
                ctx,
            ),
            Self::DataValue(value) => stream.encode_child(
                <DataValue as crate::xml::encoding::XmlType>::TAG,
                *value,
                ctx,
            ),
            Self::Variant(value) => {
                stream.encode_child(<Variant as crate::xml::encoding::XmlType>::TAG, *value, ctx)
            }
            Self::DiagnosticInfo(value) => stream.encode_child(
                <DiagnosticInfo as crate::xml::encoding::XmlType>::TAG,
                *value,
                ctx,
            ),
        }
    }
}

impl Values {
    pub(crate) fn push_variant(&mut self, value: Variant) -> Result<(), crate::array::ArrayError> {
        match (self, value) {
            (Self::Boolean(values), Variant::Boolean(value)) => values.push(value),
            (Self::SByte(values), Variant::SByte(value)) => values.push(value),
            (Self::Byte(values), Variant::Byte(value)) => values.push(value),
            (Self::Int16(values), Variant::Int16(value)) => values.push(value),
            (Self::UInt16(values), Variant::UInt16(value)) => values.push(value),
            (Self::Int32(values), Variant::Int32(value)) => values.push(value),
            (Self::UInt32(values), Variant::UInt32(value)) => values.push(value),
            (Self::Int64(values), Variant::Int64(value)) => values.push(value),
            (Self::UInt64(values), Variant::UInt64(value)) => values.push(value),
            (Self::Float(values), Variant::Float(value)) => values.push(value),
            (Self::Double(values), Variant::Double(value)) => values.push(value),
            (Self::String(values), Variant::String(value)) => values.push(value),
            (Self::DateTime(values), Variant::DateTime(value)) => values.push(*value),
            (Self::Guid(values), Variant::Guid(value)) => values.push(*value),
            (Self::ByteString(values), Variant::ByteString(value)) => values.push(value),
            (Self::XmlElement(values), Variant::XmlElement(value)) => values.push(value),
            (Self::NodeId(values), Variant::NodeId(value)) => values.push(*value),
            (Self::ExpandedNodeId(values), Variant::ExpandedNodeId(value)) => values.push(*value),
            (Self::StatusCode(values), Variant::StatusCode(value)) => values.push(value),
            (Self::QualifiedName(values), Variant::QualifiedName(value)) => values.push(*value),
            (Self::LocalizedText(values), Variant::LocalizedText(value)) => values.push(*value),
            (Self::ExtensionObject(values), Variant::ExtensionObject(value)) => values.push(value),
            (Self::DataValue(values), Variant::DataValue(value)) => values.push(*value),
            (Self::Variant(values), value) => values.push(value),
            (Self::DiagnosticInfo(values), Variant::DiagnosticInfo(value)) => values.push(*value),
            _ => return Err(crate::array::ArrayError::ContentMismatch),
        }
        Ok(())
    }
}

impl Values {
    pub(crate) fn empty(kind: VariantScalarTypeId) -> Self {
        match kind {
            VariantScalarTypeId::Boolean => Self::Boolean(Vec::new()),
            VariantScalarTypeId::SByte => Self::SByte(Vec::new()),
            VariantScalarTypeId::Byte => Self::Byte(Vec::new()),
            VariantScalarTypeId::Int16 => Self::Int16(Vec::new()),
            VariantScalarTypeId::UInt16 => Self::UInt16(Vec::new()),
            VariantScalarTypeId::Int32 => Self::Int32(Vec::new()),
            VariantScalarTypeId::UInt32 => Self::UInt32(Vec::new()),
            VariantScalarTypeId::Int64 => Self::Int64(Vec::new()),
            VariantScalarTypeId::UInt64 => Self::UInt64(Vec::new()),
            VariantScalarTypeId::Float => Self::Float(Vec::new()),
            VariantScalarTypeId::Double => Self::Double(Vec::new()),
            VariantScalarTypeId::String => Self::String(Vec::new()),
            VariantScalarTypeId::DateTime => Self::DateTime(Vec::new()),
            VariantScalarTypeId::Guid => Self::Guid(Vec::new()),
            VariantScalarTypeId::ByteString => Self::ByteString(Vec::new()),
            VariantScalarTypeId::XmlElement => Self::XmlElement(Vec::new()),
            VariantScalarTypeId::NodeId => Self::NodeId(Vec::new()),
            VariantScalarTypeId::ExpandedNodeId => Self::ExpandedNodeId(Vec::new()),
            VariantScalarTypeId::StatusCode => Self::StatusCode(Vec::new()),
            VariantScalarTypeId::QualifiedName => Self::QualifiedName(Vec::new()),
            VariantScalarTypeId::LocalizedText => Self::LocalizedText(Vec::new()),
            VariantScalarTypeId::ExtensionObject => Self::ExtensionObject(Vec::new()),
            VariantScalarTypeId::DataValue => Self::DataValue(Vec::new()),
            VariantScalarTypeId::Variant => Self::Variant(Vec::new()),
            VariantScalarTypeId::DiagnosticInfo => Self::DiagnosticInfo(Vec::new()),
        }
    }
    /// Borrow one element without materializing an owned Variant.
    pub fn get(&self, index: usize) -> Option<Ref<'_>> {
        match self {
            Self::Boolean(values) => values.get(index).map(Ref::Boolean),
            Self::SByte(values) => values.get(index).map(Ref::SByte),
            Self::Byte(values) => values.get(index).map(Ref::Byte),
            Self::Int16(values) => values.get(index).map(Ref::Int16),
            Self::UInt16(values) => values.get(index).map(Ref::UInt16),
            Self::Int32(values) => values.get(index).map(Ref::Int32),
            Self::UInt32(values) => values.get(index).map(Ref::UInt32),
            Self::Int64(values) => values.get(index).map(Ref::Int64),
            Self::UInt64(values) => values.get(index).map(Ref::UInt64),
            Self::Float(values) => values.get(index).map(Ref::Float),
            Self::Double(values) => values.get(index).map(Ref::Double),
            Self::String(values) => values.get(index).map(Ref::String),
            Self::DateTime(values) => values.get(index).map(Ref::DateTime),
            Self::Guid(values) => values.get(index).map(Ref::Guid),
            Self::ByteString(values) => values.get(index).map(Ref::ByteString),
            Self::XmlElement(values) => values.get(index).map(Ref::XmlElement),
            Self::NodeId(values) => values.get(index).map(Ref::NodeId),
            Self::ExpandedNodeId(values) => values.get(index).map(Ref::ExpandedNodeId),
            Self::StatusCode(values) => values.get(index).map(Ref::StatusCode),
            Self::QualifiedName(values) => values.get(index).map(Ref::QualifiedName),
            Self::LocalizedText(values) => values.get(index).map(Ref::LocalizedText),
            Self::ExtensionObject(values) => values.get(index).map(Ref::ExtensionObject),
            Self::DataValue(values) => values.get(index).map(Ref::DataValue),
            Self::Variant(values) => values.get(index).map(Ref::Variant),
            Self::DiagnosticInfo(values) => values.get(index).map(Ref::DiagnosticInfo),
        }
    }
    pub(crate) fn try_reserve_exact(&mut self, count: usize) -> EncodingResult<()> {
        match self {
            Self::Boolean(values) => values.try_reserve_exact(count),
            Self::SByte(values) => values.try_reserve_exact(count),
            Self::Byte(values) => values.try_reserve_exact(count),
            Self::Int16(values) => values.try_reserve_exact(count),
            Self::UInt16(values) => values.try_reserve_exact(count),
            Self::Int32(values) => values.try_reserve_exact(count),
            Self::UInt32(values) => values.try_reserve_exact(count),
            Self::Int64(values) => values.try_reserve_exact(count),
            Self::UInt64(values) => values.try_reserve_exact(count),
            Self::Float(values) => values.try_reserve_exact(count),
            Self::Double(values) => values.try_reserve_exact(count),
            Self::String(values) => values.try_reserve_exact(count),
            Self::DateTime(values) => values.try_reserve_exact(count),
            Self::Guid(values) => values.try_reserve_exact(count),
            Self::ByteString(values) => values.try_reserve_exact(count),
            Self::XmlElement(values) => values.try_reserve_exact(count),
            Self::NodeId(values) => values.try_reserve_exact(count),
            Self::ExpandedNodeId(values) => values.try_reserve_exact(count),
            Self::StatusCode(values) => values.try_reserve_exact(count),
            Self::QualifiedName(values) => values.try_reserve_exact(count),
            Self::LocalizedText(values) => values.try_reserve_exact(count),
            Self::ExtensionObject(values) => values.try_reserve_exact(count),
            Self::DataValue(values) => values.try_reserve_exact(count),
            Self::Variant(values) => values.try_reserve_exact(count),
            Self::DiagnosticInfo(values) => values.try_reserve_exact(count),
        }
        .map_err(|_| {
            Error::new(
                StatusCode::BadOutOfMemory,
                "Cannot allocate native array storage",
            )
        })
    }
}

impl crate::UaNullable for Values {}
impl From<Vec<uuid::Uuid>> for Values {
    fn from(values: Vec<uuid::Uuid>) -> Self {
        Self::Guid(values.into_iter().map(Guid::from).collect())
    }
}
impl From<Vec<crate::DateTimeUtc>> for Values {
    fn from(values: Vec<crate::DateTimeUtc>) -> Self {
        Self::DateTime(values.into_iter().map(DateTime::from).collect())
    }
}

impl crate::admission::cloning::AdmittedClone for Values {
    fn try_clone(&self, scope: &crate::admission::DecodeScope) -> crate::EncodingResult<Self> {
        match self {
            Self::Boolean(value) => Ok(Self::Boolean(
                crate::admission::cloning::AdmittedClone::try_clone(value, scope)?,
            )),
            Self::SByte(value) => Ok(Self::SByte(
                crate::admission::cloning::AdmittedClone::try_clone(value, scope)?,
            )),
            Self::Byte(value) => Ok(Self::Byte(
                crate::admission::cloning::AdmittedClone::try_clone(value, scope)?,
            )),
            Self::Int16(value) => Ok(Self::Int16(
                crate::admission::cloning::AdmittedClone::try_clone(value, scope)?,
            )),
            Self::UInt16(value) => Ok(Self::UInt16(
                crate::admission::cloning::AdmittedClone::try_clone(value, scope)?,
            )),
            Self::Int32(value) => Ok(Self::Int32(
                crate::admission::cloning::AdmittedClone::try_clone(value, scope)?,
            )),
            Self::UInt32(value) => Ok(Self::UInt32(
                crate::admission::cloning::AdmittedClone::try_clone(value, scope)?,
            )),
            Self::Int64(value) => Ok(Self::Int64(
                crate::admission::cloning::AdmittedClone::try_clone(value, scope)?,
            )),
            Self::UInt64(value) => Ok(Self::UInt64(
                crate::admission::cloning::AdmittedClone::try_clone(value, scope)?,
            )),
            Self::Float(value) => Ok(Self::Float(
                crate::admission::cloning::AdmittedClone::try_clone(value, scope)?,
            )),
            Self::Double(value) => Ok(Self::Double(
                crate::admission::cloning::AdmittedClone::try_clone(value, scope)?,
            )),
            Self::String(value) => Ok(Self::String(
                crate::admission::cloning::AdmittedClone::try_clone(value, scope)?,
            )),
            Self::DateTime(value) => Ok(Self::DateTime(
                crate::admission::cloning::AdmittedClone::try_clone(value, scope)?,
            )),
            Self::Guid(value) => Ok(Self::Guid(
                crate::admission::cloning::AdmittedClone::try_clone(value, scope)?,
            )),
            Self::ByteString(value) => Ok(Self::ByteString(
                crate::admission::cloning::AdmittedClone::try_clone(value, scope)?,
            )),
            Self::XmlElement(value) => Ok(Self::XmlElement(
                crate::admission::cloning::AdmittedClone::try_clone(value, scope)?,
            )),
            Self::NodeId(value) => Ok(Self::NodeId(
                crate::admission::cloning::AdmittedClone::try_clone(value, scope)?,
            )),
            Self::ExpandedNodeId(value) => Ok(Self::ExpandedNodeId(
                crate::admission::cloning::AdmittedClone::try_clone(value, scope)?,
            )),
            Self::StatusCode(value) => Ok(Self::StatusCode(
                crate::admission::cloning::AdmittedClone::try_clone(value, scope)?,
            )),
            Self::QualifiedName(value) => Ok(Self::QualifiedName(
                crate::admission::cloning::AdmittedClone::try_clone(value, scope)?,
            )),
            Self::LocalizedText(value) => Ok(Self::LocalizedText(
                crate::admission::cloning::AdmittedClone::try_clone(value, scope)?,
            )),
            Self::ExtensionObject(value) => Ok(Self::ExtensionObject(
                crate::admission::cloning::AdmittedClone::try_clone(value, scope)?,
            )),
            Self::DataValue(value) => Ok(Self::DataValue(
                crate::admission::cloning::AdmittedClone::try_clone(value, scope)?,
            )),
            Self::Variant(value) => Ok(Self::Variant(
                crate::admission::cloning::AdmittedClone::try_clone(value, scope)?,
            )),
            Self::DiagnosticInfo(value) => Ok(Self::DiagnosticInfo(
                crate::admission::cloning::AdmittedClone::try_clone(value, scope)?,
            )),
        }
    }
}
