// OPCUA for Rust
// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2017-2024 Adam Lock

//! Contains the implementation of `ByteString`.

use std::{
    convert::TryFrom,
    io::{Read, Write},
};

use base64::{engine::general_purpose::STANDARD, Engine};

use crate::{
    admission::DecodeScope,
    encoding::{process_decode_io_result, process_encode_io_result, write_i32, EncodingResult},
    read_i32, DecodingOptions, Error, Guid, SimpleBinaryDecodable, SimpleBinaryEncodable,
    StatusCode, UaNullable,
};

/// A sequence of octets.
#[derive(Eq, PartialEq, Debug, Clone, Hash)]
pub struct ByteString {
    /// Raw inner byte string values as an array of bytes.
    pub value: Option<Vec<u8>>,
}

impl AsRef<[u8]> for ByteString {
    fn as_ref(&self) -> &[u8] {
        match self.value.as_ref() {
            Some(v) => v.as_slice(),
            None => &[],
        }
    }
}

impl PartialEq<&[u8]> for ByteString {
    fn eq(&self, other: &&[u8]) -> bool {
        self.as_ref() == *other
    }
}

impl PartialEq<[u8]> for ByteString {
    fn eq(&self, other: &[u8]) -> bool {
        self.as_ref() == other
    }
}

impl UaNullable for ByteString {
    fn is_ua_null(&self) -> bool {
        self.is_null()
    }
}

#[cfg(feature = "json")]
mod json {
    use std::io::{Read, Write};

    use crate::{json::*, Error};

    use super::ByteString;

    impl JsonEncodable for ByteString {
        fn encode(
            &self,
            stream: &mut JsonStreamWriter<&mut dyn Write>,
            _ctx: &crate::json::Context<'_>,
        ) -> crate::EncodingResult<()> {
            if self.value.is_some() {
                stream.string_value(&self.as_base64())?;
            } else {
                stream.null_value()?;
            }
            Ok(())
        }
    }

    impl JsonDecodable for ByteString {
        fn decode(
            stream: &mut JsonStreamReader<&mut dyn Read>,
            ctx: &Context<'_>,
        ) -> crate::EncodingResult<Self> {
            match stream.peek()? {
                ValueType::String => {
                    if let Some(scope) = ctx.options().allocation {
                        let temporary = scope.child()?;
                        let value = <String as JsonDecodable>::decode(
                            stream,
                            &ctx.with_decode_scope(&temporary),
                        )?;
                        Self::decode_base64(
                            temporary.finish(value),
                            scope,
                            ctx.options().max_byte_string_length,
                        )
                    } else {
                        let text = <String as JsonDecodable>::decode(stream, ctx)?;
                        let value = Self::from_base64_ignore_whitespace(text)
                            .ok_or_else(|| Error::decoding("Cannot decode base64 bytestring"))?;
                        if value.len() > ctx.options().max_byte_string_length {
                            return Err(Error::new(
                                crate::StatusCode::BadEncodingLimitsExceeded,
                                "ByteString exceeds its byte limit",
                            ));
                        }
                        Ok(value)
                    }
                }
                _ => {
                    stream.next_null()?;
                    Ok(Self::null())
                }
            }
        }
    }
}

#[cfg(feature = "xml")]
mod xml {
    use std::io::{Read, Write};
    use {crate::xml::encoding::*, crate::Context, crate::EncodingResult, crate::Error};

    use super::ByteString;

    impl XmlType for ByteString {
        const TAG: &'static str = "ByteString";
    }

    impl XmlEncodable for ByteString {
        fn encode(
            &self,
            writer: &mut opcua_xml::encoding::writer::XmlStreamWriter<&mut dyn Write>,
            _context: &Context<'_>,
        ) -> EncodingResult<()> {
            if self.value.is_some() {
                writer.write_text(&self.as_base64())?;
            }
            Ok(())
        }
    }

