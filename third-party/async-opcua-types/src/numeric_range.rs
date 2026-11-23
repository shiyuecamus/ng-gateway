// OPCUA for Rust
// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2017-2024 Adam Lock

//! Checked, flat NumericRange axes and their exact OPC UA String encoding.

use std::{
    fmt,
    io::{Read, Write},
    ops::RangeInclusive,
    slice,
    str::FromStr,
};

#[cfg(feature = "json")]
use crate::json::JsonWriter;
use crate::{
    process_encode_io_result, write_i32, DecodingOptions, EncodingResult, Error,
    SimpleBinaryDecodable, SimpleBinaryEncodable, StatusCode, UAString, UaNullable,
};
use thiserror::Error as ThisError;

/// Invalid range syntax or failure to allocate its checked axis storage.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ThisError)]
pub enum NumericRangeError {
    /// Malformed syntax, numeric overflow, or a reversed logical interval.
    #[error("Invalid OPC UA NumericRange")]
    InvalidSyntax,
    /// The native axis vector could not be allocated.
    #[error("Cannot allocate OPC UA NumericRange axes")]
    Allocation,
    /// The original allocation domain rejected axis storage or became unavailable.
    #[error("Cannot admit OPC UA NumericRange axes: {0}")]
    Admission(StatusCode),
}

impl From<NumericRangeError> for StatusCode {
    fn from(error: NumericRangeError) -> Self {
        match error {
            NumericRangeError::InvalidSyntax => Self::BadIndexRangeInvalid,
            NumericRangeError::Allocation => Self::BadOutOfMemory,
            NumericRangeError::Admission(status) => status,
        }
    }
}

impl From<NumericRangeError> for Error {
    fn from(error: NumericRangeError) -> Self {
        match error {
            NumericRangeError::InvalidSyntax => Self::decoding(error),
            NumericRangeError::Allocation => Self::new(StatusCode::BadOutOfMemory, error),
            NumericRangeError::Admission(status) => Self::new(status, error),
        }
    }
}

/// One inclusive logical array axis; equal endpoints denote a single element.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Axis {
    first: u32,
    last: u32,
}

impl Axis {
    /// First included coordinate.
    pub fn first(self) -> u32 {
        self.first
    }

    /// Last included coordinate.
    pub fn last(self) -> u32 {
        self.last
    }

    /// Number of included logical elements, without UInt32 overflow.
    pub fn element_count(self) -> u64 {
        u64::from(self.last) - u64::from(self.first) + 1
    }

    /// Exact ASCII length of the canonical dimension syntax.
    fn text_len(self) -> usize {
        digits(self.first)
            + if self.first == self.last {
                0
            } else {
                1 + digits(self.last)
            }
    }
}

impl From<u32> for Axis {
    fn from(index: u32) -> Self {
        Self {
            first: index,
            last: index,
        }
    }
}

impl TryFrom<RangeInclusive<u32>> for Axis {
    type Error = NumericRangeError;
    fn try_from(range: RangeInclusive<u32>) -> Result<Self, Self::Error> {
        let (first, last) = range.into_inner();
        if first > last {
            return Err(NumericRangeError::InvalidSyntax);
        }
        Ok(Self { first, last })
    }
}

impl fmt::Display for Axis {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.first)?;
        if self.first != self.last {
            write!(f, ":{}", self.last)?;
        }
        Ok(())
    }
}

impl FromStr for Axis {
    type Err = NumericRangeError;
    fn from_str(text: &str) -> Result<Self, Self::Err> {
        if let Some((first, last)) = text.split_once(':') {
            let first = integer(first)?;
            let last = integer(last)?;
            if first >= last {
                return Err(NumericRangeError::InvalidSyntax);
            }
            Self::try_from(first..=last)
        } else {
            integer(text).map(Self::from)
        }
    }
}

/// Keep the common empty and one-axis forms allocation-free.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
enum Axes {
    #[default]
    None,
    One(Axis),
    Many(Box<[Axis]>),
}

/// A flat, validated range. Array shape is checked when the range is applied.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct NumericRange {
    axes: Axes,
}

