// OPCUA for Rust
// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2017-2024 Adam Lock

//! Method argument metadata with one exact Part3,8.6 shape across every encoding.

use std::io::{Read, Write};

use crate::{
    BinaryDecodable, BinaryEncodable, Context, DataTypeId, EncodingResult, Error, LocalizedText,
    MessageInfo, NodeId, ObjectId, StatusCode, UAString, UaNullable,
};

mod dimensions;
#[cfg(feature = "json")]
mod json;
#[cfg(feature = "xml")]
mod xml;

use dimensions::DimensionBuffer;

/// OPC UA input or output argument metadata.
#[derive(Clone, Debug, Default)]
pub struct Argument {
    /// Argument name.
    pub name: UAString,
    /// Node ID of the argument data type.
    pub data_type: NodeId,
    /// Scalar/array constraint defined by Part3,8.6; values below -3 are invalid.
    pub value_rank: i32,
    /// Exact positive-rank extents; an explicit zero denotes an unknown maximum.
    /// Nonpositive ranks have no extents, with null and empty arrays equivalent.
    pub array_dimensions: Option<Vec<u32>>,
    /// Localized argument description.
    pub description: LocalizedText,
}

impl PartialEq for Argument {
    fn eq(&self, other: &Self) -> bool {
        self.name == other.name
            && self.data_type == other.data_type
            && self.value_rank == other.value_rank
            && self.array_dimensions.as_deref().unwrap_or_default()
                == other.array_dimensions.as_deref().unwrap_or_default()
            && self.description == other.description
    }
}

impl UaNullable for Argument {}

impl MessageInfo for Argument {
    fn type_id(&self) -> ObjectId {
        ObjectId::ArgumentEncodingDefaultBinary
    }
    fn json_type_id(&self) -> ObjectId {
        ObjectId::ArgumentEncodingDefaultJson
    }
    fn xml_type_id(&self) -> ObjectId {
        ObjectId::ArgumentEncodingDefaultXml
    }
    fn data_type_id(&self) -> DataTypeId {
        DataTypeId::Argument
    }
}

/// Phase-independent shape failures preserve the codec's error classification.
enum DimensionError {
    InvalidRank,
    CountMismatch,
    Limit,
}

/// The five schema fields share duplicate detection in both streaming text formats.
#[cfg(any(feature = "json", feature = "xml"))]
enum ArgumentField {
    Name = 1,
    DataType = 2,
    ValueRank = 4,
    ArrayDimensions = 8,
    Description = 16,
}

#[cfg(any(feature = "json", feature = "xml"))]
impl ArgumentField {
    /// Claim a known field once before its replacement decoder can allocate anything.
    fn claim(seen: &mut u8, name: &str) -> EncodingResult<Option<Self>> {
        let field = match name {
            "Name" => Self::Name,
            "DataType" => Self::DataType,
            "ValueRank" => Self::ValueRank,
            "ArrayDimensions" => Self::ArrayDimensions,
            "Description" => Self::Description,
            _ => return Ok(None),
        };
        let bit = match field {
            Self::Name => 1,
            Self::DataType => 2,
            Self::ValueRank => 4,
            Self::ArrayDimensions => 8,
            Self::Description => 16,
        };
        if *seen & bit != 0 {
            return Err(Error::decoding("Duplicate Argument field"));
        }
        *seen |= bit;
        Ok(Some(field))
    }
}
impl DimensionError {
    /// Attach encoding/decoding context without weakening resource-limit errors.
    fn into_error(self, malformed: StatusCode) -> Error {
        let (status, message) = match self {
            Self::InvalidRank => (malformed, "Argument ValueRank is below -3"),
            Self::CountMismatch => (malformed, "Argument dimensions do not match ValueRank"),
            Self::Limit => (
                StatusCode::BadEncodingLimitsExceeded,
                "Argument rank exceeds the original array limit",
            ),
        };
        Error::new(status, message)
    }
}

impl Argument {
    /// Validate rank before reading a wire count or allocating any dimension backing.
    fn expected_dimensions(rank: i32, limit: usize) -> Result<usize, DimensionError> {
        match rank {
            ..=-4 => Err(DimensionError::InvalidRank),
            -3..=0 => Ok(0),
            _ => {
                let rank = usize::try_from(rank).map_err(|_| DimensionError::Limit)?;
                if rank > limit {
                    return Err(DimensionError::Limit);
                }
                Ok(rank)
            }
        }
    }

    /// Every format applies the same exact positive-rank cardinality rule.
    fn validate_dimensions(rank: i32, count: usize, limit: usize) -> Result<(), DimensionError> {
        if Self::expected_dimensions(rank, limit)? != count {
            return Err(DimensionError::CountMismatch);
        }
        Ok(())
    }