    impl XmlDecodable for ByteString {
        fn decode(
            read: &mut opcua_xml::encoding::reader::XmlStreamReader<&mut dyn Read>,
            _context: &Context<'_>,
        ) -> Result<Self, Error> {
            let s = read.read_scalar_text()?;
            if s.is_empty() {
                Ok(ByteString::null())
            } else {
                Ok(ByteString::from_base64_ignore_whitespace(s)
                    .ok_or_else(|| Error::decoding("Cannot decode base64 bytestring"))?)
            }
        }
    }
}

impl SimpleBinaryEncodable for ByteString {
    fn byte_len(&self) -> usize {
        // Length plus the actual length of bytes (if not null)
        4 + match &self.value {
            Some(v) => v.len(),
            None => 0,
        }
    }

    fn encode<S: Write + ?Sized>(&self, stream: &mut S) -> EncodingResult<()> {
        // Strings are uncoded as UTF8 chars preceded by an Int32 length. A -1 indicates a null string
        if let Some(value) = &self.value {
            write_i32(stream, value.len() as i32)?;
            process_encode_io_result(stream.write_all(value))
        } else {
            write_i32(stream, -1)
        }
    }
}

impl SimpleBinaryDecodable for ByteString {
    fn decode<S: Read + ?Sized>(
        stream: &mut S,
        decoding_options: &DecodingOptions<'_>,
    ) -> EncodingResult<Self> {
        let len = read_i32(stream)?;
        // Null string?
        if len == -1 {
            Ok(ByteString::null())
        } else if len < -1 {
            Err(Error::decoding(format!(
                "ByteString buf length is a negative number {len}"
            )))
        } else if len as usize > decoding_options.max_byte_string_length {
            Err(Error::decoding(format!(
                "ByteString length {} exceeds decoding limit {}",
                len, decoding_options.max_byte_string_length
            )))
        } else {
            // Create a buffer filled with zeroes and read the byte string over the top
            decoding_options.admit_array::<u8>(len as usize)?;
            let mut buf = Vec::new();
            buf.try_reserve_exact(len as usize).map_err(|_| {
                Error::new(
                    StatusCode::BadOutOfMemory,
                    "cannot allocate admitted native ByteString body",
                )
            })?;
            buf.resize(len as usize, 0);
            process_decode_io_result(stream.read_exact(&mut buf))?;
            Ok(ByteString { value: Some(buf) })
        }
    }
}

impl<'a, T> From<&'a T> for ByteString
where
    T: AsRef<[u8]> + ?Sized,
{
    fn from(value: &'a T) -> Self {
        Self::from(value.as_ref().to_vec())
    }
}

impl From<Vec<u8>> for ByteString {
    fn from(value: Vec<u8>) -> Self {
        // Empty bytes will be treated as Some([])
        ByteString { value: Some(value) }
    }
}

impl From<Guid> for ByteString {
    fn from(value: Guid) -> Self {
        ByteString::from(uuid::Uuid::from(value).to_bytes_le().to_vec())
    }
}

impl TryFrom<&ByteString> for Guid {
    type Error = ();

    fn try_from(value: &ByteString) -> Result<Self, Self::Error> {
        if value.is_null_or_empty() {
            Err(())
        } else {
            let bytes = value.as_ref();
            if bytes.len() != 16 {
                Err(())
            } else {
                let mut guid = [0u8; 16];
                guid.copy_from_slice(bytes);
                Ok(Guid::from(uuid::Uuid::from_bytes_le(guid)))
            }
        }
    }
}

impl From<ByteString> for String {
    fn from(value: ByteString) -> Self {
        value.as_base64()
    }
}

impl Default for ByteString {
    fn default() -> Self {
        ByteString::null()
    }
}

impl ByteString {
    #[cfg(any(feature = "json", feature = "xml"))]
    /// Decode an admitted lexical input without allocating unowned normalization scratch.
    pub(crate) fn decode_base64(
        input: crate::admission::Decoded<String>,
        scope: &DecodeScope,
        limit: usize,
    ) -> EncodingResult<Self> {
        let original = scope.allocation_lease()?;
        if !input.is_admitted_by(original.budget()) {
            return Err(Error::new(
                StatusCode::BadInvalidArgument,
                "Base64 input belongs to another allocation domain",
            ));
        }
        let input = input.map(|mut text| {
            text.retain(|character| !character.is_whitespace());
            text
        });
        Self::decode_base64_text(&input, scope, limit)
    }

