//! Checked row-major selection owns every temporary cursor and result dimension allocation.

use super::Array;
use crate::{
    admission::{buffer::StagedVec, cloning::AdmittedClone, DecodeScope, Decoded},
    NumericRange, StatusCode, VariantScalarTypeId,
};
use std::ops::Range;

#[derive(Debug, Clone, Copy)]
pub(crate) enum Access {
    Read,
    Write,
}

#[derive(Debug)]
struct Axis {
    start: usize,
    count: usize,
    stride: usize,
    position: usize,
}

#[derive(Debug)]
pub(crate) struct Selection {
    pub(crate) length: usize,
    pub(crate) dimensions: Option<Decoded<Vec<u32>>>,
    pub(crate) text_range: Option<(usize, usize)>,
    pub(crate) blocks: Blocks,
}

/// Borrowed native shape shared by owned arrays and homogeneous event field slices.
pub(crate) struct Shape<'a> {
    pub(crate) length: usize,
    pub(crate) dimensions: Option<&'a [u32]>,
    pub(crate) kind: VariantScalarTypeId,
}
impl<'a> From<&'a Array> for Shape<'a> {
    fn from(array: &'a Array) -> Self {
        Self {
            length: array.len(),
            dimensions: array.dimensions(),
            kind: array.values().value_type(),
        }
    }
}

impl Selection {
    /// Cursor slots are admitted as one known batch before any axis factory.
    pub(crate) fn new(
        shape: Shape<'_>,
        range: &NumericRange,
        access: Access,
        scope: &DecodeScope,
    ) -> Result<Self, StatusCode> {
        let ranges = range.axes();
        if ranges.is_empty() || shape.length == 0 {
            return Err(StatusCode::BadIndexRangeNoData);
        }
        let rank = shape.dimensions.map_or(1, <[u32]>::len);
        let text_range = if ranges.len() == rank + 1
            && matches!(
                shape.kind,
                VariantScalarTypeId::String | VariantScalarTypeId::ByteString
            ) {
            Some((ranges[rank].first() as usize, ranges[rank].last() as usize))
        } else if ranges.len() == rank {
            None
        } else {
            return Err(StatusCode::BadIndexRangeNoData);
        };
        let mut axes = StagedVec::new(scope, rank).map_err(|error| error.status())?;
        axes.reserve(rank)?;
        let mut stride = 1usize;
        let mut length = 1usize;
        for index in (0..rank).rev() {
            let extent = shape
                .dimensions
                .map_or(shape.length, |dimensions| dimensions[index] as usize);
            let first = ranges[index].first() as usize;
            let last = ranges[index].last() as usize;
            if first >= extent || matches!(access, Access::Write) && last >= extent {
                return Err(StatusCode::BadIndexRangeNoData);
            }
            let count = last.min(extent - 1) - first + 1;
            length = length
                .checked_mul(count)
                .ok_or(StatusCode::BadIndexRangeNoData)?;
            axes.push_with(|| {
                Ok(Axis {
                    start: first,
                    count,
                    stride,
                    position: 0,
                })
            })
            .map_err(|error| error.status())?;
            stride = stride
                .checked_mul(extent)
                .ok_or(StatusCode::BadIndexRangeNoData)?;
        }
        if stride != shape.length {
            return Err(StatusCode::BadIndexRangeNoData);
        }
        axes.as_mut_slice().reverse();
        let dimensions = if shape.dimensions.is_some() {
            let mut dimensions = StagedVec::new(scope, rank).map_err(|error| error.status())?;
            dimensions.reserve(rank)?;
            for axis in axes.as_slice() {
                let count =
                    u32::try_from(axis.count).map_err(|_| StatusCode::BadIndexRangeNoData)?;
                dimensions
                    .push_with(|| Ok(count))
                    .map_err(|error| error.status())?;
            }
            Some(dimensions.finish().map_err(|error| error.status())?)
        } else {
            None
        };
        let last = axes.pop().ok_or(StatusCode::BadIndexRangeNoData)?;
        let mut base = last.start;
        let mut block_length = last.count;
        while axes
            .as_slice()
            .last()
            .is_some_and(|axis| axis.stride == block_length)
        {
            let axis = axes.pop().ok_or(StatusCode::BadIndexRangeNoData)?;
            base += axis.start * axis.stride;
            block_length *= axis.count;
        }
        Ok(Self {
            length,
            dimensions,
            text_range,
            blocks: Blocks {
                axes,
                base,
                block_length,
                remaining: length / block_length,
            },
        })
    }
}