    /// Borrowing an input for encoding never creates storage or changes its shape.
    fn validate(&self, ctx: &Context<'_>) -> Result<(), DimensionError> {
        Self::validate_dimensions(
            self.value_rank,
            self.array_dimensions.as_ref().map_or(0, Vec::len),
            ctx.options().max_array_length,
        )
    }

    /// Transfer dimensions only after the complete metadata shape is known to be valid.
    fn finish_dimensions(
        rank: i32,
        dimensions: Option<DimensionBuffer>,
        ctx: &Context<'_>,
    ) -> EncodingResult<Option<Vec<u32>>> {
        Self::validate_dimensions(
            rank,
            dimensions.as_ref().map_or(0, DimensionBuffer::len),
            ctx.options().max_array_length,
        )
        .map_err(|error| error.into_error(StatusCode::BadDecodingError))?;
        dimensions.map(|buffer| buffer.finish(ctx)).transpose()
    }
}

impl BinaryEncodable for Argument {
    fn byte_len(&self, ctx: &Context<'_>) -> usize {
        if self.validate(ctx).is_err() {
            return 0;
        }
        let Some(dimensions) = self
            .array_dimensions
            .as_ref()
            .map_or(0, Vec::len)
            .checked_mul(4)
            .and_then(|bytes| bytes.checked_add(4))
        else {
            return 0;
        };
        [
            self.name.byte_len(ctx),
            self.data_type.byte_len(ctx),
            4,
            dimensions,
            self.description.byte_len(ctx),
        ]
        .into_iter()
        .try_fold(0usize, usize::checked_add)
        .unwrap_or(0)
    }

    fn encode<S: Write + ?Sized>(&self, stream: &mut S, ctx: &Context<'_>) -> EncodingResult<()> {
        self.validate(ctx)
            .map_err(|error| error.into_error(StatusCode::BadEncodingError))?;
        self.name.encode(stream, ctx)?;
        self.data_type.encode(stream, ctx)?;
        self.value_rank.encode(stream, ctx)?;
        if self.value_rank > 0 {
            self.array_dimensions.encode(stream, ctx)?;
        } else {
            crate::write_i32(stream, -1)?;
        }
        self.description.encode(stream, ctx)
    }
}

impl BinaryDecodable for Argument {
    fn decode<S: Read + ?Sized>(stream: &mut S, ctx: &Context<'_>) -> EncodingResult<Self> {
        let name = UAString::decode(stream, ctx)?;
        let data_type = NodeId::decode(stream, ctx)?;
        let value_rank = i32::decode(stream, ctx)?;
        Self::expected_dimensions(value_rank, ctx.options().max_array_length)
            .map_err(|error| error.into_error(StatusCode::BadDecodingError))?;
        let count = i32::decode(stream, ctx)?;
        if count < -1 {
            return Err(Error::decoding("Invalid Argument dimension array count"));
        }
        let count = usize::try_from(count.max(0)).map_err(Error::decoding)?;
        Self::validate_dimensions(value_rank, count, ctx.options().max_array_length)
            .map_err(|error| error.into_error(StatusCode::BadDecodingError))?;
        let dimensions = if count == 0 {
            None
        } else {
            let mut dimensions = DimensionBuffer::new(ctx)?;
            dimensions.reserve_exact(count)?;
            for _ in 0..count {
                dimensions
                    .decode_push(ctx.options().max_array_length, || u32::decode(stream, ctx))?;
            }
            Some(dimensions)
        };
        let description = LocalizedText::decode(stream, ctx)?;
        Ok(Self {
            name,
            data_type,
            value_rank,
            array_dimensions: Self::finish_dimensions(value_rank, dimensions, ctx)?,
            description,
        })
    }
}

#[cfg(test)]
mod contracts;

impl crate::admission::cloning::AdmittedClone for Argument {
    fn try_clone(&self, scope: &crate::admission::DecodeScope) -> crate::EncodingResult<Self> {
        Ok(Self {
            name: crate::admission::cloning::AdmittedClone::try_clone(&self.name, scope)?,
            data_type: crate::admission::cloning::AdmittedClone::try_clone(&self.data_type, scope)?,
            value_rank: crate::admission::cloning::AdmittedClone::try_clone(
                &self.value_rank,
                scope,
            )?,
            array_dimensions: crate::admission::cloning::AdmittedClone::try_clone(
                &self.array_dimensions,
                scope,
            )?,
            description: crate::admission::cloning::AdmittedClone::try_clone(
                &self.description,
                scope,
            )?,
        })
    }
}
