//! Normalize the exact SCL XML encoding without modifying its original stored bytes.

use quick_xml::{events::Event, Reader};
use std::borrow::Cow;

/// The original source encoding, independent of the normalized parser bytes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Encoding {
    Utf8,
    Utf16Le,
    Utf16Be,
}

/// The original caller's normalization boundary failed before parsing model data.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("{0}")]
    Capacity(&'static str),
    #[error("{0}")]
    Invalid(&'static str),
}

/// Borrow UTF-8 directly or retain the exact bounded UTF-16 normalization.
pub struct NormalizedXml<'a> {
    encoding: Encoding,
    bytes: Cow<'a, [u8]>,
}

impl<'a> NormalizedXml<'a> {
    /// Admit the same original encoding and produce only the canonical parser input.
    pub fn new(original: &'a [u8], maximum: usize) -> Result<Self, Error> {
        if original.is_empty() || original.len() > maximum {
            return Err(Error::Capacity("original XML bytes"));
        }
        let (encoding, offset, explicit_endianness) = if original.starts_with(&[0xff, 0xfe]) {
            (Encoding::Utf16Le, 2, false)
        } else if original.starts_with(&[0xfe, 0xff]) {
            (Encoding::Utf16Be, 2, false)
        } else if original.starts_with(&[b'<', 0, b'?', 0]) {
            (Encoding::Utf16Le, 0, true)
        } else if original.starts_with(&[0, b'<', 0, b'?']) {
            (Encoding::Utf16Be, 0, true)
        } else {
            (Encoding::Utf8, 0, false)
        };
        let canonical = if encoding == Encoding::Utf8 {
            None
        } else {
            let encoded = &original[offset..];
            if !encoded.len().is_multiple_of(2) {
                return Err(Error::Invalid("UTF-16 source has an incomplete code unit"));
            }
            let units = encoded.as_chunks::<2>().0.iter().map(|bytes| {
                let pair = [bytes[0], bytes[1]];
                if encoding == Encoding::Utf16Le {
                    u16::from_le_bytes(pair)
                } else {
                    u16::from_be_bytes(pair)
                }
            });
            let mut decoded = String::new();
            decoded
                .try_reserve_exact(encoded.len().min(maximum))
                .map_err(|_| Error::Capacity("canonical XML allocation"))?;
            for character in char::decode_utf16(units) {
                let character = character
                    .map_err(|_| Error::Invalid("UTF-16 source has an unpaired surrogate"))?;
                if decoded.len().saturating_add(character.len_utf8()) > maximum {
                    return Err(Error::Capacity("canonical UTF-8 XML bytes"));
                }
                decoded.push(character);
            }
            Some(canonical_declaration(decoded, encoding, explicit_endianness)?.into_bytes())
        };
        let bytes = canonical.map_or_else(|| Cow::Borrowed(original), Cow::Owned);
        Ok(Self { encoding, bytes })
    }

    /// The source's exact original endian role.
    pub fn encoding(&self) -> Encoding {
        self.encoding
    }

    /// Borrow the exact canonical parser input.
    pub fn bytes(&self) -> &[u8] {
        &self.bytes
    }

    /// Move validated normalized bytes when the source required a separate allocation.
    pub fn into_normalization(self) -> Option<Vec<u8>> {
        match self.bytes {
            Cow::Borrowed(_) => None,
            Cow::Owned(bytes) => Some(bytes),
        }
    }
}

/// Rewrite only the validated encoding value after transcoding, never the source asset.
fn canonical_declaration(
    mut text: String,
    encoding: Encoding,
    explicit_endianness: bool,
) -> Result<String, Error> {
    let mut reader = Reader::from_str(&text);
    let first = reader
        .read_event()
        .map_err(|_| Error::Invalid("invalid UTF-16 XML declaration"))?;
    let Event::Decl(declaration) = first else {
        if explicit_endianness {
            return Err(Error::Invalid(
                "UTF-16 without a BOM requires its explicit encoding declaration",
            ));
        }
        return Ok(text);
    };
    let encoding_value = declaration
        .encoding()
        .transpose()
        .map_err(|_| Error::Invalid("malformed UTF-16 encoding declaration"))?;
    let Some(value) = encoding_value else {
        if explicit_endianness {
            return Err(Error::Invalid(
                "UTF-16 without a BOM requires explicit UTF-16LE/BE",
            ));
        }
        return Ok(text);
    };
    let expected = match encoding {
        Encoding::Utf16Le => "UTF-16LE",
        Encoding::Utf16Be => "UTF-16BE",
        Encoding::Utf8 => "UTF-8",
    };
    if !(value.eq_ignore_ascii_case(expected)
        || value.eq_ignore_ascii_case("UTF-16") && !explicit_endianness)
    {
        return Err(Error::Invalid(
            "XML encoding declaration contradicts its UTF-16 byte order",
        ));
    }
    let declaration_end = reader.buffer_position() as usize;
    let value_pointer = value.as_ptr() as usize;
    let base_pointer = text.as_ptr() as usize;
    // The slice reader borrows declaration values. Pointer subtraction verifies
    // its span before replacement; no unsafe dereference or external span is used.
    let begin = value_pointer
        .checked_sub(base_pointer)
        .filter(|start| *start < declaration_end)
        .ok_or(Error::Invalid(
            "encoding value has no original declaration span",
        ))?;
    let end = begin
        .checked_add(value.len())
        .filter(|end| *end <= declaration_end)
        .ok_or(Error::Invalid("encoding declaration span overflow"))?;
    drop(value);
    text.replace_range(begin..end, "UTF-8");
    Ok(text)
}