impl NumericRange {
    /// Parse under the actual original scope retained by the caller's result owner.
    /// Empty and one-axis values allocate nothing; many-axis storage is admitted as one batch.
    pub fn parse_scoped(
        text: &str,
        scope: &crate::admission::DecodeScope,
    ) -> Result<Self, NumericRangeError> {
        Self::parse_text(text, Some(scope))
    }

    fn parse_text(
        text: &str,
        scope: Option<&crate::admission::DecodeScope>,
    ) -> Result<Self, NumericRangeError> {
        if text.is_empty() {
            return Ok(Self::default());
        }
        if !text.contains(',') {
            return text.parse::<Axis>().map(Self::from);
        }
        let count = text.split(',').count();
        if let Some(scope) = scope {
            scope
                .reserve_array::<Axis>(count)
                .map_err(|error| NumericRangeError::Admission(error.status()))?;
        }
        let mut axes = Vec::new();
        axes.try_reserve_exact(count)
            .map_err(|_| NumericRangeError::Allocation)?;
        if axes.capacity() != count {
            return Err(NumericRangeError::Admission(StatusCode::BadInternalError));
        }
        for part in text.split(',') {
            axes.push(part.parse::<Axis>()?);
        }
        Ok(Self {
            axes: Axes::Many(axes.into_boxed_slice()),
        })
    }

    /// Whether the parameter does not restrict the value.
    pub fn is_none(&self) -> bool {
        matches!(self.axes, Axes::None)
    }

    /// Borrow all logical dimensions without rebuilding an index vector.
    pub fn axes(&self) -> &[Axis] {
        match &self.axes {
            Axes::None => &[],
            Axes::One(axis) => slice::from_ref(axis),
            Axes::Many(axes) => axes,
        }
    }

    /// Exact text length, with one comma between adjacent axes.
    pub(crate) fn text_len(&self) -> usize {
        self.axes()
            .iter()
            .map(|axis| axis.text_len())
            .sum::<usize>()
            + self.axes().len().saturating_sub(1)
    }
}

impl From<u32> for NumericRange {
    fn from(index: u32) -> Self {
        Self::from(Axis::from(index))
    }
}

impl From<Axis> for NumericRange {
    fn from(axis: Axis) -> Self {
        Self {
            axes: Axes::One(axis),
        }
    }
}

impl TryFrom<RangeInclusive<u32>> for NumericRange {
    type Error = NumericRangeError;
    fn try_from(range: RangeInclusive<u32>) -> Result<Self, Self::Error> {
        Axis::try_from(range).map(Self::from)
    }
}

impl From<Vec<Axis>> for NumericRange {
    fn from(axes: Vec<Axis>) -> Self {
        match axes.as_slice() {
            [] => Self::default(),
            [axis] => Self::from(*axis),
            _ => Self {
                axes: Axes::Many(axes.into_boxed_slice()),
            },
        }
    }
}

impl From<&[Axis]> for NumericRange {
    fn from(axes: &[Axis]) -> Self {
        match axes {
            [] => Self::default(),
            [axis] => Self::from(*axis),
            _ => Self {
                axes: Axes::Many(axes.into()),
            },
        }
    }
}

impl FromStr for NumericRange {
    type Err = NumericRangeError;
    fn from_str(text: &str) -> Result<Self, Self::Err> {
        Self::parse_text(text, None)
    }
}

impl fmt::Display for NumericRange {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for (index, axis) in self.axes().iter().enumerate() {
            if index != 0 {
                f.write_str(",")?;
            }
            axis.fmt(f)?;
        }
        Ok(())
    }
}

impl UaNullable for NumericRange {
    fn is_ua_null(&self) -> bool {
        self.is_none()
    }
}

impl From<&NumericRange> for UAString {
    fn from(value: &NumericRange) -> Self {
        if value.is_none() {
            Self::null()
        } else {
            Self::from(value.to_string())
        }
    }
}

impl TryFrom<UAString> for NumericRange {
    type Error = NumericRangeError;
    fn try_from(value: UAString) -> Result<Self, Self::Error> {
        value.as_ref().parse()
    }
}

impl SimpleBinaryEncodable for NumericRange {
    fn byte_len(&self) -> usize {
        4 + self.text_len()
    }