    /// Decode a borrowed canonical lexical value after exact output admission.
    pub(crate) fn decode_base64_text(
        input: &str,
        scope: &DecodeScope,
        limit: usize,
    ) -> EncodingResult<Self> {
        let padding = input
            .as_bytes()
            .iter()
            .rev()
            .take_while(|&&byte| byte == b'=')
            .count();
        if !input.len().is_multiple_of(4) || padding > 2 {
            return Err(Error::decoding(
                "Invalid canonical base64 length or padding",
            ));
        }
        let length = input
            .len()
            .checked_div(4)
            .and_then(|groups| groups.checked_mul(3))
            .and_then(|length| length.checked_sub(padding))
            .ok_or_else(|| Error::decoding("Invalid base64 output length"))?;
        if length > limit {
            return Err(Error::new(
                StatusCode::BadEncodingLimitsExceeded,
                "Base64 output exceeds its byte-string limit",
            ));
        }
        scope.reserve_array::<u8>(length)?;
        let mut bytes = Vec::new();
        bytes.try_reserve_exact(length).map_err(|_| {
            Error::new(
                StatusCode::BadOutOfMemory,
                "Cannot allocate admitted base64 output",
            )
        })?;
        if bytes.capacity() != length {
            return Err(Error::new(
                StatusCode::BadInternalError,
                "Base64 backing differs from admission",
            ));
        }
        bytes.resize(length, 0);
        let written = STANDARD
            .decode_slice(input.as_bytes(), &mut bytes)
            .map_err(|_| Error::decoding("Invalid base64 byte string"))?;
        if written != length {
            return Err(Error::decoding(
                "Base64 length differs from its decoded data",
            ));
        }
        Ok(Self::from(bytes))
    }

    /// Copy borrowed octets into the enclosing original scope before publication.
    pub fn copy_from(bytes: &[u8], scope: &DecodeScope) -> EncodingResult<Self> {
        let mut copy = scope.vector::<u8>(bytes.len())?;
        copy.extend_from_slice(bytes);
        Ok(Self::from(copy))
    }

    /// Copy octets after admitting the exact backing; preserve null and empty values.
    pub fn try_clone(&self, scope: &DecodeScope) -> EncodingResult<Self> {
        let Some(bytes) = self.value.as_ref() else {
            return Ok(Self::null());
        };
        scope.reserve_array::<u8>(bytes.len())?;
        let mut copy = Vec::new();
        copy.try_reserve_exact(bytes.len()).map_err(|_| {
            Error::new(
                StatusCode::BadOutOfMemory,
                "ByteString copy allocation failed",
            )
        })?;
        if copy.capacity() != bytes.len() {
            return Err(Error::new(
                StatusCode::BadInternalError,
                "ByteString copy differs from admitted layout",
            ));
        }
        copy.extend_from_slice(bytes);
        Ok(Self::from(copy))
    }

    /// Create a null string (not the same as an empty string)
    pub fn null() -> ByteString {
        ByteString { value: None }
    }

    /// Test if the string is null
    pub fn is_null(&self) -> bool {
        self.value.is_none()
    }

    /// Test if the bytestring has an empty value (not the same as null)
    pub fn is_empty(&self) -> bool {
        if let Some(v) = &self.value {
            v.is_empty()
        } else {
            false
        }
    }

    /// Test if the string is null or empty
    pub fn is_null_or_empty(&self) -> bool {
        self.is_null() || self.is_empty()
    }

    /// Creates a byte string from a base64 encoded string
    pub fn from_base64(data: &str) -> Option<ByteString> {
        if let Ok(bytes) = STANDARD.decode(data) {
            Some(Self::from(bytes))
        } else {
            None
        }
    }

