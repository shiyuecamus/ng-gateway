//! Enabled with the "json" feature.
//!
//! Core utilities for JSON encoding and decoding from OPC-UA JSON.

use std::io::{Cursor, Read, Write};

pub use crate::Context;
pub use struson::{
    json_path,
    reader::{JsonReader, JsonStreamReader, ValueType},
    writer::{JsonStreamWriter, JsonWriter},
};
use struson::{
    reader::ReaderSettings,
    writer::{JsonNumberError, StringValueWriter},
};

use crate::admission::buffer::{ByteBuffer, StagedVec};
use crate::{EncodingResult, Error, UaNullable};

/// Trait for OPC-UA json encoding.
pub trait JsonEncodable: UaNullable {
    #[allow(unused)]
    /// Write the type to the provided JSON writer.
    fn encode(
        &self,
        stream: &mut JsonStreamWriter<&mut dyn Write>,
        ctx: &crate::Context<'_>,
    ) -> EncodingResult<()>;
}

impl From<struson::reader::ReaderError> for Error {
    fn from(value: struson::reader::ReaderError) -> Self {
        Self::decoding(value)
    }
}

impl From<JsonNumberError> for Error {
    fn from(value: JsonNumberError) -> Self {
        Self::encoding(value)
    }
}

impl From<struson::reader::TransferError> for Error {
    fn from(value: struson::reader::TransferError) -> Self {
        Self::decoding(value)
    }
}

/// Trait for decoding a type from a JSON stream.
///
/// Construct readers with `restrict_number_values: false` to admit the complete
/// Float/Double exponent range. The typed decoders reject overflow and underflow;
/// stream size and nesting limits remain the caller's responsibility.
pub trait JsonDecodable: Sized {
    #[allow(unused)]
    /// Decode Self from a JSON stream.
    fn decode(
        stream: &mut JsonStreamReader<&mut dyn Read>,
        ctx: &Context<'_>,
    ) -> EncodingResult<Self>;
}

impl<T> JsonEncodable for Option<T>
where
    T: JsonEncodable,
{
    fn encode(
        &self,
        stream: &mut JsonStreamWriter<&mut dyn Write>,
        ctx: &crate::Context<'_>,
    ) -> EncodingResult<()> {
        match self {
            Some(s) => s.encode(stream, ctx),
            None => Ok(stream.null_value()?),
        }
    }
}

impl<T> JsonDecodable for Option<T>
where
    T: JsonDecodable,
{
    fn decode(
        stream: &mut JsonStreamReader<&mut dyn Read>,
        ctx: &Context<'_>,
    ) -> EncodingResult<Self> {
        match stream.peek()? {
            ValueType::Null => {
                stream.next_null()?;
                Ok(None)
            }
            _ => Ok(Some(T::decode(stream, ctx)?)),
        }
    }
}

impl<T> JsonEncodable for Vec<T>
where
    T: JsonEncodable,
{
    fn encode(
        &self,
        stream: &mut JsonStreamWriter<&mut dyn Write>,
        ctx: &crate::Context<'_>,
    ) -> EncodingResult<()> {
        stream.begin_array()?;
        for elem in self {
            elem.encode(stream, ctx)?;
        }
        stream.end_array()?;
        Ok(())
    }
}

impl<T> JsonDecodable for Vec<T>
where
    T: JsonDecodable,
{
    fn decode(
        stream: &mut JsonStreamReader<&mut dyn Read>,
        ctx: &Context<'_>,
    ) -> EncodingResult<Self> {
        if stream.peek()? == ValueType::Null {
            stream.next_null()?;
            return Ok(Vec::new());
        }

        stream.begin_array()?;
        if let Some(scope) = ctx.options().allocation {
            let mut values = StagedVec::new(scope, ctx.options().max_array_length)?;
            while stream.has_next()? {
                values.push_with(|| T::decode(stream, ctx))?;
            }
            stream.end_array()?;
            return scope.adopt(values.finish()?);
        }
        let mut res = Vec::new();
        while stream.has_next()? {
            if res.len() >= ctx.options().max_array_length {
                return Err(Error::new(
                    crate::StatusCode::BadEncodingLimitsExceeded,
                    "JSON array exceeds its element limit",
                ));
            }
            res.push(T::decode(stream, ctx)?);
        }
        stream.end_array()?;

        Ok(res)
    }
}

