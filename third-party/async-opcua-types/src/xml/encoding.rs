use std::{
    io::{Read, Write},
    str::Utf8Error,
};

use crate::{Context, EncodingResult, Error, UaNullable};

impl From<opcua_xml::encoding::reader::XmlReadError> for Error {
    fn from(value: opcua_xml::encoding::reader::XmlReadError) -> Self {
        Self::decoding(value)
    }
}

impl From<opcua_xml::encoding::writer::XmlWriteError> for Error {
    fn from(value: opcua_xml::encoding::writer::XmlWriteError) -> Self {
        Self::encoding(value)
    }
}

impl From<Utf8Error> for Error {
    fn from(value: Utf8Error) -> Self {
        Self::decoding(value)
    }
}

/// Trait for XML type name. Used by both XmlDecodable and XmlEncodable.
pub trait XmlType {
    /// The static fallback tag for this type.
    /// Convenience feature, but also used in nested types.
    const TAG: &'static str;
    /// The XML tag name for this type.
    fn tag(&self) -> &str {
        Self::TAG
    }
}

/// Trait for types that can be decoded from XML.
pub trait XmlDecodable: XmlType {
    /// Decode a value from an XML stream.
    fn decode(
        read: &mut opcua_xml::encoding::reader::XmlStreamReader<&mut dyn Read>,
        context: &Context<'_>,
    ) -> Result<Self, Error>
    where
        Self: Sized;
}

/// Trait for types that can be encoded to XML.
pub trait XmlEncodable: XmlType + UaNullable {
    /// Encode a value to an XML stream.
    fn encode(
        &self,
        writer: &mut opcua_xml::encoding::writer::XmlStreamWriter<&mut dyn Write>,
        context: &Context<'_>,
    ) -> EncodingResult<()>;
}

/// Extensions for opcua_xml::encoding::writer::XmlStreamWriter.
pub trait XmlWriteExt {
    /// Encode a value as a child element.
    fn encode_child<T: XmlEncodable + ?Sized>(
        &mut self,
        tag: &str,
        value: &T,
        context: &Context<'_>,
    ) -> EncodingResult<()>;
}

impl XmlWriteExt for opcua_xml::encoding::writer::XmlStreamWriter<&mut dyn Write> {
    fn encode_child<T: XmlEncodable + ?Sized>(
        &mut self,
        tag: &str,
        value: &T,
        context: &Context<'_>,
    ) -> EncodingResult<()> {
        self.write_start(tag)?;
        value.encode(self, context)?;
        self.write_end(tag)?;

        Ok(())
    }
}

