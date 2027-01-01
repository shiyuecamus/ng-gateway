//! Receive an actual driver's side-effect-free control binding into the original host domain.

use crate::{
    budget::HostBudgetProvider, factory::FactoryError, operation::NativeObject,
    plugin_identity::resident::ResidentImage,
};
use ng_gateway_models::{
    control::{
        binding::{ControlBinding, PhysicalAuthorityId},
        method::MethodInput,
    },
    value::NGValue,
};
use ng_gateway_runtime::{
    admission::{ByteBudget, ByteLease, DataLease},
    allocation::{BackingOwner, Buffer},
};
use ng_gateway_sdk::ffi::abi::{
    NgByteSlice, NgControlArgument, NgControlBindingReceiver, NgControlBindingRequest,
    NgControlBindingView, NgNativeObject, NgOperationHandle, NgScalarValue,
    NgSouthwardControlRequest, NgSouthwardControlTarget, NG_CONTROL_BINDING_DIAGNOSTIC_BYTES,
    NG_OBJECT_DRIVER_ACTION, NG_OBJECT_DRIVER_DEVICE, NG_OBJECT_DRIVER_POINT,
    NG_STATUS_CONFIGURATION, NG_STATUS_INVALID_BUFFER, NG_STATUS_OK, NG_STATUS_PLUGIN_FAILURE,
    NG_STATUS_RESOURCE_LIMIT, NG_STATUS_RESOURCE_RETIRED,
};
use std::{
    ffi::c_void,
    panic::{catch_unwind, AssertUnwindSafe},
    ptr, slice, str,
    sync::Arc,
};
use uuid::Uuid;

pub(crate) type ResolveBinding =
    unsafe extern "C" fn(NgNativeObject, NgControlBindingRequest, NgControlBindingReceiver) -> u32;
pub(crate) type StartControl =
    unsafe extern "C" fn(NgNativeObject, NgSouthwardControlRequest, *mut NgOperationHandle) -> u32;

/// Exact original host identity and physical binding admission limits.
#[derive(Clone, Copy)]
pub struct ControlAuthority {
    pub id: PhysicalAuthorityId,
    pub max_footprints: usize,
    pub max_binding_bytes: usize,
}

/// The point or ordered action arguments after host logical-to-wire projection.
pub enum ControlInvocation<'a> {
    /// One native method with typed values in signature order.
    Method {
        action: &'a NativeObject,
        arguments: &'a [MethodInput],
    },
    Point {
        point: &'a NativeObject,
        value: &'a NGValue,
    },
    Action {
        action: &'a NativeObject,
        parameters: &'a [(&'a str, &'a NGValue)],
    },
}

/// One exact device and its already converted runtime target.
pub struct ControlRequest<'a> {
    pub generation: u64,
    pub device: &'a NativeObject,
    pub invocation: ControlInvocation<'a>,
}

impl ControlRequest<'_> {
    fn model(&self) -> (&NativeObject, u32) {
        match &self.invocation {
            ControlInvocation::Point { point, .. } => (point, NG_OBJECT_DRIVER_POINT),
            ControlInvocation::Method { action, .. } | ControlInvocation::Action { action, .. } => {
                (action, NG_OBJECT_DRIVER_ACTION)
            }
        }
    }

    pub(crate) fn belongs_to(&self, image: &Arc<ResidentImage>) -> bool {
        let (model, kind) = self.model();
        self.device
            .is_driver_model_of(image, NG_OBJECT_DRIVER_DEVICE)
            && model.is_driver_model_of(image, kind)
    }

    /// # Safety
    /// The verified binding callback and all same-image objects stay retained.
    pub(crate) unsafe fn resolve(
        &self,
        authority: ControlAuthority,
        original: &DataLease,
        image: &ResidentImage,
        driver: NgNativeObject,
        resolve: ResolveBinding,
    ) -> Result<BackingOwner<ControlBinding, ByteLease>, FactoryError> {
        let budget = original.budget();
        let provider = HostBudgetProvider::new(budget).map_err(FactoryError::Io)?;
        let mut receiver = Reception {
            authority,
            budget,
            image,
            result: None,
            diagnostic: None,
        };
        let status = self.with_target(budget, |target| {
            // SAFETY: Original caller leases every borrowed input and the exclusive receiver.
            unsafe {
                resolve(
                    driver,
                    NgControlBindingRequest {
                        generation: self.generation,
                        authority_id: *Uuid::from(authority.id).as_bytes(),
                        target,
                        max_footprints: authority.max_footprints as u64,
                        max_binding_bytes: authority.max_binding_bytes as u64,
                        receiving: provider.callbacks(),
                    },
                    NgControlBindingReceiver {
                        context: ptr::from_mut(&mut receiver).cast(),
                        receive: Some(receive),
                        diagnostic: Some(receive_diagnostic),
                    },
                )
            }
        })?;
        if !provider.drained() {
            return Err(FactoryError::InvalidOutput);
        }
        match (status, receiver.result, receiver.diagnostic) {
            (NG_STATUS_OK, Some(binding), None) => Ok(binding),
            (NG_STATUS_CONFIGURATION, None, Some(message)) => {
                Err(FactoryError::BindingDiagnostic(message))
            }
            (failure, None, None) if failure != NG_STATUS_OK => Err(FactoryError::Status(failure)),
            _ => Err(FactoryError::InvalidOutput),
        }
    }

    pub(crate) fn with_target<Output>(
        &self,
        budget: &ByteBudget,
        inspect: impl FnOnce(NgSouthwardControlTarget) -> Output,
    ) -> Result<Output, FactoryError> {
        let model = self.model().0.borrow();
        let invoke = |arguments: &[NgControlArgument]| {
            inspect(NgSouthwardControlTarget {
                device: self.device.borrow(),
                model,
                arguments: arguments.as_ptr(),
                argument_count: arguments.len() as u64,
            })
        };
        Ok(match &self.invocation {
            ControlInvocation::Point { value, .. } => invoke(&[NgControlArgument {
                key: NgByteSlice::absent(),
                typed_value: NgByteSlice::absent(),
                value: NgScalarValue::borrow(value),
            }]),
            ControlInvocation::Method { arguments, .. } => {
                let table = Buffer::try_new(budget, arguments.len(), |index| {
                    let row = &arguments[index];
                    let data = row.value.get().as_bytes();
                    NgControlArgument {
                        key: NgByteSlice {
                            data: row.key.as_ptr(),
                            len: row.key.len() as u64,
                        },
                        value: NgScalarValue::absent(),
                        typed_value: NgByteSlice {
                            data: data.as_ptr(),
                            len: data.len() as u64,
                        },
                    }
                })
                .map_err(FactoryError::Io)?;
                invoke(&table)
            }
            ControlInvocation::Action { parameters, .. } => {
                let arguments = Buffer::try_new(budget, parameters.len(), |index| {
                    let (key, value) = parameters[index];
                    NgControlArgument {
                        typed_value: NgByteSlice::absent(),
                        key: NgByteSlice {
                            data: key.as_ptr(),
                            len: key.len() as u64,
                        },
                        value: NgScalarValue::borrow(value),
                    }
                })
                .map_err(FactoryError::Io)?;
                invoke(&arguments)
            }
        })
    }
}

