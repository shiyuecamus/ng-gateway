//! The pure model converter runs synchronously under the caller's validation ownership.

use super::{
    abi::{
        NgByteSlice, NgDriverConversionReceiver, NgDriverConversionRequest,
        NgDriverConversionResult, NgDriverModelIdentity, NgFactoryHandle, NgNativeObject,
        NG_FACTORY_CONVERT_ACTION, NG_FACTORY_CONVERT_CONFIG, NG_FACTORY_CONVERT_DEVICE,
        NG_FACTORY_CONVERT_POINT, NG_STATUS_CONFIGURATION, NG_STATUS_INVALID_BUFFER, NG_STATUS_OK,
        NG_STATUS_PLUGIN_FAILURE, NG_STATUS_RESOURCE_LIMIT,
    },
    factory::Factory,
    object::{self, DriverModel, DriverModelOwner, OfferedObject},
    owned,
};
use crate::{
    admission::{ByteBudget, ByteLease, DataLease},
    allocation::{Buffer, Shared},
    error::{DriverError, DriverResult},
    ffi::owned::Prepared,
    southward::DriverFactory,
    supervision::converter::{Converted, SouthwardModelConverter},
};
use serde_json::Error as JsonError;

use serde::de::DeserializeOwned;
use std::{
    fmt::Display,
    panic::{catch_unwind, AssertUnwindSafe},
    slice,
};

/// Convert one already charged model without IO or scheduler admission.
///
/// # Safety
/// The host retains this issuing factory, complete input extent and exclusive receiver.
pub unsafe extern "C" fn convert(
    handle: NgFactoryHandle,
    request: NgDriverConversionRequest,
    receiver: NgDriverConversionReceiver,
) -> u32 {
    let Some(accept) = receiver.accept else {
        return NG_STATUS_INVALID_BUFFER;
    };
    let (Ok(length), Ok(decoding), Ok(retained)) = (
        usize::try_from(request.input.len),
        usize::try_from(request.decoding_bytes),
        usize::try_from(request.retained_bytes),
    ) else {
        return NG_STATUS_RESOURCE_LIMIT;
    };
    if request.reserved != 0
        || length == 0
        || length > isize::MAX as usize
        || request.input.data.is_null()
        || decoding < length
        || retained < length
    {
        return NG_STATUS_INVALID_BUFFER;
    }
    // SAFETY: This callback is verified in the exact image issuing the borrowed factory.
    let Some(factory) = (unsafe { owned::borrow::<Factory<Shared<dyn DriverFactory>>>(handle) })
    else {
        return NG_STATUS_INVALID_BUFFER;
    };
    catch_unwind(AssertUnwindSafe(|| {
        let original = &factory.model_budget;
        let Some(scratch) = original.reserve(decoding) else {
            return NG_STATUS_RESOURCE_LIMIT;
        };
        let Some(credit) = original.reserve(retained) else {
            return NG_STATUS_RESOURCE_LIMIT;
        };
        // SAFETY: The original host lends these complete immutable bytes during conversion.
        let input = unsafe { slice::from_raw_parts(request.input.data, length) };
        let result = match request.opcode {
            NG_FACTORY_CONVERT_CONFIG => parse(input, |model| {
                factory
                    .value
                    .convert_runtime_channel(model)
                    .map(DriverModel::Channel)
            }),
            NG_FACTORY_CONVERT_DEVICE => parse(input, |model| {
                factory
                    .value
                    .convert_runtime_device(model)
                    .map(DriverModel::Device)
            }),
            NG_FACTORY_CONVERT_POINT => parse(input, |model| {
                factory
                    .value
                    .convert_runtime_point(model)
                    .map(DriverModel::Point)
            }),
            NG_FACTORY_CONVERT_ACTION => parse(input, |model| {
                factory
                    .value
                    .convert_runtime_action(model)
                    .map(DriverModel::Action)
            }),
            _ => return NG_STATUS_INVALID_BUFFER,
        };
        let (identity, object, diagnostic, status) = match result {
            Ok(model) => {
                let identity = model.identity();
                let Some(model) = DriverModelOwner::new(model, credit) else {
                    return NG_STATUS_RESOURCE_LIMIT;
                };
                let Ok(storage) = Prepared::new(original) else {
                    return NG_STATUS_RESOURCE_LIMIT;
                };
                (
                    identity,
                    Some(OfferedObject::driver(storage, model)),
                    None,
                    NG_STATUS_OK,
                )
            }
            Err(error) => {
                drop(credit);
                let (status, reason) = error.diagnostic();
                let diagnostic = match reason {
                    Some(reason) => {
                        let Some(bytes) = Diagnostic::new(original, reason) else {
                            return NG_STATUS_RESOURCE_LIMIT;
                        };
                        Some(bytes)
                    }
                    None => None,
                };
                (
                    NgDriverModelIdentity {
                        id: 0,
                        parent_id: 0,
                    },
                    None,
                    diagnostic,
                    status,
                )
            }
        };
        drop(scratch);
        let response = NgDriverConversionResult {
            status,
            reserved: 0,
            identity,
            object: object
                .as_ref()
                .map_or_else(NgNativeObject::absent, OfferedObject::offer),
            diagnostic: diagnostic
                .as_ref()
                .map_or_else(NgByteSlice::absent, |value| NgByteSlice {
                    data: value.text.as_ptr(),
                    len: value.text.len() as u64,
                }),
        };
        // SAFETY: The exact original host owns the receiver. The offer stays pinned through the key and view checks.
        let accepted = unsafe { accept(receiver.context, &response) };
        if accepted == NG_STATUS_OK {
            if let Some(object) = object {
                object.accepted();
            }
        }
        accepted
    }))
    .unwrap_or(NG_STATUS_PLUGIN_FAILURE)
}

