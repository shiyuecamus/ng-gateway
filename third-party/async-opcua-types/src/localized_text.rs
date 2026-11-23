// OPCUA for Rust
// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2017-2024 Adam Lock

//! Contains the definition of `LocalizedText`.
use std::{
    fmt,
    io::{Read, Write},
};

use crate::{
    encoding::{BinaryDecodable, BinaryEncodable, EncodingResult},
    Context, Error, UAString, UaNullable,
};

/// A human readable text with an optional locale identifier.
#[derive(Default, Debug, Clone)]
pub struct LocalizedText {
    /// The locale. Omitted from stream if null or empty
    pub locale: UAString,
    /// The text in the specified locale. Omitted from stream if null or empty.
    pub text: UAString,
}

// Part6 omits either field for both null and empty; general UAString stays distinct.
impl PartialEq for LocalizedText {
    fn eq(&self, other: &Self) -> bool {
        self.locale.as_ref() == other.locale.as_ref() && self.text.as_ref() == other.text.as_ref()
    }
}
impl UaNullable for LocalizedText {}

impl<'a> From<&'a str> for LocalizedText {
    fn from(value: &'a str) -> Self {
        Self {
            locale: UAString::null(),
            text: UAString::from(value),
        }
    }
}

impl From<&String> for LocalizedText {
    fn from(value: &String) -> Self {
        Self {
            locale: UAString::null(),
            text: UAString::from(value),
        }
    }
}

impl From<String> for LocalizedText {
    fn from(value: String) -> Self {
        Self {
            locale: UAString::null(),
            text: UAString::from(value),
        }
    }
}

impl fmt::Display for LocalizedText {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.text)
    }
}

impl BinaryEncodable for LocalizedText {
    fn byte_len(&self, ctx: &Context<'_>) -> usize {
        let mut size = 1;
        if !self.locale.is_empty() {
            size += self.locale.byte_len(ctx);
        }
        if !self.text.is_empty() {
            size += self.text.byte_len(ctx);
        }
        size
    }

    fn encode<S: Write + ?Sized>(
        &self,
        stream: &mut S,
        ctx: &crate::Context<'_>,
    ) -> EncodingResult<()> {
        // A bit mask that indicates which fields are present in the stream.
        // The mask has the following bits:
        // 0x01    Locale
        // 0x02    Text
        let mut encoding_mask: u8 = 0;
        if !self.locale.is_empty() {
            encoding_mask |= 0x1;
        }
        if !self.text.is_empty() {
            encoding_mask |= 0x2;
        }
        encoding_mask.encode(stream, ctx)?;
        if !self.locale.is_empty() {
            self.locale.encode(stream, ctx)?;
        }
        if !self.text.is_empty() {
            self.text.encode(stream, ctx)?;
        }
        Ok(())
    }
}

impl BinaryDecodable for LocalizedText {
    fn decode<S: Read + ?Sized>(stream: &mut S, ctx: &crate::Context<'_>) -> EncodingResult<Self> {
        let encoding_mask = u8::decode(stream, ctx)?;
        if encoding_mask & !3 != 0 {
            return Err(Error::decoding(
                "Unassigned LocalizedText encoding-mask bits",
            ));
        }
        let locale = if encoding_mask & 0x1 != 0 {
            UAString::decode(stream, ctx)?
        } else {
            UAString::null()
        };
        let text = if encoding_mask & 0x2 != 0 {
            UAString::decode(stream, ctx)?
        } else {
            UAString::null()
        };
        Ok(LocalizedText { locale, text })
    }
}

impl LocalizedText {
    /// Create a new LocalizedText from the specified locale and text.
    pub fn new(locale: &str, text: &str) -> LocalizedText {
        LocalizedText {
            locale: UAString::from(locale),
            text: UAString::from(text),
        }
    }

    /// Create a null LocalizedText.
    pub fn null() -> LocalizedText {
        LocalizedText {
            locale: UAString::null(),
            text: UAString::null(),
        }
    }
}

#[cfg(test)]
mod contracts;

/// Shared field identity lets both text codecs reject duplicates before replacement decoding.
#[cfg(any(feature = "json", feature = "xml"))]
#[derive(Clone, Copy)]
enum TextField {
    Locale = 1,
    Text = 2,
}
#[cfg(any(feature = "json", feature = "xml"))]
impl TextField {
    fn claim(name: &str, seen: &mut u8) -> crate::EncodingResult<Option<Self>> {
        let field = match name {
            "Locale" => Self::Locale,
            "Text" => Self::Text,
            _ => return Ok(None),
        };
        let bit = field as u8;
        if *seen & bit != 0 {
            return Err(Error::decoding("Duplicate LocalizedText field"));
        }
        *seen |= bit;
        Ok(Some(field))
    }
}

