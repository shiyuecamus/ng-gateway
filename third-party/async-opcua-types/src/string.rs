// OPCUA for Rust
// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2017-2024 Adam Lock

//! Contains the implementation of `UAString`.

use std::{
    fmt,
    io::{Read, Write},
    ops::Range,
};

use crate::{
    encoding::{process_decode_io_result, process_encode_io_result, write_i32, EncodingResult},
    read_i32, DecodingOptions, Error, OutOfRange, SimpleBinaryDecodable, SimpleBinaryEncodable,
    StatusCode, UaNullable,
};

/// To avoid naming conflict hell, the OPC UA String type is typed `UAString` so it does not collide
/// with the Rust `String`.
///
/// A string contains UTF-8 encoded characters or a null value. A null value is distinct from
/// being an empty string so internally, the code maintains that distinction by holding the value
/// as an `Option<String>`.
#[derive(Eq, PartialEq, Debug, Clone, Hash)]
pub struct UAString {
    value: Option<String>,
}

impl TryFrom<(&str, crate::admission::DecodeScope)> for crate::admission::Decoded<UAString> {
    type Error = Error;

    /// Admit the actual UTF-8 backing before copying and retain its original domain.
    fn try_from((text, scope): (&str, crate::admission::DecodeScope)) -> EncodingResult<Self> {
        let mut bytes = scope.vector::<u8>(text.len())?;
        bytes.extend_from_slice(text.as_bytes());
        let value = String::from_utf8(bytes).map_err(|_| {
            Error::new(
                StatusCode::BadEncodingError,
                "Native UTF-8 construction failed",
            )
        })?;
        Ok(scope.finish(UAString::from(value)))
    }
}

impl fmt::Display for UAString {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if let Some(ref value) = self.value {
            write!(f, "{value}")
        } else {
            write!(f, "[null]")
        }
    }
}

impl UaNullable for UAString {
    fn is_ua_null(&self) -> bool {
        self.is_null()
    }
}

#[cfg(feature = "json")]
mod json {
    use std::io::{Read, Write};
    use struson::{
        reader::{JsonReader, JsonStreamReader, ValueType},
        writer::{JsonStreamWriter, JsonWriter},
    };

    use crate::json::{Context, JsonDecodable, JsonEncodable};

    use super::{EncodingResult, UAString};

    impl JsonEncodable for UAString {
        fn encode(
            &self,
            stream: &mut JsonStreamWriter<&mut dyn Write>,
            _ctx: &Context<'_>,
        ) -> EncodingResult<()> {
            if let Some(s) = self.value() {
                stream.string_value(s)?;
            } else {
                stream.null_value()?;
            }

            Ok(())
        }
    }

    impl JsonDecodable for UAString {
        fn decode(
            stream: &mut JsonStreamReader<&mut dyn Read>,
            ctx: &Context<'_>,
        ) -> EncodingResult<Self> {
            match stream.peek()? {
                ValueType::String => Ok(<String as JsonDecodable>::decode(stream, ctx)?.into()),
                _ => {
                    stream.next_null()?;
                    Ok(UAString::null())
                }
            }
        }
    }
}

impl SimpleBinaryEncodable for UAString {
    fn byte_len(&self) -> usize {
        // Length plus the actual string length in bytes for a non-null string.
        4 + match &self.value {
            Some(s) => s.len(),
            None => 0,
        }
    }

    fn encode<S: Write + ?Sized>(&self, stream: &mut S) -> EncodingResult<()> {
        // Strings are encoded as UTF8 chars preceded by an Int32 length. A -1 indicates a null string
        match &self.value {
            Some(s) => {
                write_i32(stream, s.len() as i32)?;
                let buf = s.as_bytes();
                process_encode_io_result(stream.write_all(buf))
            }
            None => write_i32(stream, -1),
        }
    }
}

impl SimpleBinaryDecodable for UAString {
    fn decode<S: Read + ?Sized>(
        stream: &mut S,
        decoding_options: &DecodingOptions<'_>,
    ) -> EncodingResult<Self> {
        let len = read_i32(stream)?;
        // Null string?
        if len == -1 {
            Ok(UAString::null())
        } else if len < -1 {
            Err(Error::decoding(format!(
                "String buf length is a negative number {len}"
            )))
        } else if len as usize > decoding_options.max_string_length {
            Err(Error::decoding(format!(
                "String buf length {} exceeds decoding limit {}",
                len, decoding_options.max_string_length
            )))
        } else {
            // Create a buffer filled with zeroes and read the string over the top
            decoding_options.admit_array::<u8>(len as usize)?;
            let mut buf = Vec::new();
            buf.try_reserve_exact(len as usize).map_err(|_| {
                Error::new(
                    StatusCode::BadOutOfMemory,
                    "cannot allocate admitted native String body",
                )
            })?;
            buf.resize(len as usize, 0);
            process_decode_io_result(stream.read_exact(&mut buf))?;
            let value = String::from_utf8(buf).map_err(|err| {
                Error::decoding(format!("Decoded string was not valid UTF-8 - {err}"))
            })?;
            Ok(UAString::from(value))
        }
    }
}