    /// Creates a byte string from a base64 encoded string, ignoring whitespace.
    pub fn from_base64_ignore_whitespace(mut data: String) -> Option<ByteString> {
        data.retain(|c| !c.is_whitespace());
        if let Ok(bytes) = STANDARD.decode(&data) {
            Some(Self::from(bytes))
        } else {
            None
        }
    }

    /// Encodes the bytestring as a base64 encoded string
    pub fn as_base64(&self) -> String {
        // Base64 encodes the byte string so it can be represented as a string
        if let Some(ref value) = self.value {
            STANDARD.encode(value)
        } else {
            STANDARD.encode("")
        }
    }

    /// Select inclusive octet positions, clipping an upper bound beyond the value.
    pub fn substring(
        &self,
        min: usize,
        max: usize,
        scope: &DecodeScope,
    ) -> Result<Self, StatusCode> {
        let value = self
            .value
            .as_deref()
            .ok_or(StatusCode::BadIndexRangeNoData)?;
        if min > max || min >= value.len() {
            return Err(StatusCode::BadIndexRangeNoData);
        }
        let last = max.min(value.len() - 1);
        let selected = value
            .get(min..=last)
            .ok_or(StatusCode::BadIndexRangeNoData)?;
        scope
            .reserve_array::<u8>(selected.len())
            .map_err(|error| error.status())?;
        let mut result = Vec::new();
        result
            .try_reserve_exact(selected.len())
            .map_err(|_| StatusCode::BadOutOfMemory)?;
        if result.capacity() != selected.len() {
            return Err(StatusCode::BadInternalError);
        }
        result.extend_from_slice(selected);
        Ok(Self::from(result))
    }

    /// Validate an exact indexed replacement without touching the destination.
    pub(crate) fn validate_substring_write(
        &self,
        first: usize,
        last: usize,
        other: &Self,
    ) -> Result<(), StatusCode> {
        let bytes = self
            .value
            .as_deref()
            .ok_or(StatusCode::BadIndexRangeNoData)?;
        if first > last || last >= bytes.len() {
            return Err(StatusCode::BadIndexRangeNoData);
        }
        let replacement = other
            .value
            .as_deref()
            .ok_or(StatusCode::BadIndexRangeDataMismatch)?;
        if replacement.len() != last - first + 1 {
            return Err(StatusCode::BadIndexRangeDataMismatch);
        }
        Ok(())
    }

    /// Replace a complete exact octet range without allocation or partial application.
    pub(crate) fn replaced_substring(
        &self,
        first: usize,
        last: usize,
        other: &Self,
        scope: &DecodeScope,
    ) -> Result<Self, StatusCode> {
        self.validate_substring_write(first, last, other)?;
        let source = self
            .value
            .as_deref()
            .ok_or(StatusCode::BadIndexRangeNoData)?;
        scope
            .reserve_array::<u8>(source.len())
            .map_err(|error| error.status())?;
        let mut result = Vec::new();
        result
            .try_reserve_exact(source.len())
            .map_err(|_| StatusCode::BadOutOfMemory)?;
        if result.capacity() != source.len() {
            return Err(StatusCode::BadInternalError);
        }
        result.extend_from_slice(source);
        result
            .get_mut(first..=last)
            .ok_or(StatusCode::BadIndexRangeNoData)?
            .copy_from_slice(other.as_ref());
        Ok(Self::from(result))
    }

    /// Length of the byte string in bytes.
    pub fn len(&self) -> usize {
        if let Some(ref v) = self.value {
            v.len()
        } else {
            0
        }
    }
}

#[test]
fn bytestring_null() {
    let v = ByteString::null();
    assert!(v.is_null());
}

#[test]
fn bytestring_empty() {
    let v = ByteString::from(&[]);
    assert!(!v.is_null());
    assert!(v.is_null_or_empty());
    assert!(v.is_empty());
}

#[test]
fn bytestring_bytes() {
    let a = [0x1u8, 0x2u8, 0x3u8, 0x4u8];
    let v = ByteString::from(&a);
    assert!(!v.is_null());
    assert!(!v.is_empty());
    assert_eq!(v.value.as_ref().unwrap(), &a);
}