#[cfg(feature = "json")]
mod json {
    use super::{LocalizedText, TextField};
    use crate::{
        json::{
            JsonDecodable, JsonEncodable, JsonReader, JsonStreamReader, JsonStreamWriter,
            JsonWriter,
        },
        Context, EncodingResult, UAString,
    };
    use std::io::{Read, Write};
    impl JsonEncodable for LocalizedText {
        fn encode(
            &self,
            stream: &mut JsonStreamWriter<&mut dyn Write>,
            ctx: &Context<'_>,
        ) -> EncodingResult<()> {
            stream.begin_object()?;
            if !self.locale.is_empty() {
                stream.name("Locale")?;
                JsonEncodable::encode(&self.locale, stream, ctx)?;
            }
            if !self.text.is_empty() {
                stream.name("Text")?;
                JsonEncodable::encode(&self.text, stream, ctx)?;
            }
            stream.end_object()?;
            Ok(())
        }
    }
    impl JsonDecodable for LocalizedText {
        fn decode(
            stream: &mut JsonStreamReader<&mut dyn Read>,
            ctx: &Context<'_>,
        ) -> EncodingResult<Self> {
            let _depth = ctx.options().depth_lock()?;
            let mut value = Self::default();
            let mut seen = 0;
            stream.begin_object()?;
            while stream.has_next()? {
                let Some(field) = TextField::claim(stream.next_name()?, &mut seen)? else {
                    stream.skip_value()?;
                    continue;
                };
                match field {
                    TextField::Locale => {
                        value.locale = <UAString as JsonDecodable>::decode(stream, ctx)?
                    }
                    TextField::Text => {
                        value.text = <UAString as JsonDecodable>::decode(stream, ctx)?
                    }
                }
            }
            stream.end_object()?;
            Ok(value)
        }
    }
}

#[cfg(feature = "xml")]
mod xml {
    use super::{LocalizedText, TextField};
    use std::io::{Read, Write};
    use {
        crate::xml::encoding::XmlDecodable, crate::xml::encoding::XmlEncodable,
        crate::xml::encoding::XmlReadExt, crate::xml::encoding::XmlType,
        crate::xml::encoding::XmlWriteExt, crate::Context, crate::EncodingResult, crate::UAString,
    };
    impl XmlType for LocalizedText {
        const TAG: &'static str = "LocalizedText";
    }
    impl XmlEncodable for LocalizedText {
        fn encode(
            &self,
            stream: &mut opcua_xml::encoding::writer::XmlStreamWriter<&mut dyn Write>,
            ctx: &Context<'_>,
        ) -> EncodingResult<()> {
            if !self.locale.is_empty() {
                stream.encode_child("Locale", &self.locale, ctx)?;
            }
            if !self.text.is_empty() {
                stream.encode_child("Text", &self.text, ctx)?;
            }
            Ok(())
        }
    }
    impl XmlDecodable for LocalizedText {
        fn decode(
            stream: &mut opcua_xml::encoding::reader::XmlStreamReader<&mut dyn Read>,
            ctx: &Context<'_>,
        ) -> EncodingResult<Self> {
            let _depth = ctx.options().depth_lock()?;
            let mut value = Self::default();
            let mut seen = 0;
            stream.iter_children_include_empty(
                |name, reader, ctx| {
                    let Some(field) = TextField::claim(&name, &mut seen)? else {
                        if let Some(reader) = reader {
                            reader.skip_value()?;
                        }
                        return Ok(());
                    };
                    let decoded = match reader {
                        Some(reader) => <UAString as XmlDecodable>::decode(reader, ctx)?,
                        None => UAString::null(),
                    };
                    match field {
                        TextField::Locale => value.locale = decoded,
                        TextField::Text => value.text = decoded,
                    }
                    Ok(())
                },
                ctx,
            )?;
            Ok(value)
        }
    }
}

impl crate::admission::cloning::AdmittedClone for LocalizedText {
    fn try_clone(&self, scope: &crate::admission::DecodeScope) -> crate::EncodingResult<Self> {
        Ok(Self {
            locale: crate::admission::cloning::AdmittedClone::try_clone(&self.locale, scope)?,
            text: crate::admission::cloning::AdmittedClone::try_clone(&self.text, scope)?,
        })
    }
}

impl TryFrom<(&str, &str, crate::admission::DecodeScope)>
    for crate::admission::Decoded<LocalizedText>
{
    type Error = crate::Error;

    /// Prepare both actual text fields before publishing one complete localized owner.
    fn try_from(
        (locale, text, scope): (&str, &str, crate::admission::DecodeScope),
    ) -> crate::EncodingResult<Self> {
        let locale =
            crate::admission::Decoded::<crate::UAString>::try_from((locale, scope.child()?))?;
        let text = crate::admission::Decoded::<crate::UAString>::try_from((text, scope.child()?))?;
        let mut result = locale.map(|locale| LocalizedText {
            locale,
            text: crate::UAString::null(),
        });
        result
            .append(text, |value, text| value.text = text)
            .map_err(|status| {
                crate::Error::new(status, "Cannot transfer the admitted localized-text field")
            })?;
        Ok(result)
    }
}