#[cfg(feature = "xml")]
mod xml {
    use std::io::{Read, Write};
    use {crate::xml::encoding::*, crate::Context, crate::Error};

    use super::UAString;

    impl XmlType for UAString {
        const TAG: &'static str = "String";
    }

    impl XmlEncodable for UAString {
        fn encode(
            &self,
            writer: &mut opcua_xml::encoding::writer::XmlStreamWriter<&mut dyn Write>,
            _ctx: &Context<'_>,
        ) -> Result<(), Error> {
            if let Some(s) = self.value() {
                writer.write_text(s)?;
            }

            Ok(())
        }
    }

    impl XmlDecodable for UAString {
        fn decode(
            read: &mut opcua_xml::encoding::reader::XmlStreamReader<&mut dyn Read>,
            context: &Context<'_>,
        ) -> Result<Self, Error> {
            Ok(<String as XmlDecodable>::decode(read, context)?.into())
        }
    }
}

impl From<UAString> for String {
    fn from(value: UAString) -> Self {
        value.value.unwrap_or_default()
    }
}

impl AsRef<str> for UAString {
    fn as_ref(&self) -> &str {
        if self.is_null() {
            ""
        } else {
            self.value.as_ref().unwrap()
        }
    }
}

impl<'a> From<&'a str> for UAString {
    fn from(value: &'a str) -> Self {
        Self::from(value.to_string())
    }
}

impl From<&String> for UAString {
    fn from(value: &String) -> Self {
        UAString {
            value: Some(value.clone()),
        }
    }
}

impl From<String> for UAString {
    fn from(value: String) -> Self {
        UAString { value: Some(value) }
    }
}

impl From<Option<String>> for UAString {
    fn from(value: Option<String>) -> Self {
        UAString { value }
    }
}

impl Default for UAString {
    fn default() -> Self {
        UAString::null()
    }
}

impl PartialEq<str> for UAString {
    fn eq(&self, other: &str) -> bool {
        match self.value {
            None => false,
            Some(ref v) => v.eq(other),
        }
    }
}

impl PartialEq<&str> for UAString {
    fn eq(&self, other: &&str) -> bool {
        match self.value {
            None => false,
            Some(ref v) => v.eq(other),
        }
    }
}

impl PartialEq<&String> for UAString {
    fn eq(&self, other: &&String) -> bool {
        match self.value {
            None => false,
            Some(ref v) => v.eq(*other),
        }
    }
}

impl PartialEq<String> for UAString {
    fn eq(&self, other: &String) -> bool {
        match self.value {
            None => false,
            Some(ref v) => v.eq(other),
        }
    }
}

impl UAString {
    /// Copy borrowed text only after admitting its exact UTF-8 backing in the retained scope.
    pub fn copy_from(value: &str, scope: &crate::admission::DecodeScope) -> EncodingResult<Self> {
        scope.reserve_array::<u8>(value.len())?;
        let mut copied = String::new();
        copied.try_reserve_exact(value.len()).map_err(|_| {
            Error::new(
                StatusCode::BadOutOfMemory,
                "Cannot allocate admitted native text",
            )
        })?;
        if copied.capacity() != value.len() {
            return Err(Error::new(
                StatusCode::BadInternalError,
                "Native text backing differs from admission",
            ));
        }
        copied.push_str(value);
        Ok(Self::from(copied))
    }

    /// Get the inner raw value.
    pub fn value(&self) -> &Option<String> {
        &self.value
    }

    /// Set the inner value.
    pub fn set_value(&mut self, value: Option<String>) {
        self.value = value;
    }

    /// Returns true if the string is null or empty, false otherwise
    pub fn is_empty(&self) -> bool {
        self.value.is_none() || self.value.as_ref().is_some_and(|v| v.is_empty())
    }

    /// Returns the length of the string in bytes or -1 for null.
    pub fn len(&self) -> isize {
        if let Some(v) = &self.value {
            v.len() as isize
        } else {
            -1
        }
    }

    /// Create a null string (not the same as an empty string).
    pub fn null() -> UAString {
        UAString { value: None }
    }

    /// Test if the string is null.
    pub fn is_null(&self) -> bool {
        self.value.is_none()
    }

