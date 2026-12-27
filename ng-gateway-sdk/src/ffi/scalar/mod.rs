//! Exact typed C values with byte-admitted receiving storage.

use super::abi::{NgByteSlice, NgScalarValue, NG_STATUS_INVALID_BUFFER, NG_STATUS_RESOURCE_LIMIT};
use crate::{
    admission::{ByteBudget, ByteLease},
    allocation::BackingOwner,
};
use ng_gateway_models::value::{binary::BinaryValue, data_type::DataType, NGValue};
use std::{alloc::Layout, slice, str, sync::Arc};

#[cfg(test)]
#[path = "../../../tests/unit/ffi/native_scalar.rs"]
mod tests;

impl NgScalarValue {
    /// The only legal unused scalar slot for a typed Method argument.
    pub fn absent() -> Self {
        Self {
            data_type: -1,
            reserved: [0; 6],
            inline_bytes: [0; 16],
            dynamic: NgByteSlice::absent(),
        }
    }

    /// Reject dual representations and any hidden bytes in a non-scalar argument.
    pub(crate) fn is_absent(&self) -> bool {
        self.data_type == -1
            && self.reserved == [0; 6]
            && self.inline_bytes == [0; 16]
            && self.dynamic.is_absent()
    }

    /// Lend a value through a synchronous native call. Any dynamic backing
    /// retains its original owner for as long as that call can read it.
    pub fn borrow(value: &NGValue) -> Self {
        let mut raw = Self {
            data_type: value.data_type() as i16,
            reserved: [0; 6],
            inline_bytes: [0; 16],
            dynamic: NgByteSlice::absent(),
        };
        match value {
            NGValue::Boolean(value) => raw.inline_bytes[0] = u8::from(*value),
            NGValue::Int8(value) => raw.set(value.to_le_bytes()),
            NGValue::UInt8(value) => raw.set(value.to_le_bytes()),
            NGValue::Int16(value) => raw.set(value.to_le_bytes()),
            NGValue::UInt16(value) => raw.set(value.to_le_bytes()),
            NGValue::Int32(value) => raw.set(value.to_le_bytes()),
            NGValue::UInt32(value) => raw.set(value.to_le_bytes()),
            NGValue::Int64(value) | NGValue::Timestamp(value) => raw.set(value.to_le_bytes()),
            NGValue::UInt64(value) => raw.set(value.to_le_bytes()),
            NGValue::Int128(value) => raw.set(value.to_le_bytes()),
            NGValue::Float32(value) => raw.set(value.to_le_bytes()),
            NGValue::Float64(value) => raw.set(value.to_le_bytes()),
            NGValue::String(value) => raw.borrow_bytes(value.as_bytes()),
            NGValue::Binary(value) => raw.borrow_bytes(value),
        }
        raw
    }

    fn set<const N: usize>(&mut self, value: [u8; N]) {
        self.inline_bytes[..N].copy_from_slice(&value);
    }

    fn borrow_bytes(&mut self, bytes: &[u8]) {
        self.dynamic = NgByteSlice {
            data: bytes.as_ptr(),
            len: bytes.len() as u64,
        };
    }

    /// Copy the value into its receiving domain and retain the actual dynamic backing.
    ///
    /// # Safety
    /// The source keeps the complete dynamic field live and immutable for this call.
    pub unsafe fn receive(
        &self,
        original: &ByteBudget,
    ) -> Result<BackingOwner<NGValue, ByteLease>, u32> {
        let mut storage = ByteLease::new(original.clone());
        // SAFETY: The original caller lends the complete dynamic field through this call.
        let value = unsafe { self.receive_into(&mut storage) }?;
        Ok(BackingOwner::new(value, storage))
    }

    /// Receive one scalar while charging the caller's retained collection or command owner.
    ///
    /// # Safety
    /// The source keeps the complete dynamic field live and immutable for this call.
    pub unsafe fn receive_into(&self, storage: &mut ByteLease) -> Result<NGValue, u32> {
        let limit = storage.budget().limit();
        // SAFETY: The original borrower keeps the scalar's native source live for the copy.
        unsafe { self.copy_with(limit, &mut |bytes| storage.grow(bytes)) }
    }