impl<T> JsonEncodable for Box<T>
where
    T: JsonEncodable,
{
    fn encode(
        &self,
        stream: &mut JsonStreamWriter<&mut dyn Write>,
        ctx: &crate::Context<'_>,
    ) -> EncodingResult<()> {
        T::encode(self, stream, ctx)
    }
}

impl<T> JsonDecodable for Box<T>
where
    T: JsonDecodable,
{
    fn decode(
        stream: &mut JsonStreamReader<&mut dyn Read>,
        ctx: &Context<'_>,
    ) -> EncodingResult<Self> {
        Ok(Box::new(T::decode(stream, ctx)?))
    }
}

const VALUE_INFINITY: &str = "Infinity";
const VALUE_NEG_INFINITY: &str = "-Infinity";
const VALUE_NAN: &str = "NaN";

macro_rules! json_enc_float {
    ($t:ty) => {
        impl JsonEncodable for $t {
            fn encode(
                &self,
                stream: &mut JsonStreamWriter<&mut dyn Write>,
                _ctx: &crate::Context<'_>,
            ) -> EncodingResult<()> {
                if self.is_infinite() {
                    if self.is_sign_positive() {
                        stream.string_value(VALUE_INFINITY)?;
                    } else {
                        stream.string_value(VALUE_NEG_INFINITY)?;
                    }
                } else if self.is_nan() {
                    stream.string_value(VALUE_NAN)?;
                } else {
                    stream.fp_number_value(*self)?;
                }

                Ok(())
            }
        }

        impl JsonDecodable for $t {
            fn decode(
                stream: &mut JsonStreamReader<&mut dyn Read>,
                _ctx: &Context<'_>,
            ) -> EncodingResult<Self> {
                if stream.peek()? == ValueType::String {
                    let v = stream.next_str()?;
                    match v {
                        VALUE_INFINITY => Ok(Self::INFINITY),
                        VALUE_NEG_INFINITY => Ok(Self::NEG_INFINITY),
                        VALUE_NAN => Ok(Self::NAN),
                        _ => Err(Error::decoding(
                            "Floating-point strings must be NaN, Infinity or -Infinity",
                        )),
                    }
                } else {
                    let number = stream.next_number_as_str()?;
                    let value: Self = number.parse()?;
                    let underflow = value == 0.0
                        && number
                            .bytes()
                            .take_while(|&byte| !matches!(byte, b'e' | b'E'))
                            .any(|byte| matches!(byte, b'1'..=b'9'));
                    if !value.is_finite() || underflow {
                        return Err(Error::decoding(
                            "JSON number exceeds the native floating-point range",
                        ));
                    }
                    Ok(value)
                }
            }
        }
    };
}

macro_rules! json_enc_number {
    ($t:ty) => {
        impl JsonEncodable for $t {
            fn encode(
                &self,
                stream: &mut JsonStreamWriter<&mut dyn Write>,
                _ctx: &crate::Context<'_>,
            ) -> EncodingResult<()> {
                stream.number_value(*self)?;
                Ok(())
            }
        }

        impl JsonDecodable for $t {
            fn decode(
                stream: &mut JsonStreamReader<&mut dyn Read>,
                _ctx: &Context<'_>,
            ) -> EncodingResult<Self> {
                Ok(stream.next_number()??)
            }
        }
    };
}

macro_rules! json_enc_integer64 {
    ($t:ty) => {
        impl JsonEncodable for $t {
            fn encode(
                &self,
                stream: &mut JsonStreamWriter<&mut dyn Write>,
                _ctx: &crate::Context<'_>,
            ) -> EncodingResult<()> {
                // Part 6 encodes 64-bit integers as decimal strings. Stream the
                // digits directly instead of allocating an intermediate String.
                let mut value = stream.string_value_writer()?;
                write!(value, "{self}")?;
                value.finish_value()?;
                Ok(())
            }
        }

        impl JsonDecodable for $t {
            fn decode(
                stream: &mut JsonStreamReader<&mut dyn Read>,
                _ctx: &Context<'_>,
            ) -> EncodingResult<Self> {
                Ok(stream.next_str()?.parse()?)
            }
        }
    };
}

