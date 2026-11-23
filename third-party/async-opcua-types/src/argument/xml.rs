//! Argument XML preserves null/empty meanings without an unbounded temporary dimension vector.

use super::{Argument, ArgumentField, DimensionBuffer};
use std::io::{Read, Write};
use {
    crate::xml::encoding::XmlDecodable, crate::xml::encoding::XmlEncodable,
    crate::xml::encoding::XmlReadExt, crate::xml::encoding::XmlType,
    crate::xml::encoding::XmlWriteExt, crate::Context, crate::EncodingResult, crate::Error,
    crate::LocalizedText, crate::NodeId, crate::StatusCode, crate::UAString, crate::UaNullable,
};

impl XmlType for Argument {
    const TAG: &'static str = "Argument";
}

impl Argument {
    /// Empty XML children still consume an element and encode the defined UInt32 default zero.
    fn xml_dimensions(
        stream: &mut opcua_xml::encoding::reader::XmlStreamReader<&mut dyn Read>,
        ctx: &Context<'_>,
        known_rank: Option<i32>,
    ) -> EncodingResult<Option<DimensionBuffer>> {
        let mut dimensions: Option<DimensionBuffer> = None;
        stream.iter_children_include_empty(
            |name, reader, ctx| {
                if name != "UInt32" {
                    return Err(Error::decoding("Argument dimension element is not UInt32"));
                }
                let count = dimensions.as_ref().map_or(0, DimensionBuffer::len);
                if let Some(rank) = known_rank {
                    let expected = Self::expected_dimensions(rank, ctx.options().max_array_length)
                        .map_err(|error| error.into_error(StatusCode::BadDecodingError))?;
                    if count >= expected {
                        return Err(Error::decoding(
                            "Argument dimension count exceeds ValueRank",
                        ));
                    }
                }
                if dimensions.is_none() {
                    let mut buffer = DimensionBuffer::new(ctx)?;
                    if let Some(rank) = known_rank {
                        buffer.reserve_exact(
                            Self::expected_dimensions(rank, ctx.options().max_array_length)
                                .map_err(|error| error.into_error(StatusCode::BadDecodingError))?,
                        )?;
                    }
                    dimensions = Some(buffer);
                }
                let buffer = dimensions
                    .as_mut()
                    .ok_or_else(|| Error::decoding("Missing dimension buffer"))?;
                buffer.decode_push(ctx.options().max_array_length, || match reader {
                    Some(reader) => <u32 as XmlDecodable>::decode(reader, ctx),
                    None => Ok(0),
                })
            },
            ctx,
        )?;
        Ok(dimensions)
    }
}

impl XmlDecodable for Argument {
    fn decode(
        stream: &mut opcua_xml::encoding::reader::XmlStreamReader<&mut dyn Read>,
        ctx: &Context<'_>,
    ) -> EncodingResult<Self> {
        let _depth = ctx.options().depth_lock()?;
        let mut value = Self::default();
        let mut dimensions = None;
        let mut seen = 0;
        stream.iter_children_include_empty(
            |name, reader, ctx| {
                let Some(field) = ArgumentField::claim(&mut seen, &name)? else {
                    if let Some(reader) = reader {
                        reader.skip_value()?;
                    }
                    return Ok(());
                };
                match field {
                    ArgumentField::Name => {
                        value.name = match reader {
                            Some(reader) => <UAString as XmlDecodable>::decode(reader, ctx)?,
                            None => UAString::null(),
                        }
                    }
                    ArgumentField::DataType => {
                        value.data_type = match reader {
                            Some(reader) => <NodeId as XmlDecodable>::decode(reader, ctx)?,
                            None => NodeId::null(),
                        }
                    }
                    ArgumentField::ValueRank => {
                        value.value_rank = match reader {
                            Some(reader) => <i32 as XmlDecodable>::decode(reader, ctx)?,
                            None => 0,
                        };
                        Self::expected_dimensions(value.value_rank, ctx.options().max_array_length)
                            .map_err(|error| error.into_error(StatusCode::BadDecodingError))?;
                    }
                    ArgumentField::ArrayDimensions => {
                        let known_rank = if seen & 4 != 0 {
                            Some(value.value_rank)
                        } else {
                            None
                        };
                        dimensions = match reader {
                            Some(reader) => Self::xml_dimensions(reader, ctx, known_rank)?,
                            None => None,
                        };
                    }
                    ArgumentField::Description => {
                        value.description = match reader {
                            Some(reader) => <LocalizedText as XmlDecodable>::decode(reader, ctx)?,
                            None => LocalizedText::null(),
                        }
                    }
                }
                Ok(())
            },
            ctx,
        )?;
        value.array_dimensions = Self::finish_dimensions(value.value_rank, dimensions, ctx)?;
        Ok(value)
    }
}

impl XmlEncodable for Argument {
    fn encode(
        &self,
        stream: &mut opcua_xml::encoding::writer::XmlStreamWriter<&mut dyn Write>,
        ctx: &Context<'_>,
    ) -> EncodingResult<()> {
        self.validate(ctx)
            .map_err(|error| error.into_error(StatusCode::BadEncodingError))?;
        if !self.name.is_ua_null() {
            stream.encode_child("Name", &self.name, ctx)?;
        }
        if !self.data_type.is_ua_null() {
            stream.encode_child("DataType", &self.data_type, ctx)?;
        }
        if !self.value_rank.is_ua_null() {
            stream.encode_child("ValueRank", &self.value_rank, ctx)?;
        }
        if self.value_rank > 0 {
            stream.encode_child("ArrayDimensions", &self.array_dimensions, ctx)?;
        }
        if !self.description.is_ua_null() {
            stream.encode_child("Description", &self.description, ctx)?;
        }
        Ok(())
    }
}
