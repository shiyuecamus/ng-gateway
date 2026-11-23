//! Utilities for JSON encoding variants.

use crate::array::values::Values;
use std::io::{Cursor, Read};
use struson::reader::ReaderSettings;

use crate::extension_object::ExtensionObject;
use crate::{
    json::*, ByteString, DataValue, DateTime, DiagnosticInfo, EncodingResult, Error,
    ExpandedNodeId, Guid, LocalizedText, NodeId, QualifiedName, StatusCode, UAString, Variant,
    VariantScalarTypeId, XmlElement,
};

impl Variant {
    /// JSON serialize the value of a variant using OPC-UA JSON encoding.
    ///
    /// Note that this serializes just the _value_. To include the type ID,
    /// use [`JsonEncodable::encode`].
    pub fn serialize_variant_value(
        &self,
        stream: &mut JsonStreamWriter<&mut dyn std::io::Write>,
        ctx: &crate::Context<'_>,
    ) -> crate::EncodingResult<()> {
        match self {
            Variant::Reserved(_) => {
                return Err(Error::encoding("reserved Variant IDs cannot be encoded"))
            }
            Variant::Empty => stream.null_value()?,
            Variant::Boolean(v) => JsonEncodable::encode(v, stream, ctx)?,
            Variant::SByte(v) => JsonEncodable::encode(v, stream, ctx)?,
            Variant::Byte(v) => JsonEncodable::encode(v, stream, ctx)?,
            Variant::Int16(v) => JsonEncodable::encode(v, stream, ctx)?,
            Variant::UInt16(v) => JsonEncodable::encode(v, stream, ctx)?,
            Variant::Int32(v) => JsonEncodable::encode(v, stream, ctx)?,
            Variant::UInt32(v) => JsonEncodable::encode(v, stream, ctx)?,
            Variant::Int64(v) => JsonEncodable::encode(v, stream, ctx)?,
            Variant::UInt64(v) => JsonEncodable::encode(v, stream, ctx)?,
            Variant::Float(v) => JsonEncodable::encode(v, stream, ctx)?,
            Variant::Double(v) => JsonEncodable::encode(v, stream, ctx)?,
            Variant::String(v) => JsonEncodable::encode(v, stream, ctx)?,
            Variant::DateTime(v) => JsonEncodable::encode(v, stream, ctx)?,
            Variant::Guid(v) => JsonEncodable::encode(v, stream, ctx)?,
            Variant::StatusCode(v) => JsonEncodable::encode(v, stream, ctx)?,
            Variant::ByteString(v) => JsonEncodable::encode(v, stream, ctx)?,
            Variant::XmlElement(v) => JsonEncodable::encode(v, stream, ctx)?,
            Variant::QualifiedName(v) => JsonEncodable::encode(v, stream, ctx)?,
            Variant::LocalizedText(v) => JsonEncodable::encode(v, stream, ctx)?,
            Variant::NodeId(v) => JsonEncodable::encode(v, stream, ctx)?,
            Variant::ExpandedNodeId(v) => JsonEncodable::encode(v, stream, ctx)?,
            Variant::ExtensionObject(v) => JsonEncodable::encode(v, stream, ctx)?,
            Variant::DataValue(v) => JsonEncodable::encode(v, stream, ctx)?,
            Variant::DiagnosticInfo(v) => JsonEncodable::encode(v, stream, ctx)?,
            Variant::Array(array) => JsonEncodable::encode(array.values(), stream, ctx)?,
        }

        Ok(())
    }
}

impl JsonEncodable for Variant {
    fn encode(
        &self,
        stream: &mut JsonStreamWriter<&mut dyn std::io::Write>,
        ctx: &crate::Context<'_>,
    ) -> crate::EncodingResult<()> {
        let type_id = match self.type_id() {
            crate::VariantTypeId::ReservedScalar(_) | crate::VariantTypeId::ReservedArray(_, _) => {
                return Err(Error::encoding("reserved Variant IDs cannot be encoded"))
            }
            crate::VariantTypeId::Empty => {
                stream.null_value()?;
                return Ok(());
            }
            crate::VariantTypeId::Scalar(s) => s,
            crate::VariantTypeId::Array(s, _) => s,
        };

        stream.begin_object()?;

        stream.name("Type")?;
        stream.number_value(type_id as u32)?;

        if let Variant::Array(array) = self {
            if let Some(dimensions) = array.dimensions().filter(|_| !array.is_empty()) {
                stream.name("Dimensions")?;
                stream.begin_array()?;
                for dimension in dimensions {
                    stream.number_value(*dimension)?;
                }
                stream.end_array()?;
            }
            stream.name("Body")?;
            JsonEncodable::encode(array.values(), stream, ctx)?;
        } else {
            stream.name("Body")?;
            self.serialize_variant_value(stream, ctx)?;
        }
        stream.end_object()?;

        Ok(())
    }
}