json_enc_number!(u8);
json_enc_number!(u16);
json_enc_number!(u32);
json_enc_number!(i8);
json_enc_number!(i16);
json_enc_number!(i32);
json_enc_integer64!(u64);
json_enc_integer64!(i64);
json_enc_float!(f32);
json_enc_float!(f64);

impl JsonEncodable for String {
    fn encode(
        &self,
        stream: &mut JsonStreamWriter<&mut dyn Write>,
        _ctx: &crate::Context<'_>,
    ) -> EncodingResult<()> {
        stream.string_value(self.as_str())?;
        Ok(())
    }
}

impl JsonDecodable for String {
    fn decode(
        stream: &mut JsonStreamReader<&mut dyn Read>,
        ctx: &Context<'_>,
    ) -> EncodingResult<Self> {
        if let Some(scope) = ctx.options().allocation {
            let mut bytes = ByteBuffer::new(scope, ctx.options().max_string_length)?;
            let parsed = {
                let mut input = stream.next_string_reader()?;
                std::io::copy(&mut input, &mut bytes)
            };
            if let Some(status) = bytes.failure() {
                return Err(Error::new(status, "JSON string exceeds original admission"));
            }
            parsed?;
            return String::from_utf8(scope.adopt(bytes.finish()?)?)
                .map_err(|_| Error::decoding("JSON string reader returned invalid UTF-8"));
        }
        let value = stream.next_str()?;
        if value.len() > ctx.options().max_string_length {
            return Err(Error::new(
                crate::StatusCode::BadEncodingLimitsExceeded,
                "JSON string exceeds its byte limit",
            ));
        }
        Ok(value.to_owned())
    }
}

impl JsonEncodable for bool {
    fn encode(
        &self,
        stream: &mut JsonStreamWriter<&mut dyn Write>,
        _ctx: &crate::Context<'_>,
    ) -> EncodingResult<()> {
        stream.bool_value(*self)?;
        Ok(())
    }
}

impl JsonDecodable for bool {
    fn decode(
        stream: &mut JsonStreamReader<&mut dyn Read>,
        _ctx: &Context<'_>,
    ) -> EncodingResult<Self> {
        Ok(stream.next_bool()?)
    }
}

/// Utility method used in unions to consume a JSON value from the stream,
/// and return it as a vector that can be parsed later.
pub fn consume_raw_value(
    r: &mut JsonStreamReader<&mut dyn std::io::Read>,
    ctx: &Context<'_>,
) -> EncodingResult<crate::admission::Decoded<Vec<u8>>> {
    let scope = ctx.allocation_scope()?;
    let mut bytes = ByteBuffer::new(&scope, ctx.options().max_byte_string_length)?;
    let parsed = (|| {
        let mut writer = JsonStreamWriter::new(&mut bytes);
        r.transfer_to(&mut writer)?;
        writer.finish_document()?;
        Ok::<(), Error>(())
    })();
    if let Some(status) = bytes.failure() {
        return Err(Error::new(status, "Raw JSON exceeds original admission"));
    }
    parsed?;
    bytes.finish()
}

/// Utility method to write a stream of raw JSON bytes to the stream.
pub fn write_raw_value(
    data: &[u8],
    r: &mut JsonStreamWriter<&mut dyn std::io::Write>,
) -> EncodingResult<()> {
    let cursor = Cursor::new(data);
    let mut reader = JsonStreamReader::new_custom(
        cursor,
        ReaderSettings {
            restrict_number_values: false,
            ..ReaderSettings::default()
        },
    );
    reader.transfer_to(r)?;
    Ok(())
}

/// Utility method to encode an OPC-UA encodable type to a JSON string as UTF-8.
///
/// `ctx` can be obtained by constructing a [ContextOwned](crate::ContextOwned),
/// and calling [context](crate::ContextOwned::context) on it.
pub fn to_bytes<T: JsonEncodable>(
    value: &T,
    ctx: &Context<'_>,
) -> EncodingResult<crate::admission::Decoded<Vec<u8>>> {
    let scope = ctx.allocation_scope()?;
    let mut output = ByteBuffer::new(&scope, ctx.options().max_message_size)?;
    let result = {
        let mut writer = JsonStreamWriter::new(&mut output as &mut dyn Write);
        value
            .encode(&mut writer, ctx)
            .and_then(|()| writer.finish_document().map(|_| ()).map_err(Error::from))
    };
    if output.failure().is_some() {
        return output.finish();
    }
    result?;
    output.finish()
}