/// Iteration never allocates; the actual cursor backing retains its original scratch lease.
#[derive(Debug)]
pub(crate) struct Blocks {
    axes: StagedVec<Axis>,
    base: usize,
    block_length: usize,
    remaining: usize,
}

impl Iterator for Blocks {
    type Item = Range<usize>;
    fn next(&mut self) -> Option<Self::Item> {
        if self.remaining == 0 {
            return None;
        }
        let start = self.axes.as_slice().iter().fold(self.base, |offset, axis| {
            offset + (axis.start + axis.position) * axis.stride
        });
        self.remaining -= 1;
        for axis in self.axes.as_mut_slice().iter_mut().rev() {
            axis.position += 1;
            if axis.position < axis.count {
                break;
            }
            axis.position = 0;
        }
        Some(start..start + self.block_length)
    }
    fn size_hint(&self) -> (usize, Option<usize>) {
        (self.remaining, Some(self.remaining))
    }
}
impl ExactSizeIterator for Blocks {}
impl std::iter::FusedIterator for Blocks {}

impl Blocks {
    /// Admit all result slots before copying any native element or variable backing.
    pub(crate) fn collect_values<T: AdmittedClone>(
        self,
        source: &[T],
        length: usize,
        scope: &DecodeScope,
    ) -> Result<Vec<T>, StatusCode> {
        self.collect_mapped(source, length, scope, |value, scope| {
            value.try_clone(scope).map_err(|error| error.status())
        })
    }

    /// Text suffixes are produced directly, without an unneeded whole-string temporary clone.
    pub(crate) fn collect_mapped<T, U>(
        self,
        source: &[T],
        length: usize,
        scope: &DecodeScope,
        mut map: impl FnMut(&T, &DecodeScope) -> Result<U, StatusCode>,
    ) -> Result<Vec<U>, StatusCode> {
        let mut values = StagedVec::new(scope, length).map_err(|error| error.status())?;
        values.reserve(length)?;
        for span in self {
            for value in source.get(span).ok_or(StatusCode::BadIndexRangeNoData)? {
                values
                    .push_with(|| {
                        map(value, scope).map_err(|status| {
                            crate::Error::new(status, "Cannot construct selected native element")
                        })
                    })
                    .map_err(|error| error.status())?;
            }
        }
        if values.as_slice().len() != length {
            return Err(StatusCode::BadIndexRangeNoData);
        }
        scope
            .adopt(values.finish().map_err(|error| error.status())?)
            .map_err(|error| error.status())
    }

    /// Construct one complete immutable replacement; the original is never mutated on failure.
    pub(crate) fn replaced_values<T: AdmittedClone>(
        self,
        source: &[T],
        patch: &[T],
        scope: &DecodeScope,
        mut replace: impl FnMut(&T, &T, &DecodeScope) -> Result<T, StatusCode>,
    ) -> Result<Vec<T>, StatusCode> {
        if self.remaining.checked_mul(self.block_length) != Some(patch.len()) {
            return Err(StatusCode::BadIndexRangeDataMismatch);
        }
        let mut spans = self;
        let mut selected = spans.next();
        let mut consumed = 0usize;
        let mut values = StagedVec::new(scope, source.len()).map_err(|error| error.status())?;
        values.reserve(source.len())?;
        for (index, original) in source.iter().enumerate() {
            if selected.as_ref().is_some_and(|span| index >= span.end) {
                selected = spans.next();
            }
            values
                .push_with(|| {
                    let copied = if selected.as_ref().is_some_and(|span| span.contains(&index)) {
                        let value = patch
                            .get(consumed)
                            .ok_or(StatusCode::BadIndexRangeDataMismatch)
                            .map_err(|status| {
                                crate::Error::new(status, "Native replacement cardinality mismatch")
                            })?;
                        consumed += 1;
                        replace(original, value, scope).map_err(|status| {
                            crate::Error::new(status, "Cannot construct native replacement")
                        })?
                    } else {
                        original.try_clone(scope)?
                    };
                    Ok(copied)
                })
                .map_err(|error| error.status())?;
        }
        if consumed != patch.len() || spans.next().is_some() {
            return Err(StatusCode::BadIndexRangeDataMismatch);
        }
        scope
            .adopt(values.finish().map_err(|error| error.status())?)
            .map_err(|error| error.status())
    }
}
