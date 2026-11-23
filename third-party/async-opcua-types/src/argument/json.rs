//! Argument JSON preserves field defaults and admits dimensions before their element decoder.

use super::{Argument, ArgumentField, DimensionBuffer};
use crate::{
    json::{
        JsonDecodable, JsonEncodable, JsonReader, JsonStreamReader, JsonStreamWriter, JsonWriter,
        ValueType,
    },
    Context, EncodingResult, Error, LocalizedText, NodeId, StatusCode, UAString, UaNullable,
};
use std::io::{Read, Write};

impl Argument {
    /// Decode an unordered dimension field with its original backing owner intact.
    fn json_dimensions(
        stream: &mut JsonStreamReader<&mut dyn Read>,
        ctx: &Context<'_>,
        known_rank: Option<i32>,
    ) -> EncodingResult<Option<DimensionBuffer>> {
        if stream.peek()? == ValueType::Null {
            stream.next_null()?;
            return Ok(None);
        }
        let mut dimensions: Option<DimensionBuffer> = None;
        stream.begin_array()?;
        while stream.has_next()? {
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
            buffer.decode_push(ctx.options().max_array_length, || {
                <u32 as JsonDecodable>::decode(stream, ctx)
            })?;
        }
        stream.end_array()?;
        Ok(dimensions)
    }
}

impl JsonDecodable for Argument {
    fn decode(
        stream: &mut JsonStreamReader<&mut dyn Read>,
        ctx: &Context<'_>,
    ) -> EncodingResult<Self> {
        let _depth = ctx.options().depth_lock()?;
        let mut value = Self::default();
        let mut dimensions = None;
        let mut seen = 0;
        stream.begin_object()?;
        while stream.has_next()? {
            let Some(field) = ArgumentField::claim(&mut seen, stream.next_name()?)? else {
                stream.skip_value()?;
                continue;
            };
            match field {
                ArgumentField::Name => {
                    value.name = <UAString as JsonDecodable>::decode(stream, ctx)?
                }
                ArgumentField::DataType => {
                    value.data_type = <NodeId as JsonDecodable>::decode(stream, ctx)?
                }
                ArgumentField::ValueRank => {
                    value.value_rank = <i32 as JsonDecodable>::decode(stream, ctx)?;
                    Self::expected_dimensions(value.value_rank, ctx.options().max_array_length)
                        .map_err(|error| error.into_error(StatusCode::BadDecodingError))?;
                }
                ArgumentField::ArrayDimensions => {
                    let known_rank = if seen & 4 != 0 {
                        Some(value.value_rank)
                    } else {
                        None
                    };
                    dimensions = Self::json_dimensions(stream, ctx, known_rank)?;
                }
                ArgumentField::Description => {
                    value.description = <LocalizedText as JsonDecodable>::decode(stream, ctx)?
                }
            }
        }
        stream.end_object()?;
        value.array_dimensions = Self::finish_dimensions(value.value_rank, dimensions, ctx)?;
        Ok(value)
    }
}

impl JsonEncodable for Argument {
    fn encode(
        &self,
        stream: &mut JsonStreamWriter<&mut dyn Write>,
        ctx: &Context<'_>,
    ) -> EncodingResult<()> {
        self.validate(ctx)
            .map_err(|error| error.into_error(StatusCode::BadEncodingError))?;
        stream.begin_object()?;
        if !self.name.is_ua_null() {
            stream.name("Name")?;
            JsonEncodable::encode(&self.name, stream, ctx)?;
        }
        if !self.data_type.is_ua_null() {
            stream.name("DataType")?;
            JsonEncodable::encode(&self.data_type, stream, ctx)?;
        }
        if !self.value_rank.is_ua_null() {
            stream.name("ValueRank")?;
            JsonEncodable::encode(&self.value_rank, stream, ctx)?;
        }
        if self.value_rank > 0 {
            stream.name("ArrayDimensions")?;
            JsonEncodable::encode(&self.array_dimensions, stream, ctx)?;
        }
        if !self.description.is_ua_null() {
            stream.name("Description")?;
            JsonEncodable::encode(&self.description, stream, ctx)?;
        }
        stream.end_object()?;
        Ok(())
    }
}