    /// Copy the scalar using the actual caller's unpublished receiving charge.
    ///
    /// # Safety
    /// The source keeps the complete dynamic field live and immutable during the copy.
    pub(super) unsafe fn copy_with(
        &self,
        limit: usize,
        reserve: &mut impl FnMut(usize) -> bool,
    ) -> Result<NGValue, u32> {
        if self.reserved != [0; 6] {
            return Err(NG_STATUS_INVALID_BUFFER);
        }
        let kind = DataType::try_from(self.data_type).map_err(|_| NG_STATUS_INVALID_BUFFER)?;
        Ok(match kind {
            DataType::Boolean => match self.inline::<1>()? {
                [0] => NGValue::Boolean(false),
                [1] => NGValue::Boolean(true),
                _ => return Err(NG_STATUS_INVALID_BUFFER),
            },
            DataType::Int8 => NGValue::Int8(i8::from_le_bytes(self.inline()?)),
            DataType::UInt8 => NGValue::UInt8(u8::from_le_bytes(self.inline()?)),
            DataType::Int16 => NGValue::Int16(i16::from_le_bytes(self.inline()?)),
            DataType::UInt16 => NGValue::UInt16(u16::from_le_bytes(self.inline()?)),
            DataType::Int32 => NGValue::Int32(i32::from_le_bytes(self.inline()?)),
            DataType::UInt32 => NGValue::UInt32(u32::from_le_bytes(self.inline()?)),
            DataType::Int64 => NGValue::Int64(i64::from_le_bytes(self.inline()?)),
            DataType::UInt64 => NGValue::UInt64(u64::from_le_bytes(self.inline()?)),
            DataType::Int128 => NGValue::Int128(i128::from_le_bytes(self.inline()?)),
            DataType::Float32 => NGValue::Float32(f32::from_le_bytes(self.inline()?)),
            DataType::Float64 => NGValue::Float64(f64::from_le_bytes(self.inline()?)),
            DataType::Timestamp => NGValue::Timestamp(i64::from_le_bytes(self.inline()?)),
            DataType::String | DataType::Binary => {
                // SAFETY: This call holds the complete source byte range.
                let data = unsafe { self.dynamic_bytes(limit) }?;
                if kind == DataType::String {
                    let text = str::from_utf8(data).map_err(|_| NG_STATUS_INVALID_BUFFER)?;
                    let layout = Layout::new::<[usize; 2]>()
                        .extend(
                            Layout::array::<u8>(text.len())
                                .map_err(|_| NG_STATUS_RESOURCE_LIMIT)?,
                        )
                        .map_err(|_| NG_STATUS_RESOURCE_LIMIT)?
                        .0
                        .pad_to_align();
                    if !reserve(layout.size()) {
                        return Err(NG_STATUS_RESOURCE_LIMIT);
                    }
                    NGValue::String(Arc::from(text))
                } else {
                    let length = BinaryValue::heap_bytes_for_len(data.len())
                        .ok_or(NG_STATUS_RESOURCE_LIMIT)?;
                    if !reserve(length) {
                        return Err(NG_STATUS_RESOURCE_LIMIT);
                    }
                    NGValue::Binary(BinaryValue::from(data))
                }
            }
        })
    }

    fn inline<const N: usize>(&self) -> Result<[u8; N], u32> {
        if !self.dynamic.is_absent() || self.inline_bytes[N..].iter().any(|byte| *byte != 0) {
            return Err(NG_STATUS_INVALID_BUFFER);
        }
        self.inline_bytes[..N]
            .try_into()
            .map_err(|_| NG_STATUS_INVALID_BUFFER)
    }

    /// # Safety
    /// The caller holds the complete borrowed byte range immutable through the copy.
    unsafe fn dynamic_bytes(&self, limit: usize) -> Result<&[u8], u32> {
        let length = usize::try_from(self.dynamic.len).map_err(|_| NG_STATUS_INVALID_BUFFER)?;
        if self.dynamic.data.is_null()
            || length > isize::MAX as usize
            || self.inline_bytes != [0; 16]
        {
            return Err(NG_STATUS_INVALID_BUFFER);
        }
        if length > limit {
            return Err(NG_STATUS_RESOURCE_LIMIT);
        }
        // SAFETY: The synchronous source keeps this complete field readable.
        Ok(unsafe { slice::from_raw_parts(self.dynamic.data, length) })
    }
}
