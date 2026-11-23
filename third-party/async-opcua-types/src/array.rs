//! Native homogeneous array ownership and checked multidimensional shape.

pub(crate) mod selection;
pub mod values;

use self::{
    selection::{Access, Selection},
    values::Values,
};
use crate::EncodingMask;
use thiserror::Error;

/// An array owns typed elements and its optional validated matrix dimensions.
#[derive(Debug, Clone, PartialEq)]
pub struct Array {
    values: Values,
    dimensions: Option<Vec<u32>>,
}

/// Invalid native array input, independently of its eventual encoding.
#[derive(Debug, Error, PartialEq, Eq)]
pub enum ArrayError {
    /// The supplied elements disagree with the requested native scalar kind.
    #[error("Array elements disagree with the requested native scalar type")]
    ContentMismatch,
    /// A semantic matrix has at least two Int32-sized dimensions and an exact element count.
    #[error("Array matrix dimensions do not match its element count")]
    InvalidDimensions,
}

impl From<Values> for Array {
    fn from(values: Values) -> Self {
        Self {
            values,
            dimensions: None,
        }
    }
}

impl<T> From<Vec<T>> for Array
where
    Values: From<Vec<T>>,
{
    fn from(values: Vec<T>) -> Self {
        Self::from(Values::from(values))
    }
}

impl TryFrom<(Values, Vec<u32>)> for Array {
    type Error = ArrayError;
    fn try_from((values, dimensions): (Values, Vec<u32>)) -> Result<Self, Self::Error> {
        if dimensions.len() < 2
            || dimensions
                .iter()
                .any(|dimension| i32::try_from(*dimension).is_err())
        {
            return Err(ArrayError::InvalidDimensions);
        }
        let length = if dimensions.contains(&0) {
            Some(0)
        } else {
            dimensions.iter().try_fold(1_usize, |length, dimension| {
                length.checked_mul(*dimension as usize)
            })
        };
        if length != Some(values.len()) {
            return Err(ArrayError::InvalidDimensions);
        }
        Ok(Self {
            values,
            dimensions: Some(dimensions),
        })
    }
}

impl Array {
    /// Borrow the actual typed element owner.
    pub fn values(&self) -> &Values {
        &self.values
    }
    /// Move elements out after deliberately discarding matrix indexing.
    pub fn into_values(self) -> Values {
        self.values
    }
    /// Validated semantic dimensions; individual encodings decide whether an empty shape is emitted.
    pub fn dimensions(&self) -> Option<&[u32]> {
        self.dimensions.as_deref()
    }
    /// Move the complete native values and shape without copying.
    pub fn into_parts(self) -> (Values, Option<Vec<u32>>) {
        (self.values, self.dimensions)
    }
    /// Number of logical elements.
    pub fn len(&self) -> usize {
        self.values.len()
    }
    /// Whether no logical elements are present.
    pub fn is_empty(&self) -> bool {
        self.values.is_empty()
    }
    /// The encoding mask is derived from actual storage and checked shape.
    pub fn encoding_mask(&self) -> u8 {
        self.values.value_type().encoding_mask()
            | EncodingMask::ARRAY_VALUES_BIT
            | if self.dimensions.is_some() && !self.is_empty() {
                EncodingMask::ARRAY_DIMENSIONS_BIT
            } else {
                0
            }
    }
}

impl TryFrom<(Values, Option<Vec<u32>>)> for Array {
    type Error = ArrayError;
    fn try_from((values, dimensions): (Values, Option<Vec<u32>>)) -> Result<Self, Self::Error> {
        match dimensions {
            Some(dimensions) => Self::try_from((values, dimensions)),
            None => Ok(Self::from(values)),
        }
    }
}

impl Array {
    /// Construct the selected native shape while temporary cursor owners retire separately.
    pub(crate) fn read_range(
        &self,
        range: &crate::NumericRange,
        scope: &crate::admission::DecodeScope,
    ) -> Result<Self, crate::StatusCode> {
        let Selection {
            length,
            dimensions,
            text_range,
            blocks,
        } = Selection::new(self.into(), range, Access::Read, scope)?;
        let values = self.values.select(blocks, length, text_range, scope)?;
        let dimensions = dimensions
            .map(|value| scope.adopt(value).map_err(|error| error.status()))
            .transpose()?;
        Self::try_from((values, dimensions)).map_err(|_| crate::StatusCode::BadIndexRangeNoData)
    }

    /// Validate exact replacement cardinality and create one complete immutable result.
    pub(crate) fn with_range(
        &self,
        range: &crate::NumericRange,
        other: &Self,
        scope: &crate::admission::DecodeScope,
    ) -> Result<Self, crate::StatusCode> {
        if self.values.value_type() != other.values.value_type() {
            return Err(crate::StatusCode::BadTypeMismatch);
        }
        let Selection {
            length,
            dimensions,
            text_range,
            blocks,
        } = Selection::new(self.into(), range, Access::Write, scope)?;
        if other.len() != length
            || other.dimensions() != dimensions.as_ref().map(|value| value.as_ref().as_slice())
        {
            return Err(crate::StatusCode::BadIndexRangeDataMismatch);
        }
        // Selected-shape metadata is temporary; the result retains the complete original shape.
        drop(dimensions);
        let values = self
            .values
            .with_selection(&other.values, blocks, text_range, scope)?;
        let dimensions =
            crate::admission::cloning::AdmittedClone::try_clone(&self.dimensions, scope)
                .map_err(|error| error.status())?;
        Self::try_from((values, dimensions)).map_err(|_| crate::StatusCode::BadIndexRangeNoData)
    }
}

impl From<crate::ByteString> for Array {
    fn from(bytes: crate::ByteString) -> Self {
        Self::from(Values::Byte(bytes.value.unwrap_or_default()))
    }
}

impl crate::admission::cloning::AdmittedClone for Array {
    fn try_clone(&self, scope: &crate::admission::DecodeScope) -> crate::EncodingResult<Self> {
        Ok(Self {
            values: crate::admission::cloning::AdmittedClone::try_clone(&self.values, scope)?,
            dimensions: crate::admission::cloning::AdmittedClone::try_clone(
                &self.dimensions,
                scope,
            )?,
        })
    }
}
