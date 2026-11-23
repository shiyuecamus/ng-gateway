use std::{
    borrow::Cow,
    io::{self, BufReader, Read, Write},
    num::{ParseFloatError, ParseIntError},
    str::FromStr,
};

use quick_xml::events::Event;
use thiserror::Error;

#[derive(Debug, Error)]
/// Error produced when reading XML.
pub enum XmlReadError {
    #[error("{0}")]
    /// The caller's scalar output rejected data.
    Output(#[from] io::Error),
    #[error("{0}")]
    /// Scalar text was not valid UTF-8.
    Utf8(#[from] std::string::FromUtf8Error),
    #[error("{0}")]
    /// Failed to parse XML.
    Xml(#[from] quick_xml::Error),
    #[error("{0}")]
    /// Failed to decode XML value.
    Decode(#[from] quick_xml::encoding::EncodingError),
    #[error("Unexpected EOF")]
    /// Unexpected EOF.
    UnexpectedEof,
    #[error("Failed to parse integer: {0}")]
    /// Failed to parse value as integer.
    ParseInt(#[from] ParseIntError),
    #[error("Failed to parse float: {0}")]
    /// Failed to parse value as float.
    ParseFloat(#[from] ParseFloatError),
    #[error("Failed to parse value: {0}")]
    /// Some other parse error.
    Parse(String),
    #[error("XML element nesting exceeds the supported counter range")]
    /// Element nesting cannot be represented by the stream reader.
    NestingOverflow,
    #[error("Unresolved XML entity in text content")]
    /// A named entity is not one of the predefined XML entities.
    UnresolvedEntity,
    #[error("Invalid XML 1.0 character reference")]
    /// A numeric reference contains a character forbidden by XML 1.0.
    InvalidCharacterReference,
    #[error("Scalar XML content contains a child element")]
    /// Scalar values cannot silently discard nested markup.
    UnexpectedScalarElement,
}

/// XML stream reader specialized for working with OPC-UA XML.
pub struct XmlStreamReader<T> {
    reader: quick_xml::Reader<BufReader<T>>,
    buffer: Vec<u8>,
}

impl<T: Read> XmlStreamReader<T> {
    /// Create a new stream reader with an internal buffer.
    pub fn new(reader: T) -> Self {
        Self {
            reader: quick_xml::Reader::from_reader(BufReader::new(reader)),
            buffer: Vec::new(),
        }
    }

    /// Get the next event from the stream.
    pub fn next_event(&mut self) -> Result<quick_xml::events::Event<'_>, XmlReadError> {
        self.buffer.clear();
        Ok(self.reader.read_event_into(&mut self.buffer)?)
    }

    /// Skip the current value. This should be called after encountering a
    /// `Start` event, and will skip until the corresponding `End` event is consumed.
    ///
    /// Note that this does not check that the document is coherent, just that
    /// an equal number of start and end events are consumed.
    pub fn skip_value(&mut self) -> Result<(), XmlReadError> {
        let mut depth = 1u32;
        loop {
            match self.next_event()? {
                Event::Start(_) => {
                    depth = depth.checked_add(1).ok_or(XmlReadError::NestingOverflow)?;
                }
                Event::End(_) => {
                    depth -= 1;
                    if depth == 0 {
                        return Ok(());
                    }
                }
                Event::Eof => return Err(XmlReadError::UnexpectedEof),
                _ => {}
            }
        }
    }

    /// Read the complete scalar value of the current element, preserving value whitespace.
    /// Text, CDATA and references form one XML value; nested elements are rejected.
    pub fn read_scalar_text(&mut self) -> Result<String, XmlReadError> {
        let mut output = Vec::new();
        self.read_scalar_into(&mut output)?;
        Ok(String::from_utf8(output)?)
    }

    /// Stream scalar UTF-8 into the caller's actual output owner.
    /// Whitespace, CDATA, entities and nested-element rejection match `read_scalar_text`.
    pub fn read_scalar_into<W: Write + ?Sized>(
        &mut self,
        output: &mut W,
    ) -> Result<(), XmlReadError> {
        let mut encoded_character = [0; 4];
        loop {
            let chunk = match self.next_event()? {
                Event::Start(_) | Event::Empty(_) => {
                    return Err(XmlReadError::UnexpectedScalarElement)
                }
                Event::End(_) => return Ok(()),
                Event::Text(value) => Some(value.xml10_content()),
                Event::CData(value) => Some(value.xml10_content()),
                Event::GeneralRef(value) => {
                    let character = match value.resolve_char_ref()? {
                        Some(character) => {
                            if !matches!(character, '\u{9}' | '\u{A}' | '\u{D}'
                                | '\u{20}'..='\u{D7FF}' | '\u{E000}'..='\u{FFFD}'
                                | '\u{10000}'..='\u{10FFFF}')
                            {
                                return Err(XmlReadError::InvalidCharacterReference);
                            }
                            character
                        }
                        None => quick_xml::escape::resolve_predefined_entity(&value)
                            .and_then(|entity| entity.chars().next())
                            .ok_or(XmlReadError::UnresolvedEntity)?,
                    };
                    Some(Cow::Borrowed(character.encode_utf8(&mut encoded_character)))
                }
                Event::Eof => return Err(XmlReadError::UnexpectedEof),
                _ => None,
            };
            if let Some(chunk) = chunk {
                output.write_all(chunk.as_bytes())?;
            }
        }
    }

    /// Read the current element's inner XML in encoded order until its closing boundary.
    pub fn read_inner_xml(&mut self) -> Result<Vec<u8>, XmlReadError> {
        let mut out = Vec::new();
        let mut depth = 1u32;
        // quick-xml doesn't really have a way to do this, and in fact does not capture the full event,
        // fortunately the way it does capture each event is quite predictable, so we can reconstruct
        // the input.
        // We do need the parser, since we only want to read the current element.
        loop {
            let evt = self.next_event()?;
            match evt {
                Event::Start(s) => {
                    depth = depth.checked_add(1).ok_or(XmlReadError::NestingOverflow)?;
                    out.push(b'<');
                    out.extend_from_slice(s.as_bytes());
                    out.push(b'>');
                }
                Event::End(s) => {
                    depth -= 1;
                    if depth == 0 {
                        return Ok(out);
                    }
                    out.extend_from_slice(b"</");
                    out.extend_from_slice(s.as_bytes());
                    out.push(b'>');
                }
                Event::CData(s) => {
                    out.extend_from_slice(b"<![CDATA[");
                    out.extend_from_slice(s.as_bytes());
                    out.extend_from_slice(b"]]>");
                }
                Event::Comment(s) => {
                    out.extend_from_slice(b"<!--");
                    out.extend_from_slice(s.as_bytes());
                    out.extend_from_slice(b"-->");
                }
                Event::Decl(s) => {
                    out.extend_from_slice(b"<?");
                    out.extend_from_slice(s.as_bytes());
                    out.extend_from_slice(b"?>");
                }
                Event::DocType(s) => {
                    out.extend_from_slice(b"<!DOCTYPE");
                    out.extend_from_slice(s.as_bytes());
                    out.push(b'>');
                }
                Event::Empty(s) => {
                    out.push(b'<');
                    out.extend_from_slice(s.as_bytes());
                    out.extend_from_slice(b"/>");
                }
                Event::PI(s) => {
                    out.extend_from_slice(b"<?");
                    out.extend_from_slice(s.as_bytes());
                    out.extend_from_slice(b"?>");
                }
                Event::Text(s) => {
                    out.extend_from_slice(s.as_bytes());
                }
                Event::Eof => return Err(XmlReadError::UnexpectedEof),
                Event::GeneralRef(s) => {
                    out.push(b'&');
                    out.extend_from_slice(s.as_bytes());
                    out.push(b';');
                }
            }
        }
    }

    /// Parse a scalar lexical value using XML whitespace without changing String values.
    pub fn parse_scalar<R: FromStr>(&mut self) -> Result<R, XmlReadError>
    where
        XmlReadError: From<<R as FromStr>::Err>,
    {
        let text = self.read_scalar_text()?;
        Ok(text.trim_matches([' ', '\t', '\r', '\n']).parse()?)
    }
}

#[cfg(test)]
mod test {
    use std::io::Cursor;

    use quick_xml::events::Event;

    #[test]
    fn test_xml_text_comments() {
        let xml = r#"
        <Foo>
            Ho
            <Bar>
            Hello
            </Bar>
            Hello <!-- Comment --> there
        </Foo>
        "#;
        let mut cursor = Cursor::new(xml.as_bytes());
        let mut reader = super::XmlStreamReader::new(&mut cursor);
        // You canend up with text everywhere. Any loading needs to account for this.
        assert!(matches!(reader.next_event().unwrap(), Event::Text(_)));
        assert!(matches!(reader.next_event().unwrap(), Event::Start(_)));
        assert!(matches!(reader.next_event().unwrap(), Event::Text(_)));
        assert!(matches!(reader.next_event().unwrap(), Event::Start(_)));
        assert!(matches!(reader.next_event().unwrap(), Event::Text(_)));
        assert!(matches!(reader.next_event().unwrap(), Event::End(_)));
        assert!(matches!(reader.next_event().unwrap(), Event::Text(_)));
        assert!(matches!(reader.next_event().unwrap(), Event::Comment(_)));
        assert!(matches!(reader.next_event().unwrap(), Event::Text(_)));
        assert!(matches!(reader.next_event().unwrap(), Event::End(_)));
        assert!(matches!(reader.next_event().unwrap(), Event::Text(_)));
        assert!(matches!(reader.next_event().unwrap(), Event::Eof));
        assert!(matches!(reader.next_event().unwrap(), Event::Eof));
    }

    #[test]
    fn test_consume_as_text() {
        let xml = r#"<Foo>
            <Bar>
            Hello
            </Bar>
            Hello <!-- Comment -->there
        </Foo>"#;

        let mut cursor = Cursor::new(xml.as_bytes());
        let mut reader = super::XmlStreamReader::new(&mut cursor);

        assert!(matches!(reader.next_event().unwrap(), Event::Start(_)));
        assert!(matches!(
            reader.read_scalar_text(),
            Err(super::XmlReadError::UnexpectedScalarElement)
        ));
    }

    #[test]
    fn test_consume_content() {
        let xml = r#"<Foo>
            12345
        </Foo>"#;
        let mut cursor = Cursor::new(xml.as_bytes());
        let mut reader = super::XmlStreamReader::new(&mut cursor);

        assert!(matches!(reader.next_event().unwrap(), Event::Start(_)));
        assert_eq!(reader.parse_scalar::<u32>().unwrap(), 12345);
    }

    #[test]
    fn test_consume_raw() {
        let xml = r#"<Foo>
<Bar>
    Hello <!-- Comment here -->
    More text
</Bar>
<Bar attr = "foo" />
<? Mystery PI ?>
</Foo>"#;
        let mut cursor = Cursor::new(xml.as_bytes());
        let mut reader = super::XmlStreamReader::new(&mut cursor);
        assert!(matches!(reader.next_event().unwrap(), Event::Start(_)));
        let raw = reader.read_inner_xml().unwrap();
        println!("{}", String::from_utf8_lossy(&raw));
        assert_eq!(&xml.as_bytes()[5..(xml.len() - 6)], &*raw);
    }
}
