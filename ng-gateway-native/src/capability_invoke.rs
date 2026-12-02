//! Keep a native response owned by its issuing image through the last host byte alias.

use crate::{factory::FactoryError, operation::NativeObject};
use bytes::Bytes;
use ng_gateway_runtime::allocation::Shared;
use ng_gateway_sdk::ffi::abi::{
    NgByteSlice, NgCapabilityInvokeRequest, NgNativeObject, NgOperationHandle,
    NG_OBJECT_CAPABILITY_REPLY, NG_STATUS_OK,
};
use std::{ptr::NonNull, slice};

#[derive(Clone, Copy)]
pub(crate) struct CapabilityCallbacks {
    pub(crate) invoke: unsafe extern "C" fn(
        NgNativeObject,
        NgCapabilityInvokeRequest,
        *mut NgOperationHandle,
    ) -> u32,
    pub(crate) body: unsafe extern "C" fn(NgNativeObject, *mut NgByteSlice) -> u32,
}

struct ForeignBody {
    data: NonNull<u8>,
    length: usize,
    _owner: Shared<NativeObject>,
}

// SAFETY: The issued native object retains immutable bytes; only the last holder releases it.
unsafe impl Send for ForeignBody {}
// SAFETY: The exact original native reply allows concurrent immutable reads.
unsafe impl Sync for ForeignBody {}

impl AsRef<[u8]> for ForeignBody {
    fn as_ref(&self) -> &[u8] {
        // SAFETY: The exact original object retains this extent until this wrapper retires.
        unsafe { slice::from_raw_parts(self.data.as_ptr(), self.length) }
    }
}

impl CapabilityCallbacks {
    /// # Safety
    /// The verified reader and the exact reply object come from the same issuing image.
    pub(crate) unsafe fn retain_body(
        self,
        reply: Shared<NativeObject>,
        maximum: usize,
    ) -> Result<Bytes, FactoryError> {
        if reply.kind() != NG_OBJECT_CAPABILITY_REPLY {
            return Err(FactoryError::InvalidOutput);
        }
        let mut raw = NgByteSlice::absent();
        // SAFETY: The same issuing image holds the original reply and exclusive output.
        let status = unsafe { (self.body)(reply.borrow(), &mut raw) };
        if status != NG_STATUS_OK {
            return Err(FactoryError::Status(status));
        }
        let length = usize::try_from(raw.len).map_err(|_| FactoryError::InvalidOutput)?;
        if length == 0 || length > maximum || length > isize::MAX as usize {
            return Err(FactoryError::InvalidOutput);
        }
        let data = NonNull::new(raw.data.cast_mut()).ok_or(FactoryError::InvalidOutput)?;
        Ok(Bytes::from_owner(ForeignBody {
            data,
            length,
            _owner: reply,
        }))
    }
}