    fn encode<S: Write + ?Sized>(&self, stream: &mut S) -> EncodingResult<()> {
        if self.is_none() {
            return write_i32(stream, -1);
        }
        write_i32(
            stream,
            i32::try_from(self.text_len()).map_err(Error::encoding)?,
        )?;
        process_encode_io_result(write!(stream, "{self}"))
    }
}

impl SimpleBinaryDecodable for NumericRange {
    fn decode<S: Read + ?Sized>(stream: &mut S, options: &DecodingOptions) -> EncodingResult<Self> {
        if let Some(scope) = options.allocation {
            let temporary = scope.child()?;
            let value = <UAString as SimpleBinaryDecodable>::decode(
                stream,
                &options.with_scope(&temporary),
            )?;
            let value = temporary.finish(value);
            return Self::parse_scoped(value.as_ref().as_ref(), scope).map_err(Error::from);
        }
        let value = <UAString as SimpleBinaryDecodable>::decode(stream, options)?;
        Self::try_from(value).map_err(Error::from)
    }
}

#[cfg(feature = "json")]
impl crate::json::JsonEncodable for NumericRange {
    fn encode(
        &self,
        stream: &mut crate::json::JsonStreamWriter<&mut dyn Write>,
        _ctx: &crate::Context<'_>,
    ) -> EncodingResult<()> {
        if self.is_none() {
            stream.null_value()?;
        } else {
            stream.string_value(&self.to_string())?;
        }
        Ok(())
    }
}

#[cfg(feature = "json")]
impl crate::json::JsonDecodable for NumericRange {
    fn decode(
        stream: &mut crate::json::JsonStreamReader<&mut dyn Read>,
        ctx: &crate::Context<'_>,
    ) -> EncodingResult<Self> {
        if let Some(scope) = ctx.options().allocation {
            let temporary = scope.child()?;
            let value = <UAString as crate::json::JsonDecodable>::decode(
                stream,
                &ctx.with_decode_scope(&temporary),
            )?;
            let value = temporary.finish(value);
            return Self::parse_scoped(value.as_ref().as_ref(), scope).map_err(Error::from);
        }
        Self::try_from(<UAString as crate::json::JsonDecodable>::decode(
            stream, ctx,
        )?)
        .map_err(Error::from)
    }
}

#[cfg(feature = "xml")]
impl crate::xml::encoding::XmlType for NumericRange {
    const TAG: &'static str = "NumericRange";
}

#[cfg(feature = "xml")]
impl crate::xml::encoding::XmlEncodable for NumericRange {
    fn encode(
        &self,
        stream: &mut opcua_xml::encoding::writer::XmlStreamWriter<&mut dyn Write>,
        _ctx: &crate::Context<'_>,
    ) -> EncodingResult<()> {
        if !self.is_none() {
            stream.write_text(&self.to_string())?;
        }
        Ok(())
    }
}

#[cfg(feature = "xml")]
impl crate::xml::encoding::XmlDecodable for NumericRange {
    fn decode(
        stream: &mut opcua_xml::encoding::reader::XmlStreamReader<&mut dyn Read>,
        ctx: &crate::Context<'_>,
    ) -> EncodingResult<Self> {
        // The native XML lexical reader remains subject to the full N19 parser admission audit.
        let value = <UAString as crate::xml::encoding::XmlDecodable>::decode(stream, ctx)?;
        match ctx.options().allocation {
            Some(scope) => Self::parse_scoped(value.as_ref(), scope).map_err(Error::from),
            None => Self::try_from(value).map_err(Error::from),
        }
    }
}

/// Parse only decimal digits; signs, whitespace and numeric overflow are invalid.
fn integer(text: &str) -> Result<u32, NumericRangeError> {
    if text.is_empty() || !text.bytes().all(|byte| byte.is_ascii_digit()) {
        return Err(NumericRangeError::InvalidSyntax);
    }
    text.parse().map_err(|_| NumericRangeError::InvalidSyntax)
}

/// Decimal width of an unsigned coordinate.
fn digits(value: u32) -> usize {
    if value == 0 {
        1
    } else {
        value.ilog10() as usize + 1
    }
}