#[test]
fn bytestring_substring() {
    let range_context = crate::ContextOwned::new_default(
        crate::namespaces::NamespaceMap::try_default().expect("test namespace root admission"),
        crate::DecodingOptions::default(),
    );
    let text_scope = crate::admission::DecodeScope::new(range_context.allocation_budget());
    let a = [0x1u8, 0x2u8, 0x3u8, 0x4u8];
    let v = ByteString::from(&a);
    let v2 = v.substring(2, 10000, &text_scope).unwrap();
    let a2 = v2.value.as_ref().unwrap().as_slice();
    assert_eq!(a2, &a[2..]);

    let v2 = v.substring(2, 2, &text_scope).unwrap();
    let a2 = v2.value.as_ref().unwrap().as_slice();
    assert_eq!(a2, &a[2..3]);

    let v2 = v.substring(0, 2000, &text_scope).unwrap();
    assert_eq!(v, v2);
    assert_eq!(v2.value.as_ref().unwrap(), &a);

    assert!(v.substring(4, 10000, &text_scope).is_err());
    assert!(ByteString::null().substring(0, 0, &text_scope).is_err());
}

impl crate::admission::cloning::AdmittedClone for ByteString {
    fn try_clone(&self, scope: &crate::admission::DecodeScope) -> crate::EncodingResult<Self> {
        Ok(Self {
            value: crate::admission::cloning::AdmittedClone::try_clone(&self.value, scope)?,
        })
    }
}

#[cfg(test)]
mod ownership_tests {
    use super::*;
    use ng_gateway_runtime::admission::ByteBudget;

    #[cfg(feature = "json")]
    fn decode_json(wire: &[u8], context: &crate::Context<'_>) -> EncodingResult<ByteString> {
        let mut input = wire;
        let mut reader = crate::json::JsonStreamReader::new(&mut input as &mut dyn Read);
        crate::json::JsonDecodable::decode(&mut reader, context)
    }

