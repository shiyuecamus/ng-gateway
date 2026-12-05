//! Match a synchronous converted object to its original configured identity.

use crate::{
    factory::{DriverConfiguration, FactoryError},
    operation::{NativeObject, OperationOutcome},
    plugin_identity::resident::ResidentImage,
    wire,
};
use ng_gateway_domain::json_bound::value_bound_from_slice;
use ng_gateway_runtime::{
    admission::ByteBudget,
    allocation::{PreparedShared, Shared},
};
use ng_gateway_sdk::{
    ffi::abi::{
        NgByteSlice, NgDriverConversionReceiver, NgDriverConversionRequest,
        NgDriverConversionResult, NgDriverModelIdentity, NgFactoryHandle, NgNativeObject,
        NG_FACTORY_CONVERT_ACTION, NG_FACTORY_CONVERT_CONFIG, NG_FACTORY_CONVERT_DEVICE,
        NG_FACTORY_CONVERT_POINT, NG_OBJECT_DRIVER_ACTION, NG_OBJECT_DRIVER_CHANNEL,
        NG_OBJECT_DRIVER_DEVICE, NG_OBJECT_DRIVER_POINT, NG_STATUS_CONFIGURATION,
        NG_STATUS_INVALID_BUFFER, NG_STATUS_OK, NG_STATUS_PLUGIN_FAILURE, NG_STATUS_RESOURCE_LIMIT,
    },
    southward::model::Parameter,
};
use std::{
    ffi::c_void,
    io::ErrorKind as StdErrorKind,
    mem::size_of,
    panic::{catch_unwind, AssertUnwindSafe},
    ptr, slice, str,
    sync::Arc,
};

pub(crate) type Convert = unsafe extern "C" fn(
    NgFactoryHandle,
    NgDriverConversionRequest,
    NgDriverConversionReceiver,
) -> u32;

pub(crate) struct Converter<'a> {
    pub(crate) object: NgFactoryHandle,
    pub(crate) convert: Convert,
    pub(crate) release: unsafe extern "C" fn(NgNativeObject) -> u32,
    pub(crate) image: &'a Arc<ResidentImage>,
    pub(crate) original: &'a ByteBudget,
}

impl Converter<'_> {
    /// # Safety
    /// The factory and callbacks come from the retained verified image.
    pub(crate) unsafe fn execute(
        &self,
        model: DriverConfiguration<'_>,
    ) -> Result<OperationOutcome, FactoryError> {
        let original = self.original;
        let (opcode, kind, id, parent_id, count, bytes) = match model {
            DriverConfiguration::Channel(model) => (
                NG_FACTORY_CONVERT_CONFIG,
                NG_OBJECT_DRIVER_CHANNEL,
                model.id,
                model.driver_id,
                0,
                wire::json(original, model),
            ),
            DriverConfiguration::Device(model) => (
                NG_FACTORY_CONVERT_DEVICE,
                NG_OBJECT_DRIVER_DEVICE,
                model.id,
                model.channel_id,
                0,
                wire::json(original, model),
            ),
            DriverConfiguration::Point(model) => (
                NG_FACTORY_CONVERT_POINT,
                NG_OBJECT_DRIVER_POINT,
                model.id,
                model.device_id,
                0,
                wire::json(original, model),
            ),
            DriverConfiguration::Action(model) => (
                NG_FACTORY_CONVERT_ACTION,
                NG_OBJECT_DRIVER_ACTION,
                model.id,
                model.device_id,
                model.inputs.len(),
                wire::json(original, model),
            ),
        };
        let bytes = bytes.map_err(|error| match error.kind() {
            StdErrorKind::OutOfMemory => shortage(),
            _ => FactoryError::Io(error),
        })?;
        let scratch = bytes
            .len()
            .checked_mul(10)
            .and_then(|bytes| bytes.checked_add(4096))
            .ok_or_else(shortage)?;
        let measure = original.reserve(scratch).ok_or_else(shortage)?;
        let parsed = value_bound_from_slice(&bytes, 0).map_err(|_| FactoryError::InvalidOutput)?;
        drop(measure);
        // Include both raw and compiled parameter descriptors while conversion owns the input.
        let descriptors = if kind == NG_OBJECT_DRIVER_ACTION {
            count
                .max(4)
                .checked_next_power_of_two()
                .and_then(|capacity| capacity.checked_mul(size_of::<Parameter>()))
                .ok_or_else(shortage)?
        } else {
            0
        };
        let retained = parsed
            .retained
            .checked_add(bytes.len())
            .and_then(|value| value.checked_add(descriptors))
            .ok_or_else(shortage)?;
        let peak = parsed
            .peak
            .checked_add(scratch)
            .and_then(|value| value.checked_add(descriptors))
            .ok_or_else(shortage)?;
        let expected = NgDriverModelIdentity { id, parent_id };
        let storage =
            PreparedShared::<NativeObject>::try_new(original).map_err(FactoryError::Io)?;
        let mut reception = Reception {
            original,
            expected,
            kind,
            release: self.release,
            receipt: None,
        };
        // SAFETY: The verified original converter borrows this immutable input and exclusive receiver.
        let result = unsafe {
            (self.convert)(
                self.object,
                NgDriverConversionRequest {
                    opcode,
                    reserved: 0,
                    input: NgByteSlice {
                        data: bytes.as_ptr(),
                        len: bytes.len() as u64,
                    },
                    decoding_bytes: peak as u64,
                    retained_bytes: retained as u64,
                },
                NgDriverConversionReceiver {
                    context: ptr::from_mut(&mut reception).cast(),
                    accept: Some(accept),
                },
            )
        };
        if result != NG_STATUS_OK {
            return Err(FactoryError::Status(result));
        }
        let receipt = reception
            .receipt
            .take()
            .ok_or(FactoryError::InvalidOutput)?;
        let (object, identity) = if receipt.status == NG_STATUS_OK {
            // SAFETY: The synchronous success acknowledges the one exact verified transferred object.
            let object = unsafe {
                NativeObject::converted(receipt.object, self.release, Arc::clone(self.image))
            }?;
            let object = storage.initialize(object).map_err(FactoryError::Io)?;
            (Some(object), Some(expected))
        } else {
            (None, None)
        };
        Ok(OperationOutcome {
            status: receipt.status,
            detail: receipt.detail,
            detail_admission_failed: receipt.detail_admission_failed,
            object,
            confirmation: None,
            driver_identity: identity,
        })
    }
}