/// Extensions for opcua_xml::encoding::reader::XmlStreamReader.
pub trait XmlReadExt {
    /// Iterate over children, calling the provided callback for each tag.
    /// The callback must consume the tag, unless no reader is provided,
    /// in which case the tag is already closed.
    fn iter_children_include_empty(
        &mut self,
        process: impl FnMut(String, Option<&mut Self>, &Context<'_>) -> EncodingResult<()>,
        context: &Context<'_>,
    ) -> EncodingResult<()>;
    /// Iterate over children, calling the provided callback for each tag.
    /// The callback must consume the tag.
    fn iter_children(
        &mut self,
        cb: impl FnMut(String, &mut Self, &Context<'_>) -> EncodingResult<()>,
        context: &Context<'_>,
    ) -> EncodingResult<()>;

    /// Call a callback for a single child element. This will consume the
    /// current node.
    fn get_single_child<T>(
        &mut self,
        tag: &str,
        cb: impl FnMut(&mut Self, &Context<'_>) -> Result<T, Error>,
        context: &Context<'_>,
    ) -> EncodingResult<Option<T>>;

    /// Decode a single child element. This will consume the
    /// current node.
    fn decode_single_child<T: XmlDecodable>(
        &mut self,
        tag: &str,
        context: &Context<'_>,
    ) -> Result<Option<T>, Error>;

    /// Call a callback for the first child element, then skip the rest. This will
    /// consume the current node.
    fn get_first_child<T>(
        &mut self,
        cb: impl FnOnce(String, &mut Self, &Context<'_>) -> Result<T, Error>,
        context: &Context<'_>,
    ) -> EncodingResult<Option<T>>;
}

impl XmlReadExt for opcua_xml::encoding::reader::XmlStreamReader<&mut dyn Read> {
    fn iter_children_include_empty(
        &mut self,
        mut process: impl FnMut(String, Option<&mut Self>, &Context<'_>) -> EncodingResult<()>,
        context: &Context<'_>,
    ) -> EncodingResult<()> {
        loop {
            match self.next_event()? {
                quick_xml::events::Event::Start(s) => {
                    let local_name = s.local_name();
                    let name = local_name.as_ref();
                    process(name.to_owned(), Some(self), context)?;
                }
                quick_xml::events::Event::Empty(s) => {
                    let local_name = s.local_name();
                    let name = local_name.as_ref();
                    process(name.to_owned(), None, context)?;
                }
                quick_xml::events::Event::End(_) => return Ok(()),
                quick_xml::events::Event::Eof => {
                    return Err(opcua_xml::encoding::reader::XmlReadError::UnexpectedEof.into())
                }
                _ => (),
            }
        }
    }

    fn iter_children(
        &mut self,
        mut process: impl FnMut(String, &mut Self, &Context<'_>) -> EncodingResult<()>,
        context: &Context<'_>,
    ) -> EncodingResult<()> {
        loop {
            match self.next_event()? {
                quick_xml::events::Event::Start(s) => {
                    let local_name = s.local_name();
                    let name = local_name.as_ref();
                    process(name.to_owned(), self, context)?;
                }
                quick_xml::events::Event::End(_) => return Ok(()),
                quick_xml::events::Event::Eof => {
                    return Err(opcua_xml::encoding::reader::XmlReadError::UnexpectedEof.into())
                }
                _ => (),
            }
        }
    }

    fn get_single_child<T>(
        &mut self,
        tag: &str,
        cb: impl FnOnce(&mut Self, &Context<'_>) -> Result<T, Error>,
        context: &Context<'_>,
    ) -> EncodingResult<Option<T>> {
        let mut cb = Some(cb);
        let mut res = None;
        self.iter_children(
            |key, reader, ctx| {
                if tag == key {
                    if let Some(cb) = cb.take() {
                        res = Some(cb(reader, ctx)?);
                        return Ok(());
                    }
                }
                reader.skip_value()?;
                Ok(())
            },
            context,
        )?;
        Ok(res)
    }

    fn decode_single_child<T: XmlDecodable>(
        &mut self,
        tag: &str,
        context: &Context<'_>,
    ) -> EncodingResult<Option<T>> {
        self.get_single_child(tag, |reader, ctx| T::decode(reader, ctx), context)
    }

    fn get_first_child<T>(
        &mut self,
        cb: impl FnOnce(String, &mut Self, &Context<'_>) -> Result<T, Error>,
        context: &Context<'_>,
    ) -> EncodingResult<Option<T>> {
        let mut cb = Some(cb);
        let mut res = None;
        self.iter_children(
            |key, reader, ctx| {
                if let Some(cb) = cb.take() {
                    res = Some(cb(key, reader, ctx)?);
                    return Ok(());
                }
                reader.skip_value()?;
                Ok(())
            },
            context,
        )?;
        Ok(res)
    }
}

/// Encode XML bytes in the original context domain through their final consumer.
pub fn to_bytes<T: XmlEncodable>(
    value: &T,
    ctx: &Context<'_>,
) -> EncodingResult<crate::admission::Decoded<Vec<u8>>> {
    let scope = ctx.allocation_scope()?;
    let mut output =
        crate::admission::buffer::ByteBuffer::new(&scope, ctx.options().max_message_size)?;
    let result = {
        let mut writer =
            opcua_xml::encoding::writer::XmlStreamWriter::new(&mut output as &mut dyn Write);
        value.encode(&mut writer, ctx)
    };
    if output.failure().is_some() {
        return output.finish();
    }
    result?;
    output.finish()
}

/// Convert encoded XML to UTF-8 without releasing its original data credit.
pub fn to_string<T: XmlEncodable>(
    value: &T,
    ctx: &Context<'_>,
) -> EncodingResult<crate::admission::Decoded<String>> {
    to_bytes(value, ctx)?
        .try_map(|bytes| String::from_utf8(bytes).map_err(|_| crate::StatusCode::BadDecodingError))
        .map_err(|status| Error::new(status, "Encoded XML is not UTF-8"))
}

/// Decode a borrowed XML body fragment in the original context domain.
/// A fixed enclosing element supplies the fragment boundary without copying input bytes.
pub fn from_bytes<T: XmlDecodable>(
    data: &[u8],
    ctx: &Context<'_>,
) -> EncodingResult<crate::admission::Decoded<T>> {
    let scope = ctx.allocation_scope()?;
    let mut input = b"<UaFragment>"
        .as_slice()
        .chain(data)
        .chain(b"</UaFragment>".as_slice());
    let mut reader = opcua_xml::encoding::reader::XmlStreamReader::new(&mut input as &mut dyn Read);
    if !matches!(reader.next_event()?, quick_xml::events::Event::Start(_)) {
        return Err(Error::decoding("Missing XML fragment boundary"));
    }
    let value = T::decode(&mut reader, &ctx.with_decode_scope(&scope))?;
    if !matches!(reader.next_event()?, quick_xml::events::Event::Eof) {
        return Err(Error::decoding(
            "XML decoder did not consume the complete fragment",
        ));
    }
    Ok(scope.finish(value))
}

#[cfg(test)]
mod utility_contracts {
    use super::{from_bytes, to_bytes, to_string};
    use crate::{ContextOwned, DecodingOptions, StatusCode, UAString};
    use std::error::Error;

    #[test]
    fn xml_utilities_preserve_lexical_content_original_credit_and_complete_fragment(
    ) -> Result<(), Box<dyn Error>> {
        let context = ContextOwned::new_default(
            crate::namespaces::NamespaceMap::try_default()?,
            DecodingOptions::default(),
        );
        let budget = context.allocation_budget();
        let baseline = budget.used_bytes();
        let input = UAString::from("  水<&>  ");
        let encoded = to_string(&input, &context.context())?;
        assert!(encoded.is_admitted_by(budget));
        let decoded = from_bytes::<UAString>(encoded.as_bytes(), &context.context())?;
        assert_eq!(decoded.as_ref(), &input);
        assert!(decoded.is_admitted_by(budget));
        drop(encoded);
        assert!(budget.used_bytes() > baseline);
        drop(decoded);
        assert_eq!(budget.used_bytes(), baseline);
        assert!(from_bytes::<UAString>(b"prefix<Child/>", &context.context()).is_err());
        assert_eq!(budget.used_bytes(), baseline);
        Ok(())
    }

    #[test]
    fn xml_utilities_enforce_scalar_and_output_limits_and_recover() -> Result<(), Box<dyn Error>> {
        let mut context = ContextOwned::new_default(
            crate::namespaces::NamespaceMap::try_default()?,
            DecodingOptions::default(),
        );
        let baseline = context.allocation_budget().used_bytes();
        context.options_mut().max_string_length = 3;
        assert!(
            matches!(from_bytes::<UAString>(b"ABCD", &context.context()),
            Err(error) if error.status() == StatusCode::BadEncodingLimitsExceeded)
        );
        assert_eq!(context.allocation_budget().used_bytes(), baseline);
        context.options_mut().max_message_size = 1;
        assert!(
            matches!(to_bytes(&UAString::from("AB"), &context.context()),
            Err(error) if error.status() == StatusCode::BadEncodingLimitsExceeded)
        );
        assert_eq!(context.allocation_budget().used_bytes(), baseline);
        context.options_mut().max_message_size = 16;
        drop(to_bytes(&UAString::from("AB"), &context.context())?);
        assert_eq!(context.allocation_budget().used_bytes(), baseline);
        Ok(())
    }
}