    /// Select inclusive Unicode scalar positions, clipping an upper bound beyond the text.
    pub fn substring(
        &self,
        min: usize,
        max: usize,
        scope: &crate::admission::DecodeScope,
    ) -> Result<Self, StatusCode> {
        let value = self
            .value
            .as_deref()
            .ok_or(StatusCode::BadIndexRangeNoData)?;
        Self::substring_text(value, min, max, scope)
    }

    /// Borrowed lexical fields use the same Unicode-scalar selection kernel without a temporary String.
    pub(crate) fn substring_text(
        value: &str,
        min: usize,
        max: usize,
        scope: &crate::admission::DecodeScope,
    ) -> Result<Self, StatusCode> {
        let range = scalar_range(value, min, max, UpperBound::Clip)
            .map_err(|_| StatusCode::BadIndexRangeNoData)?;
        let value = value.get(range).ok_or(StatusCode::BadIndexRangeNoData)?;
        Self::copy_from(value, scope).map_err(|error| error.status())
    }

    /// Build one exact replacement without mutating the original text on failure.
    pub(crate) fn replaced_substring(
        &self,
        min: usize,
        max: usize,
        other: &Self,
        scope: &crate::admission::DecodeScope,
    ) -> Result<Self, StatusCode> {
        let value = self
            .value
            .as_deref()
            .ok_or(StatusCode::BadIndexRangeNoData)?;
        let range = scalar_range(value, min, max, UpperBound::Exact)
            .map_err(|_| StatusCode::BadIndexRangeNoData)?;
        let replacement = other
            .value
            .as_deref()
            .ok_or(StatusCode::BadIndexRangeDataMismatch)?;
        let expected = max
            .checked_sub(min)
            .and_then(|width| width.checked_add(1))
            .ok_or(StatusCode::BadIndexRangeDataMismatch)?;
        if replacement.chars().count() != expected {
            return Err(StatusCode::BadIndexRangeDataMismatch);
        }
        let prefix = value
            .get(..range.start)
            .ok_or(StatusCode::BadIndexRangeNoData)?;
        let suffix = value
            .get(range.end..)
            .ok_or(StatusCode::BadIndexRangeNoData)?;
        let capacity = prefix
            .len()
            .checked_add(replacement.len())
            .and_then(|n| n.checked_add(suffix.len()))
            .ok_or(StatusCode::BadOutOfMemory)?;
        scope
            .reserve_array::<u8>(capacity)
            .map_err(|error| error.status())?;
        let mut result = String::new();
        result
            .try_reserve_exact(capacity)
            .map_err(|_| StatusCode::BadOutOfMemory)?;
        if result.capacity() != capacity {
            return Err(StatusCode::BadInternalError);
        }
        result.push_str(prefix);
        result.push_str(replacement);
        result.push_str(suffix);
        Ok(Self::from(result))
    }
}

/// A read may clip its upper bound; a write must cover the requested text interval exactly.
enum UpperBound {
    Clip,
    Exact,
}

/// Translate logical Unicode scalar positions to complete UTF-8 byte boundaries in one pass.
fn scalar_range(
    value: &str,
    first: usize,
    last: usize,
    upper: UpperBound,
) -> Result<Range<usize>, OutOfRange> {
    if first > last {
        return Err(OutOfRange);
    }
    let mut characters = value.char_indices();
    let (start, initial) = characters.nth(first).ok_or(OutOfRange)?;
    if first == last {
        return Ok(start..start + initial.len_utf8());
    }
    let end = match characters.nth(last - first - 1) {
        Some((offset, character)) => offset + character.len_utf8(),
        None if matches!(upper, UpperBound::Clip) => value.len(),
        None => return Err(OutOfRange),
    };
    Ok(start..end)
}

#[test]
fn string_null() {
    let s = UAString::null();
    assert!(s.is_null());
    assert!(s.is_empty());
    assert_eq!(s.len(), -1);
}

#[test]
fn string_empty() {
    let s = UAString::from("");
    assert!(!s.is_null());
    assert!(s.is_empty());
    assert_eq!(s.len(), 0);
}

#[test]
fn string_value() {
    let v = "Mary had a little lamb";
    let s = UAString::from(v);
    assert!(!s.is_null());
    assert!(!s.is_empty());
    assert_eq!(s.as_ref(), v);
}

#[test]
#[allow(clippy::comparison_to_empty)]
fn string_eq() {
    let s = UAString::null();
    assert!(!s.eq(""));

    let s = UAString::from("");
    assert!(s.eq(""));

    let s = UAString::from("Sunshine");
    assert!(s.ne("Moonshine"));
    assert!(s.eq("Sunshine"));
    assert!(!s.eq("Sunshine "));
}