    #[cfg(feature = "json")]
    #[test]
    fn json_base64_keeps_only_actual_output_credit_and_recovers() -> EncodingResult<()> {
        let budget = {
            let root = ByteBudget::control_bytes().expect("test root layout");
            ByteBudget::try_new(root.checked_add(8).expect("test quota total"))
                .expect("test budget admission")
        };
        let mut pressure = ng_gateway_runtime::admission::ByteLease::new(budget.clone());
        assert!(pressure.grow(4));
        let scope = DecodeScope::new(&budget);
        let owner = crate::ContextOwned::new_default(
            crate::namespaces::NamespaceMap::try_default().expect("test namespace root admission"),
            crate::DecodingOptions::default(),
        );
        let context = owner.context();
        let context = context.with_decode_scope(&scope);
        let refused = decode_json(br#""YQ==""#, &context);
        assert!(
            matches!(refused, Err(error) if error.status() == StatusCode::BadEncodingLimitsExceeded)
        );
        assert_eq!(
            budget.used_bytes(),
            4 + ByteBudget::control_bytes().expect("root layout")
        );
        drop(pressure);
        let value = decode_json(br#""YQ==""#, &context)?;
        assert_eq!(value.as_ref(), b"a");
        assert_eq!(
            budget.used_bytes(),
            1 + ByteBudget::control_bytes().expect("root layout"),
            "temporary base64 text did not retire"
        );
        let value = scope.finish(value);
        assert_eq!(
            budget.used_bytes(),
            1 + ByteBudget::control_bytes().expect("root layout")
        );
        drop(value);
        assert_eq!(
            budget.used_bytes(),
            ByteBudget::control_bytes().expect("root layout")
        );
        Ok(())
    }

    #[cfg(feature = "json")]
    #[test]
    fn json_base64_preserves_padding_whitespace_and_empty_semantics() -> EncodingResult<()> {
        for (wire, expected) in [
            (br#""""#.as_slice(), b"".as_slice()),
            (br#""YQ==""#.as_slice(), b"a".as_slice()),
            (br#""YWI=""#.as_slice(), b"ab".as_slice()),
            (br#""YWJj""#.as_slice(), b"abc".as_slice()),
            (br#"" YW Jj \u2003ZA== ""#.as_slice(), b"abcd".as_slice()),
        ] {
            let budget = {
                let root = ByteBudget::control_bytes().expect("test root layout");
                ByteBudget::try_new(root.checked_add(4096).expect("test quota total"))
                    .expect("test budget admission")
            };
            let scope = DecodeScope::new(&budget);
            let owner = crate::ContextOwned::new_default(
                crate::namespaces::NamespaceMap::try_default()
                    .expect("test namespace root admission"),
                crate::DecodingOptions::default(),
            );
            let context = owner.context();
            let value = decode_json(wire, &context.with_decode_scope(&scope))?;
            assert!(!value.is_null());
            assert_eq!(value.as_ref(), expected);
            assert_eq!(
                budget.used_bytes(),
                expected.len() + ByteBudget::control_bytes().expect("root layout")
            );
            drop(scope.finish(value));
            assert_eq!(
                budget.used_bytes(),
                ByteBudget::control_bytes().expect("root layout")
            );
        }
        Ok(())
    }

    #[cfg(feature = "json")]
    #[test]
    fn json_base64_rejects_malformed_input_without_retaining_credit() -> EncodingResult<()> {
        for wire in [
            br#""YQ""#.as_slice(),
            br#""YQ===""#.as_slice(),
            br#""!!!!""#.as_slice(),
            br#""YR==""#.as_slice(),
        ] {
            let budget = {
                let root = ByteBudget::control_bytes().expect("test root layout");
                ByteBudget::try_new(root.checked_add(4096).expect("test quota total"))
                    .expect("test budget admission")
            };
            let scope = DecodeScope::new(&budget);
            let owner = crate::ContextOwned::new_default(
                crate::namespaces::NamespaceMap::try_default()
                    .expect("test namespace root admission"),
                crate::DecodingOptions::default(),
            );
            let context = owner.context();
            let result = decode_json(wire, &context.with_decode_scope(&scope));
            assert!(matches!(result, Err(error) if error.status() == StatusCode::BadDecodingError));
            drop(scope);
            assert_eq!(
                budget.used_bytes(),
                ByteBudget::control_bytes().expect("root layout")
            );
        }
        Ok(())
    }

    /// Copy admission preserves nullable semantics and remains charged until the real copy drops.
    #[test]
    fn bytestring_admitted_copy_refuses_and_recovers() -> EncodingResult<()> {
        let budget = {
            let root = ByteBudget::control_bytes().expect("test root layout");
            ByteBudget::try_new(root.checked_add(4).expect("test quota total"))
                .expect("test budget admission")
        };
        let source = ByteString::from(vec![1, 2, 3, 4]);
        let scope = DecodeScope::new(&budget);
        let copy = source.try_clone(&scope)?;
        let copy = scope.finish(copy);
        assert_eq!(copy.as_ref(), &source);
        assert_eq!(
            budget.used_bytes(),
            4 + ByteBudget::control_bytes().expect("root layout")
        );
        let full = DecodeScope::new(&budget);
        assert!(matches!(source.try_clone(&full), Err(error)
            if error.status() == StatusCode::BadEncodingLimitsExceeded));
        assert!(ByteString::null().try_clone(&full)?.is_null());
        assert!(ByteString::from(Vec::new()).try_clone(&full)?.is_empty());
        assert_eq!(
            budget.used_bytes(),
            4 + ByteBudget::control_bytes().expect("root layout")
        );
        drop(copy);
        assert_eq!(
            budget.used_bytes(),
            ByteBudget::control_bytes().expect("root layout")
        );
        let recovered = source.try_clone(&full)?;
        let recovered = full.finish(recovered);
        assert_eq!(recovered.as_ref(), &source);
        drop(recovered);
        assert_eq!(
            budget.used_bytes(),
            ByteBudget::control_bytes().expect("root layout")
        );
        Ok(())
    }
}