impl crate::admission::cloning::AdmittedClone for NumericRange {
    fn try_clone(&self, scope: &crate::admission::DecodeScope) -> EncodingResult<Self> {
        let axes = match &self.axes {
            Axes::None => Axes::None,
            Axes::One(axis) => Axes::One(*axis),
            Axes::Many(axes) => {
                scope.reserve_array::<Axis>(axes.len())?;
                let mut copy = Vec::new();
                copy.try_reserve_exact(axes.len()).map_err(|_| {
                    Error::new(
                        StatusCode::BadOutOfMemory,
                        "Cannot allocate admitted range axes",
                    )
                })?;
                if copy.capacity() != axes.len() {
                    return Err(Error::new(
                        StatusCode::BadInternalError,
                        "Range axis backing differs from admission",
                    ));
                }
                copy.extend_from_slice(axes);
                Axes::Many(copy.into_boxed_slice())
            }
        };
        Ok(Self { axes })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{BinaryDecodable, BinaryEncodable, ContextOwned, NodeId, ReadValueId};

    #[test]
    fn checked_ranges_normalize_and_encode_one_exact_string_prefix(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let context = ContextOwned::new_default(
            crate::namespaces::NamespaceMap::try_default().expect("test namespace root admission"),
            crate::DecodingOptions::default(),
        );
        for (source, expected) in [
            ("", ""),
            ("0", "0"),
            ("0000", "0"),
            ("0123456789", "123456789"),
            ("01234567890", "1234567890"),
            ("4294967295", "4294967295"),
            ("1:2", "1:2"),
            ("0:1,2,3,0:4,5,6,7,8,0:9", "0:1,2,3,0:4,5,6,7,8,0:9"),
            ("0,1,2,3,4,5,6,7,8,9,10", "0,1,2,3,4,5,6,7,8,9,10"),
        ] {
            let range: NumericRange = source.parse()?;
            assert_eq!(range.to_string(), expected);
            let mut wire = Vec::new();
            BinaryEncodable::encode(&range, &mut wire, &context.context())?;
            assert_eq!(wire.len(), 4 + expected.len());
            assert_eq!(
                wire.len(),
                BinaryEncodable::byte_len(&range, &context.context())
            );
            let decoded = <NumericRange as BinaryDecodable>::decode(
                &mut wire.as_slice(),
                &context.context(),
            )?;
            assert_eq!(decoded, range);
        }
        let range: NumericRange = "1:2,0:1".parse()?;
        let mut wire = Vec::new();
        BinaryEncodable::encode(&range, &mut wire, &context.context())?;
        assert_eq!(wire, [7, 0, 0, 0, b'1', b':', b'2', b',', b'0', b':', b'1']);
        assert!(NumericRange::try_from(RangeInclusive::new(4_u32, 3)).is_err());
        assert_eq!(NumericRange::try_from(4_u32..=4)?.to_string(), "4");
        Ok(())
    }

    #[test]
    fn range_syntax_rejects_reversed_equal_empty_signed_and_overflowing_axes() {
        for source in [
            " ",
            " 1",
            "1 ",
            ":",
            ":1",
            "1:1",
            "2:1",
            "0:1,2,3,4:4",
            "1:",
            "1:1:2",
            ",",
            ":,",
            ",:",
            ",1",
            "1,",
            "1,2,",
            "1,,2",
            "+1",
            "-1",
            "水",
            "4294967296",
            "0:4294967296",
            "4294967296:0",
        ] {
            assert!(source.parse::<NumericRange>().is_err(), "{source}");
        }
    }

    #[test]
    fn wire_parameter_preserves_invalid_syntax_until_service_validation(
    ) -> crate::EncodingResult<()> {
        let request = ReadValueId {
            node_id: NodeId::new(2, 42),
            index_range: "3:2".into(),
            ..Default::default()
        };
        let context = ContextOwned::new_default(
            crate::namespaces::NamespaceMap::try_default().expect("test namespace root admission"),
            crate::DecodingOptions::default(),
        );
        let mut wire = Vec::new();
        request.encode(&mut wire, &context.context())?;
        let decoded = ReadValueId::decode(&mut wire.as_slice(), &context.context())?;
        assert_eq!(decoded.index_range.as_ref(), "3:2");
        assert!(decoded
            .index_range
            .as_ref()
            .parse::<NumericRange>()
            .is_err());
        Ok(())
    }
}