#[test]
fn string_substring() {
    let range_context = crate::ContextOwned::new_default(
        crate::namespaces::NamespaceMap::try_default().expect("test namespace root admission"),
        crate::DecodingOptions::default(),
    );
    let text_scope = crate::admission::DecodeScope::new(range_context.allocation_budget());
    let a = "Mary had a little lamb";
    let v = UAString::from(a);
    let v2 = v.substring(0, 4, &text_scope).unwrap();
    let a2 = v2.as_ref();
    assert_eq!(a2, "Mary ");

    let v2 = v.substring(2, 2, &text_scope).unwrap();
    let a2 = v2.as_ref();
    assert_eq!(a2, "r");

    let v2 = v.substring(0, 2000, &text_scope).unwrap();
    assert_eq!(v, v2);
    assert_eq!(v2.as_ref(), a);

    assert!(v.substring(22, 10000, &text_scope).is_err());

    assert!(UAString::null().substring(0, 0, &text_scope).is_err());
}

/// Consuming native string conversion preserves UTF-8 backing instead of silently cloning it.
#[test]
fn native_type_cache_string_conversion_moves_existing_backing() {
    let mut source = String::with_capacity(4096);
    source.push_str("native 水");
    let pointer = source.as_ptr();
    let capacity = source.capacity();
    let converted = String::from(UAString::from(source));
    assert_eq!(converted, "native 水");
    assert_eq!(converted.as_ptr(), pointer);
    assert_eq!(converted.capacity(), capacity);
    assert_eq!(String::from(UAString::null()), "");
    assert_eq!(String::from(UAString::from(String::new())), "");
}

impl crate::admission::cloning::AdmittedClone for UAString {
    fn try_clone(&self, scope: &crate::admission::DecodeScope) -> crate::EncodingResult<Self> {
        Ok(Self {
            value: crate::admission::cloning::AdmittedClone::try_clone(&self.value, scope)?,
        })
    }
}

#[cfg(test)]
mod scoped_text_construction_tests {
    use crate::{
        admission::{DecodeScope, Decoded},
        LocalizedText, NodeId, QualifiedName, StatusCode, UAString,
    };
    use ng_gateway_runtime::admission::ByteBudget;

    #[test]
    fn scoped_text_retains_exact_backing_after_source_drop() -> crate::EncodingResult<()> {
        let budget = {
            let root = ByteBudget::control_bytes().expect("test root layout");
            ByteBudget::try_new(root.checked_add(4096).expect("test quota total"))
                .expect("test budget admission")
        };
        let input = "通道/温度".to_owned();
        let length = input.len();
        let value = Decoded::<UAString>::try_from((input.as_str(), DecodeScope::new(&budget)))?;
        assert_eq!(
            budget.used_bytes(),
            length + ByteBudget::control_bytes().expect("root layout")
        );
        drop(input);
        assert_eq!(value.as_ref().as_ref(), "通道/温度");
        let name = Decoded::<QualifiedName>::try_from((2, "温度", DecodeScope::new(&budget)))?;
        let display =
            Decoded::<LocalizedText>::try_from(("zh", "温度", DecodeScope::new(&budget)))?;
        let id = Decoded::<NodeId>::try_from((
            2,
            format_args!("ch.{}", "通道"),
            DecodeScope::new(&budget),
        ))?;
        assert_eq!(name.namespace_index, 2);
        assert_eq!(display.locale.as_ref(), "zh");
        assert_eq!(id.as_ref(), &NodeId::new(2, "ch.通道"));
        drop(value);
        drop(name);
        drop(display);
        drop(id);
        assert_eq!(
            budget.used_bytes(),
            ByteBudget::control_bytes().expect("root layout")
        );
        Ok(())
    }

    #[test]
    fn composite_text_refusal_retires_every_prepared_field() {
        let budget = {
            let root = ByteBudget::control_bytes().expect("test root layout");
            ByteBudget::try_new(root.checked_add(3).expect("test quota total"))
                .expect("test budget admission")
        };
        assert!(
            matches!(Decoded::<LocalizedText>::try_from(("en", "温度", DecodeScope::new(&budget))),
            Err(error) if error.status() == StatusCode::BadEncodingLimitsExceeded)
        );
        assert_eq!(
            budget.used_bytes(),
            ByteBudget::control_bytes().expect("root layout")
        );
        let denied = {
            let root = ByteBudget::control_bytes().expect("test root layout");
            ByteBudget::try_new(root.checked_add(0).expect("test quota total"))
                .expect("test budget admission")
        };
        assert!(
            matches!(Decoded::<NodeId>::try_from((2, format_args!("{0}", "point"), DecodeScope::new(&denied))),
            Err(error) if error.status() == StatusCode::BadEncodingLimitsExceeded)
        );
        assert_eq!(
            denied.used_bytes(),
            ByteBudget::control_bytes().expect("root layout")
        );
    }
}