struct Receipt {
    status: u32,
    object: NgNativeObject,
    detail: Option<Shared<[u8]>>,
    detail_admission_failed: bool,
}

struct Reception<'a> {
    original: &'a ByteBudget,
    expected: NgDriverModelIdentity,
    kind: u32,
    release: unsafe extern "C" fn(NgNativeObject) -> u32,
    receipt: Option<Receipt>,
}

impl Drop for Reception<'_> {
    fn drop(&mut self) {
        let Some(receipt) = self
            .receipt
            .take()
            .filter(|receipt| receipt.status == NG_STATUS_OK)
        else {
            return;
        };
        // SAFETY: The synchronous receiver acknowledged this one exact object
        // from the retained image. No normal result took over its release.
        let status = unsafe { (self.release)(receipt.object) };
        if status != NG_STATUS_OK {
            tracing::error!(status, "unclaimed native conversion retirement was refused");
        }
    }
}

impl Reception<'_> {
    /// # Safety
    /// The original issuing converter lends the complete immutable result through acceptance.
    unsafe fn read(&self, value: &NgDriverConversionResult) -> Result<Receipt, u32> {
        if self.receipt.is_some() || value.reserved != 0 || value.object.reserved != 0 {
            return Err(NG_STATUS_INVALID_BUFFER);
        }
        if value.status == NG_STATUS_OK {
            if value.identity != self.expected
                || value.object.kind != self.kind
                || value.object.handle.is_null()
                || !value.diagnostic.is_absent()
            {
                return Err(NG_STATUS_INVALID_BUFFER);
            }
            return Ok(Receipt {
                status: NG_STATUS_OK,
                object: value.object,
                detail: None,
                detail_admission_failed: false,
            });
        }
        if !matches!(
            value.status,
            NG_STATUS_CONFIGURATION
                | NG_STATUS_INVALID_BUFFER
                | NG_STATUS_PLUGIN_FAILURE
                | NG_STATUS_RESOURCE_LIMIT
        ) || !value.object.is_absent()
            || value.identity
                != (NgDriverModelIdentity {
                    id: 0,
                    parent_id: 0,
                })
        {
            return Err(NG_STATUS_INVALID_BUFFER);
        }
        let (detail, detail_admission_failed) = if value.diagnostic.is_absent() {
            (None, false)
        } else {
            let len =
                usize::try_from(value.diagnostic.len).map_err(|_| NG_STATUS_INVALID_BUFFER)?;
            if len == 0
                || len > self.original.limit()
                || len > isize::MAX as usize
                || value.diagnostic.data.is_null()
            {
                return Err(NG_STATUS_INVALID_BUFFER);
            }
            // SAFETY: The exact original converter lends the complete bounded text through the visit.
            let text = unsafe { slice::from_raw_parts(value.diagnostic.data, len) };
            str::from_utf8(text).map_err(|_| NG_STATUS_INVALID_BUFFER)?;
            match Shared::try_from_slice(self.original, text) {
                Ok(detail) => (Some(detail), false),
                Err(_) => (None, true),
            }
        };
        Ok(Receipt {
            status: value.status,
            object: NgNativeObject::absent(),
            detail,
            detail_admission_failed,
        })
    }
}

unsafe extern "C" fn accept(context: *mut c_void, value: *const NgDriverConversionResult) -> u32 {
    if context.is_null()
        || !context.cast::<Reception<'_>>().is_aligned()
        || value.is_null()
        || !value.is_aligned()
    {
        return NG_STATUS_INVALID_BUFFER;
    }
    // SAFETY: The host owns the initialized stack reception exclusively during this call.
    let reception = unsafe { &mut *context.cast::<Reception<'_>>() };
    let receipt = catch_unwind(AssertUnwindSafe(|| {
        // SAFETY: The verified converter lends one result and its complete diagnostic.
        unsafe { reception.read(&*value) }
    }))
    .unwrap_or(Err(NG_STATUS_PLUGIN_FAILURE));
    match receipt {
        Ok(receipt) => {
            reception.receipt = Some(receipt);
            NG_STATUS_OK
        }
        Err(code) => code,
    }
}

fn shortage() -> FactoryError {
    FactoryError::Status(NG_STATUS_RESOURCE_LIMIT)
}
