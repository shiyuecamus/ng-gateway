//! Schema-indexed temporary fields admit their backing before any value decoder runs.

use super::type_tree::StructTypeInfo;
use crate::{admission::buffer::StagedVec, Context, EncodingResult, Error, StatusCode, Variant};

/// Temporary slots keep their own original-domain capacity through final projection.
pub(super) struct DecodedFields {
    /// Slot backing retires before its own lease, independently of retained field payloads.
    slots: StagedVec<Option<Variant>>,
}

impl DecodedFields {
    /// Admit both the temporary slots and the eventual retained Vec before reading fields.
    pub(super) fn new(context: &Context<'_>, count: usize) -> EncodingResult<Self> {
        let scope = context.options().allocation.ok_or_else(|| {
            Error::new(
                StatusCode::BadEncodingLimitsExceeded,
                "Dynamic fields require original admission",
            )
        })?;
        scope.reserve_array::<Variant>(count)?;
        let mut slots = StagedVec::new(scope, count)?;
        slots.fill_with(count, || Ok(None))?;
        Ok(Self { slots })
    }

    /// Reject a duplicate before invoking a field decoder or retaining another payload.
    pub(super) fn read(
        &mut self,
        index: usize,
        decode: impl FnOnce() -> EncodingResult<Variant>,
    ) -> EncodingResult<()> {
        let slot = self.slots.as_mut_slice().get_mut(index).ok_or_else(|| {
            Error::new(
                StatusCode::BadInternalError,
                "Dynamic field index differs from its schema",
            )
        })?;
        if slot.is_some() {
            return Err(Error::decoding("Duplicate dynamic structure field"));
        }
        *slot = Some(decode()?);
        Ok(())
    }

    /// Transfer values in schema order; the temporary slot allocation retires on return.
    pub(super) fn finish(mut self, schema: &StructTypeInfo) -> EncodingResult<Vec<Variant>> {
        let count = self.slots.as_slice().len();
        if count != schema.fields.len() {
            return Err(Error::new(
                StatusCode::BadInternalError,
                "Dynamic field schema changed during decoding",
            ));
        }
        let mut data = Vec::new();
        data.try_reserve_exact(count).map_err(|_| {
            Error::new(
                StatusCode::BadOutOfMemory,
                "Cannot allocate admitted dynamic fields",
            )
        })?;
        if data.capacity() != count {
            return Err(Error::new(
                StatusCode::BadInternalError,
                "Dynamic field backing differs from admission",
            ));
        }
        for (field, slot) in schema.fields.iter().zip(self.slots.as_mut_slice()) {
            match slot.take() {
                Some(value) => data.push(value),
                None if field.is_optional => data.push(Variant::Empty),
                None => return Err(Error::decoding("Missing required dynamic structure field")),
            }
        }
        Ok(data)
    }
}