/// Utility method to encode an OPC-UA encodable type to a JSON string.
///
/// `ctx` can be obtained by constructing a [ContextOwned](crate::ContextOwned),
/// and calling [context](crate::ContextOwned::context) on it.
pub fn to_string<T: JsonEncodable>(
    value: &T,
    ctx: &Context<'_>,
) -> EncodingResult<crate::admission::Decoded<String>> {
    to_bytes(value, ctx)?
        .try_map(|bytes| String::from_utf8(bytes).map_err(|_| crate::StatusCode::BadDecodingError))
        .map_err(|status| Error::new(status, "Encoded JSON is not UTF-8"))
}

/// Utility method to decode an OPC-UA decodable type from a JSON string as UTF-8.
///
/// `ctx` can be obtained by constructing a [ContextOwned](crate::ContextOwned),
/// and calling [context](crate::ContextOwned::context) on it.
pub fn from_bytes<T: JsonDecodable>(
    data: &[u8],
    ctx: &Context<'_>,
) -> EncodingResult<crate::admission::Decoded<T>> {
    let scope = ctx.allocation_scope()?;
    let mut cursor = Cursor::new(data);
    let mut reader = JsonStreamReader::new_custom(
        &mut cursor as &mut dyn Read,
        ReaderSettings {
            restrict_number_values: false,
            ..ReaderSettings::default()
        },
    );
    let value = T::decode(&mut reader, &ctx.with_decode_scope(&scope))?;
    Ok(scope.finish(value))
}

#[cfg(test)]
mod utility_contracts {
    use super::{from_bytes, to_bytes, to_string};
    use crate::{ContextOwned, DecodingOptions, StatusCode, UAString};
    use ng_gateway_runtime::admission::ByteLease;
    use std::error::Error;

    #[test]
    fn json_utilities_keep_original_data_credit_and_full_double_range() -> Result<(), Box<dyn Error>>
    {
        let context = ContextOwned::new_default(
            crate::namespaces::NamespaceMap::try_default()?,
            DecodingOptions::default(),
        );
        let budget = context.allocation_budget();
        let baseline = budget.used_bytes();
        let input = UAString::from("  水<&>  ");
        let encoded = to_string(&input, &context.context())?;
        assert!(encoded.is_admitted_by(budget));
        assert!(budget.used_bytes() > baseline);
        let decoded = from_bytes::<UAString>(encoded.as_bytes(), &context.context())?;
        assert_eq!(decoded.as_ref(), &input);
        assert!(decoded.is_admitted_by(budget));
        drop(encoded);
        assert!(budget.used_bytes() > baseline);
        drop(decoded);
        assert_eq!(budget.used_bytes(), baseline);
        let double = from_bytes::<f64>(b"1e308", &context.context())?;
        assert_eq!(*double, 1e308);
        drop(double);
        assert_eq!(budget.used_bytes(), baseline);
        Ok(())
    }

    #[test]
    fn json_utilities_preserve_first_output_refusal_and_recover() -> Result<(), Box<dyn Error>> {
        let context = ContextOwned::new_default(
            crate::namespaces::NamespaceMap::try_default()?,
            DecodingOptions::default(),
        );
        let budget = context.allocation_budget();
        let baseline = budget.used_bytes();
        let mut pressure = ByteLease::new(budget.clone());
        assert!(pressure.grow(budget.limit() - baseline));
        assert!(
            matches!(to_bytes(&UAString::from("value"), &context.context()),
            Err(error) if error.status() == StatusCode::BadEncodingLimitsExceeded)
        );
        assert_eq!(budget.used_bytes(), budget.limit());
        drop(pressure);
        drop(to_bytes(&UAString::from("value"), &context.context())?);
        assert_eq!(budget.used_bytes(), baseline);
        Ok(())
    }
}