fn parse<T: DeserializeOwned>(
    input: &[u8],
    convert: impl FnOnce(T) -> DriverResult<DriverModel>,
) -> Result<DriverModel, ConversionError> {
    let decoded = serde_json::from_slice(input).map_err(ConversionError::Decode)?;
    convert(decoded).map_err(ConversionError::Driver)
}

enum ConversionError {
    Decode(JsonError),
    Driver(DriverError),
}

impl ConversionError {
    fn diagnostic(&self) -> (u32, Option<&dyn Display>) {
        match self {
            Self::Decode(error) => (NG_STATUS_INVALID_BUFFER, Some(error)),
            Self::Driver(DriverError::DataAdmission | DriverError::ResourceExhausted { .. }) => {
                (NG_STATUS_RESOURCE_LIMIT, None)
            }
            Self::Driver(
                DriverError::ConfigurationError(reason) | DriverError::ValidationError(reason),
            ) => (NG_STATUS_CONFIGURATION, Some(reason)),
            Self::Driver(error) => (NG_STATUS_PLUGIN_FAILURE, Some(error)),
        }
    }
}

struct Diagnostic {
    text: String,
    _credit: DataLease,
}

impl Diagnostic {
    fn new(original: &ByteBudget, value: &dyn Display) -> Option<Self> {
        let credit = DataLease::from(ByteLease::new(original.clone()));
        let text = credit.format(format_args!("{value}")).ok()?;
        Some(Self {
            text,
            _credit: credit,
        })
    }
}

/// Validate an entire projection without re-decoding any business objects.
///
/// # Safety
/// The caller retains the factory and each model in its original image. The
/// table is contiguous, initialized and immutable until this call returns.
pub unsafe extern "C" fn validate<C: SouthwardModelConverter>(
    handle: NgFactoryHandle,
    models: *const NgNativeObject,
    count: u64,
) -> u32 {
    let (Some(check), Ok(count)) = (C::CHECK_BINDINGS, usize::try_from(count)) else {
        return NG_STATUS_INVALID_BUFFER;
    };
    if models.is_null()
        || !models.is_aligned()
        || count == 0
        || count > isize::MAX as usize / size_of::<NgNativeObject>()
    {
        return NG_STATUS_INVALID_BUFFER;
    }
    // SAFETY: The issuing host lent the original factory for this synchronous call.
    let Some(factory) = (unsafe { owned::borrow::<Factory<Shared<dyn DriverFactory>>>(handle) })
    else {
        return NG_STATUS_INVALID_BUFFER;
    };
    catch_unwind(AssertUnwindSafe(|| {
        // SAFETY: The host guarantees the checked extent and original lifetimes.
        let input = unsafe { slice::from_raw_parts(models, count) };
        let original = &factory.model_budget;
        let Ok(mut views) = Buffer::try_with_capacity(original, count) else {
            return NG_STATUS_RESOURCE_LIMIT;
        };
        for object in input {
            // SAFETY: Every table member was issued by this image and is retained
            // by the host throughout validation. driver_model also checks its role.
            let Some(model) = (unsafe { object::driver_model(*object) }) else {
                return NG_STATUS_INVALID_BUFFER;
            };
            let view = match model {
                DriverModel::Channel(channel) => Converted::Channel(channel.as_ref()),
                DriverModel::Device(device) => Converted::Device(device.as_ref()),
                DriverModel::Point(point) => Converted::Point(point.as_ref()),
                DriverModel::Action(action) => Converted::Action(action.as_ref()),
            };
            if views.try_push_with(|| view).is_err() {
                return NG_STATUS_RESOURCE_LIMIT;
            }
        }
        match check(&views, original) {
            Ok(()) => NG_STATUS_OK,
            Err(DriverError::DataAdmission | DriverError::ResourceExhausted { .. }) => {
                NG_STATUS_RESOURCE_LIMIT
            }
            Err(error) => {
                tracing::warn!(%error,"Driver rejected inconsistent physical field bindings");
                NG_STATUS_CONFIGURATION
            }
        }
    }))
    .unwrap_or(NG_STATUS_PLUGIN_FAILURE)
}