struct Reception<'a> {
    authority: ControlAuthority,
    budget: &'a ByteBudget,
    image: &'a ResidentImage,
    result: Option<BackingOwner<ControlBinding, ByteLease>>,
    diagnostic: Option<BackingOwner<String, ByteLease>>,
}

impl Reception<'_> {
    /// # Safety
    /// The verified image lends the immutable claim view during the callback only.
    unsafe fn binding(
        &self,
        raw: NgControlBindingView,
    ) -> Result<BackingOwner<ControlBinding, ByteLease>, u32> {
        let authority = self.authority;
        if raw.authority_id != *Uuid::from(authority.id).as_bytes() {
            return Err(NG_STATUS_INVALID_BUFFER);
        }
        let footprint = raw.footprint.ok_or(NG_STATUS_INVALID_BUFFER)?;
        self.image
            .verify_address(footprint as *const c_void)
            .map_err(|_| NG_STATUS_INVALID_BUFFER)?;
        let mut credit = ByteLease::new(self.budget.clone());
        // SAFETY: This exact issuing image retains the complete verified view during this copy.
        let binding = unsafe {
            raw.copy_with(
                authority.max_footprints,
                authority.max_binding_bytes,
                |bytes| credit.grow(bytes),
            )
        }?;
        Ok(BackingOwner::new(binding, credit))
    }
}

unsafe extern "C" fn receive(context: *mut c_void, raw: NgControlBindingView) -> u32 {
    // SAFETY: The host publishes this receiver exclusively during the synchronous visit.
    let Some(receiver) = (unsafe { context.cast::<Reception<'_>>().as_mut() }) else {
        return NG_STATUS_INVALID_BUFFER;
    };
    if receiver.result.is_some() || receiver.diagnostic.is_some() {
        return NG_STATUS_RESOURCE_RETIRED;
    }
    let binding = catch_unwind(AssertUnwindSafe(|| {
        // SAFETY: The issuing driver retains every field for this call.
        unsafe { receiver.binding(raw) }
    }));
    match binding {
        Ok(Ok(binding)) => {
            receiver.result = Some(binding);
            NG_STATUS_OK
        }
        Ok(Err(code)) => code,
        Err(_) => NG_STATUS_PLUGIN_FAILURE,
    }
}

unsafe extern "C" fn receive_diagnostic(context: *mut c_void, raw: NgByteSlice) -> u32 {
    // SAFETY: The host publishes the exclusive receiver only through this synchronous call.
    let Some(receiver) = (unsafe { context.cast::<Reception<'_>>().as_mut() }) else {
        return NG_STATUS_INVALID_BUFFER;
    };
    if receiver.result.is_some() || receiver.diagnostic.is_some() {
        return NG_STATUS_RESOURCE_RETIRED;
    }
    if raw.data.is_null() || !(1..=NG_CONTROL_BINDING_DIAGNOSTIC_BYTES as u64).contains(&raw.len) {
        return NG_STATUS_INVALID_BUFFER;
    }
    let admitted = catch_unwind(AssertUnwindSafe(|| {
        // SAFETY: The issuing image lends the message only for this copy into the host domain.
        let bytes = unsafe { slice::from_raw_parts(raw.data, raw.len as usize) };
        let message = str::from_utf8(bytes).map_err(|_| NG_STATUS_INVALID_BUFFER)?;
        receiver
            .budget
            .format(format_args!("{message}"))
            .map_err(|_| NG_STATUS_RESOURCE_LIMIT)
    }));
    match admitted {
        Ok(Ok(message)) => {
            receiver.diagnostic = Some(message);
            NG_STATUS_OK
        }
        Ok(Err(code)) => code,
        Err(_) => NG_STATUS_PLUGIN_FAILURE,
    }
}