enum VariantOrArray {
    Single(Variant),
    Array(Values),
}

impl JsonDecodable for Variant {
    fn decode(
        stream: &mut JsonStreamReader<&mut dyn std::io::Read>,
        ctx: &Context<'_>,
    ) -> EncodingResult<Self> {
        if stream.peek()? == ValueType::Null {
            stream.next_null()?;
            return Ok(Self::Empty);
        }

        stream.begin_object()?;

        fn dec_body<T>(
            stream: &mut JsonStreamReader<&mut dyn std::io::Read>,
            ctx: &Context<'_>,
        ) -> EncodingResult<VariantOrArray>
        where
            T: Into<Variant> + JsonDecodable + Default,
            Values: From<Vec<T>>,
        {
            match stream.peek()? {
                ValueType::Array => {
                    let mut res = Vec::new();
                    stream.begin_array()?;
                    while stream.has_next()? {
                        if res.len() == ctx.options().max_array_length {
                            return Err(Error::decoding(
                                "JSON array exceeds native element policy",
                            ));
                        }
                        res.try_reserve(1).map_err(|_| {
                            Error::new(
                                StatusCode::BadOutOfMemory,
                                "Cannot allocate native JSON array",
                            )
                        })?;
                        res.push(T::decode(stream, ctx)?);
                    }
                    stream.end_array()?;
                    Ok(VariantOrArray::Array(Values::from(res)))
                }
                ValueType::Null => {
                    stream.next_null()?;
                    Ok(VariantOrArray::Single(T::default().into()))
                }
                _ => Ok(VariantOrArray::Single(T::decode(stream, ctx)?.into())),
            }
        }

        fn dec_body_dyn(
            stream: &mut JsonStreamReader<&mut dyn std::io::Read>,
            ctx: &Context<'_>,
            type_id: VariantScalarTypeId,
        ) -> EncodingResult<VariantOrArray> {
            match type_id {
                VariantScalarTypeId::Boolean => dec_body::<bool>(stream, ctx),
                VariantScalarTypeId::SByte => dec_body::<i8>(stream, ctx),
                VariantScalarTypeId::Byte => dec_body::<u8>(stream, ctx),
                VariantScalarTypeId::Int16 => dec_body::<i16>(stream, ctx),
                VariantScalarTypeId::UInt16 => dec_body::<u16>(stream, ctx),
                VariantScalarTypeId::Int32 => dec_body::<i32>(stream, ctx),
                VariantScalarTypeId::UInt32 => dec_body::<u32>(stream, ctx),
                VariantScalarTypeId::Int64 => dec_body::<i64>(stream, ctx),
                VariantScalarTypeId::UInt64 => dec_body::<u64>(stream, ctx),
                VariantScalarTypeId::Float => dec_body::<f32>(stream, ctx),
                VariantScalarTypeId::Double => dec_body::<f64>(stream, ctx),
                VariantScalarTypeId::String => dec_body::<UAString>(stream, ctx),
                VariantScalarTypeId::DateTime => dec_body::<DateTime>(stream, ctx),
                VariantScalarTypeId::Guid => dec_body::<Guid>(stream, ctx),
                VariantScalarTypeId::ByteString => dec_body::<ByteString>(stream, ctx),
                VariantScalarTypeId::XmlElement => dec_body::<XmlElement>(stream, ctx),
                VariantScalarTypeId::NodeId => dec_body::<NodeId>(stream, ctx),
                VariantScalarTypeId::ExpandedNodeId => dec_body::<ExpandedNodeId>(stream, ctx),
                VariantScalarTypeId::StatusCode => dec_body::<StatusCode>(stream, ctx),
                VariantScalarTypeId::QualifiedName => dec_body::<QualifiedName>(stream, ctx),
                VariantScalarTypeId::LocalizedText => dec_body::<LocalizedText>(stream, ctx),
                VariantScalarTypeId::ExtensionObject => dec_body::<ExtensionObject>(stream, ctx),
                VariantScalarTypeId::DataValue => dec_body::<DataValue>(stream, ctx),
                VariantScalarTypeId::Variant => match dec_body::<Variant>(stream, ctx)? {
                    VariantOrArray::Array(values) => Ok(VariantOrArray::Array(values)),
                    VariantOrArray::Single(_) => {
                        Err(Error::decoding("Scalar Variant nesting is invalid"))
                    }
                },
                VariantScalarTypeId::DiagnosticInfo => dec_body::<DiagnosticInfo>(stream, ctx),
            }
        }

        let mut type_id = None;
        let mut value = None;
        let mut dimensions: Option<Vec<u32>> = None;
        let mut raw_value = None;
        while stream.has_next()? {
            match stream.next_name()? {
                "Type" => {
                    let ty: u32 = stream.next_number()??;
                    if ty != 0 {
                        type_id = Some(VariantScalarTypeId::try_from(ty).map_err(|_| {
                            Error::decoding(format!("Unexpected variant type: {ty}"))
                        })?);
                    }
                }
                "Body" => {
                    if let Some(type_id) = type_id {
                        value = Some(dec_body_dyn(stream, ctx, type_id)?);
                    } else {
                        raw_value = Some(consume_raw_value(stream, ctx)?);
                    }
                }
                "Dimensions" => {
                    dimensions = JsonDecodable::decode(stream, ctx)?;
                }
                _ => {
                    stream.skip_value()?;
                }
            }
        }

        let Some(type_id) = type_id else {
            stream.end_object()?;
            return Ok(Variant::Empty);
        };

        if let Some(raw_value) = raw_value {
            let mut cursor = Cursor::new(raw_value.as_slice());
            let mut inner_stream = JsonStreamReader::new_custom(
                &mut cursor as &mut dyn Read,
                ReaderSettings {
                    restrict_number_values: false,
                    ..ReaderSettings::default()
                },
            );
            value = Some(dec_body_dyn(&mut inner_stream, ctx, type_id)?);
        }

        if type_id == VariantScalarTypeId::Variant
            && !matches!(&value, Some(VariantOrArray::Array(_)))
        {
            return Err(Error::decoding("Scalar Variant nesting is invalid"));
        }
        let value = value.unwrap_or_else(|| {
            VariantOrArray::Single(match type_id {
                VariantScalarTypeId::Boolean => Variant::from(bool::default()),
                VariantScalarTypeId::SByte => Variant::from(i8::default()),
                VariantScalarTypeId::Byte => Variant::from(u8::default()),
                VariantScalarTypeId::Int16 => Variant::from(i16::default()),
                VariantScalarTypeId::UInt16 => Variant::from(u16::default()),
                VariantScalarTypeId::Int32 => Variant::from(i32::default()),
                VariantScalarTypeId::UInt32 => Variant::from(u32::default()),
                VariantScalarTypeId::Int64 => Variant::from(i64::default()),
                VariantScalarTypeId::UInt64 => Variant::from(u64::default()),
                VariantScalarTypeId::Float => Variant::from(f32::default()),
                VariantScalarTypeId::Double => Variant::from(f64::default()),
                VariantScalarTypeId::String => Variant::from(UAString::default()),
                VariantScalarTypeId::DateTime => Variant::from(DateTime::default()),
                VariantScalarTypeId::Guid => Variant::from(Guid::default()),
                VariantScalarTypeId::ByteString => Variant::from(ByteString::default()),
                VariantScalarTypeId::XmlElement => Variant::from(XmlElement::default()),
                VariantScalarTypeId::NodeId => Variant::from(NodeId::default()),
                VariantScalarTypeId::ExpandedNodeId => Variant::from(ExpandedNodeId::default()),
                VariantScalarTypeId::StatusCode => Variant::from(StatusCode::default()),
                VariantScalarTypeId::QualifiedName => Variant::from(QualifiedName::default()),
                VariantScalarTypeId::LocalizedText => Variant::from(LocalizedText::default()),
                VariantScalarTypeId::ExtensionObject => Variant::from(ExtensionObject::default()),
                VariantScalarTypeId::DataValue => Variant::from(DataValue::default()),
                VariantScalarTypeId::Variant => Variant::Empty,
                VariantScalarTypeId::DiagnosticInfo => Variant::from(DiagnosticInfo::default()),
            })
        });

        let variant = match (value, dimensions) {
            (VariantOrArray::Single(variant), None) => variant,
            (VariantOrArray::Single(_), Some(_)) => {
                return Err(Error::decoding(
                    "Unexpected dimensions for scalar variant value during json decoding",
                ));
            }
            (VariantOrArray::Array(values), dimensions) => Variant::from(
                crate::Array::try_from((values, dimensions)).map_err(Error::decoding)?,
            ),
        };

        stream.end_object()?;

        Ok(variant)
    }
}
