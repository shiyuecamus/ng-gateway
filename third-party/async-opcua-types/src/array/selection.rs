//! Checked row-major range selection shared by native array reads and writes.

use std::ops::Range;

use crate::{NumericRange, StatusCode, VariantScalarTypeId};

use super::Array;

/// Reads clip upper bounds; writes require the complete requested interval.
#[derive(Debug, Clone, Copy)]
pub(super) enum Access {
    Read,
    Write,
}

/// One validated axis and its mixed-radix cursor.
#[derive(Debug, Clone)]
struct Axis {
    start: usize,
    count: usize,
    stride: usize,
    position: usize,
}

/// A validated array selection, including an optional String/ByteString suffix.
#[derive(Debug)]
pub(super) struct Selection {
    pub(super) length: usize,
    pub(super) dimensions: Option<Vec<u32>>,
    pub(super) text_range: Option<(usize, usize)>,
    pub(super) blocks: Blocks,
}

impl Selection {
    /// Validate every axis before allocating or mutating selected element storage.
    pub(super) fn new(
        array: &Array,
        range: &NumericRange,
        access: Access,
    ) -> Result<Self, StatusCode> {
        let ranges = range.axes();
        if ranges.is_empty() {
            return Err(StatusCode::BadIndexRangeNoData);
        }
        let rank = array.dimensions().map_or(1, <[u32]>::len);
        let supports_text = matches!(
            array.values().value_type(),
            VariantScalarTypeId::String | VariantScalarTypeId::ByteString
        );
        let text_range = if ranges.len() == rank + 1 && supports_text {
            Some((ranges[rank].first() as usize, ranges[rank].last() as usize))
        } else if ranges.len() == rank {
            None
        } else {
            return Err(StatusCode::BadIndexRangeNoData);
        };
        if array.is_empty() {
            return Err(StatusCode::BadIndexRangeNoData);
        }

        let mut axes = Vec::new();
        axes.try_reserve_exact(rank)
            .map_err(|_| StatusCode::BadOutOfMemory)?;
        let mut stride = 1_usize;
        let mut length = 1_usize;
        for index in (0..rank).rev() {
            let extent = array
                .dimensions()
                .map_or(array.len(), |dimensions| dimensions[index] as usize);
            let first = ranges[index].first() as usize;
            let requested_last = ranges[index].last() as usize;
            if first >= extent || matches!(access, Access::Write) && requested_last >= extent {
                return Err(StatusCode::BadIndexRangeNoData);
            }
            let last = requested_last.min(extent - 1);
            let count = last - first + 1;
            length = length
                .checked_mul(count)
                .ok_or(StatusCode::BadIndexRangeNoData)?;
            axes.push(Axis {
                start: first,
                count,
                stride,
                position: 0,
            });
            stride = stride
                .checked_mul(extent)
                .ok_or(StatusCode::BadIndexRangeNoData)?;
        }
        if stride != array.len() {
            return Err(StatusCode::BadIndexRangeNoData);
        }
        axes.reverse();
        let dimensions = if array.dimensions().is_some() {
            let mut dimensions = Vec::new();
            dimensions
                .try_reserve_exact(rank)
                .map_err(|_| StatusCode::BadOutOfMemory)?;
            for axis in &axes {
                dimensions
                    .push(u32::try_from(axis.count).map_err(|_| StatusCode::BadIndexRangeNoData)?);
            }
            Some(dimensions)
        } else {
            None
        };

        let last = axes.pop().ok_or(StatusCode::BadIndexRangeNoData)?;
        let mut base = last.start;
        let mut block_length = last.count;
        // Fully selected trailing axes are one contiguous span, not one copy per element.
        while axes.last().is_some_and(|axis| axis.stride == block_length) {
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

/// Allocation-free iterator over contiguous, in-bounds row-major source spans.
#[derive(Debug, Clone)]
pub(super) struct Blocks {
    axes: Vec<Axis>,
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
        // Construction proves these offsets lie within the original array's exact shape.
        let start = self.axes.iter().fold(self.base, |offset, axis| {
            offset + (axis.start + axis.position) * axis.stride
        });
        self.remaining -= 1;
        for axis in self.axes.iter_mut().rev() {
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
    /// Materialize selected native elements without per-element Variant wrappers.
    pub(super) fn collect_values<T: Clone>(
        self,
        source: &[T],
        length: usize,
    ) -> Result<Vec<T>, StatusCode> {
        let mut values = Vec::new();
        values
            .try_reserve_exact(length)
            .map_err(|_| StatusCode::BadOutOfMemory)?;
        for span in self {
            let part = source.get(span).ok_or(StatusCode::BadIndexRangeNoData)?;
            values.extend_from_slice(part);
        }
        if values.len() != length {
            return Err(StatusCode::BadIndexRangeNoData);
        }
        Ok(values)
    }

    /// Copy a prevalidated exact replacement into its original row-major spans.
    pub(super) fn replace_values<T: Clone>(
        self,
        destination: &mut [T],
        source: &[T],
    ) -> Result<(), StatusCode> {
        let mut consumed = 0_usize;
        for span in self {
            let length = span.end - span.start;
            let input = source
                .get(consumed..consumed + length)
                .ok_or(StatusCode::BadIndexRangeDataMismatch)?;
            let output = destination
                .get_mut(span)
                .ok_or(StatusCode::BadIndexRangeNoData)?;
            output.clone_from_slice(input);
            consumed += length;
        }
        if consumed != source.len() {
            return Err(StatusCode::BadIndexRangeDataMismatch);
        }
        Ok(())
    }
}

impl Blocks {
    /// Move staged replacements into prevalidated spans without cloning their payloads.
    pub(super) fn replace_owned_values<T>(
        self,
        destination: &mut [T],
        source: Vec<T>,
    ) -> Result<(), StatusCode> {
        if self.remaining.checked_mul(self.block_length) != Some(source.len()) {
            return Err(StatusCode::BadIndexRangeDataMismatch);
        }
        let mut input = source.into_iter();
        for span in self {
            let output = destination
                .get_mut(span)
                .ok_or(StatusCode::BadIndexRangeNoData)?;
            for value in output {
                *value = input.next().ok_or(StatusCode::BadIndexRangeDataMismatch)?;
            }
        }
        Ok(())
    }
}
