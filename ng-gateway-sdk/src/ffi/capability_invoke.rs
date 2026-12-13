//! Run an installed observation with its factory declaration and original host reservation.

use super::{
    abi::{
        NgByteSlice, NgCapabilityInvokeRequest, NgNativeObject, NgOperationHandle,
        NG_CAPABILITY_INVOKE, NG_OBJECT_CAPABILITY_REPLY, NG_OBJECT_NORTHWARD_INSTANCE,
        NG_OBJECT_SOUTHWARD_INSTANCE, NG_STATUS_CAPABILITY_UNSUPPORTED, NG_STATUS_CONFIGURATION,
        NG_STATUS_EXPIRED, NG_STATUS_INVALID_BUFFER, NG_STATUS_OK, NG_STATUS_PLUGIN_FAILURE,
        NG_STATUS_RESOURCE_LIMIT, NG_STATUS_RESOURCE_RETIRED,
    },
    budget::HostBudget,
    capability_response::NativeResponse,
    lifecycle::NativeLifecycle,
    northward_instance::Instance,
    object::OfferedObject,
    operation::{self, AcknowledgementMode, Reply},
    owned,
    runtime::LibraryBinding,
    southward_instance::DriverInstance,
};
use crate::{
    admission::ByteBudget,
    allocation::Shared,
    capability::{Context, Definition, Reply as ObservedReply},
    error::{DriverError, NorthwardError},
    ffi::owned::Prepared,
};

use bytes::Bytes;
use ng_gateway_error::capability::CapabilityError;
use std::{
    panic::{catch_unwind, AssertUnwindSafe},
    ptr, slice, str,
    time::Instant,
};

enum Target {
    Southward(Shared<DriverInstance>),
    Northward(Shared<Instance>),
}

impl Target {
    /// # Safety
    /// The host retains the exact role issued by this original native image.
    unsafe fn borrow(raw: NgNativeObject) -> Option<Self> {
        if raw.reserved != 0 {
            return None;
        }
        match raw.kind {
            // SAFETY: The caller retains the original same-image driver.
            NG_OBJECT_SOUTHWARD_INSTANCE => unsafe { DriverInstance::borrow(raw) }
                .cloned()
                .map(Self::Southward),
            // SAFETY: Only this issuing table allocated the original app owner.
            NG_OBJECT_NORTHWARD_INSTANCE => {
                // SAFETY: The northward tag identifies the original live shared application handle.
                unsafe { owned::borrow::<Shared<Instance>>(raw.handle) }
                    .cloned()
                    .map(Self::Northward)
            }
            _ => None,
        }
    }

    fn binding(&self) -> &LibraryBinding {
        match self {
            Self::Southward(target) => &target.binding,
            Self::Northward(target) => &target.binding,
        }
    }

    fn scope(&self) -> (u64, &'static [Definition]) {
        match self {
            Self::Southward(target) => (target.generation, target.capabilities),
            Self::Northward(target) => (target.generation, target.capabilities),
        }
    }

    fn lifecycle(&self) -> &NativeLifecycle {
        match self {
            Self::Southward(target) => &target.lifecycle,
            Self::Northward(target) => &target.lifecycle,
        }
    }

    async fn invoke(
        &self,
        definition: &Definition,
        input: Bytes,
        context: &Context,
    ) -> Result<ObservedReply, u32> {
        let task = async {
            let gate = self
                .lifecycle()
                .observation(definition.requires_ready)
                .await
                .ok_or(CapabilityError::ServiceUnavailable)?;
            let result = match self {
                Self::Southward(target) => target
                    .driver
                    .invoke_capability(definition.id, input, context.clone())
                    .await
                    .map_err(driver_status),
                Self::Northward(target) => target
                    .plugin
                    .invoke_capability(definition.id, input, context.clone())
                    .await
                    .map_err(plugin_status),
            };
            drop(gate);
            Ok::<_, CapabilityError>(result)
        };
        let reply = context.observe(task).await.map_err(capability_status)??;
        context.retain(reply).map_err(capability_status)
    }
}

/// Run the actual registered capability on the issuing component's runtime.
///
/// # Safety
/// The exact issued component, borrowed request, original callbacks and exclusive output stay live.
pub unsafe extern "C" fn start(
    object: NgNativeObject,
    request: NgCapabilityInvokeRequest,
    output: *mut NgOperationHandle,
) -> u32 {
    if output.is_null() || !output.is_aligned() {
        return NG_STATUS_INVALID_BUFFER;
    }
    // SAFETY: The host lends the operation output exclusively during this call.
    unsafe { output.write(ptr::null_mut()) };
    let operation = &request.operation;
    if operation.operation != NG_CAPABILITY_INVOKE
        || operation.reserved != 0
        || operation.key.id == 0
        || operation.key.generation == 0
        || operation.input.objects.iter().any(|item| !item.is_absent())
    {
        return NG_STATUS_INVALID_BUFFER;
    }
    // SAFETY: The host retains this original same-image component while dispatching.
    let Some(target) = (unsafe { Target::borrow(object) }) else {
        return NG_STATUS_INVALID_BUFFER;
    };
    let (generation, declarations) = target.scope();
    if operation.key.generation != generation {
        return NG_STATUS_RESOURCE_RETIRED;
    }
    if !(1..=255).contains(&request.id.len) || request.id.data.is_null() {
        return NG_STATUS_INVALID_BUFFER;
    }
    // SAFETY: The admitted host lends the complete bounded identifier synchronously.
    let raw_id = unsafe { slice::from_raw_parts(request.id.data, request.id.len as usize) };
    let Ok(id) = str::from_utf8(raw_id) else {
        return NG_STATUS_INVALID_BUFFER;
    };
    let Some(definition) = declarations.iter().find(|definition| definition.id == id) else {
        return NG_STATUS_CAPABILITY_UNSUPPORTED;
    };
    if operation.input.bytes.len > definition.max_request_bytes as u64
        || request.response.max_response_bytes > definition.max_response_bytes as u64
    {
        return NG_STATUS_RESOURCE_LIMIT;
    }
    let accepted = catch_unwind(AssertUnwindSafe(|| {
        // SAFETY: The host lends the original deadline and both original quota contexts.
        let deadline = match unsafe { request.deadline.read() } {
            Ok(Some(deadline)) if deadline > Instant::now() => deadline,
            Ok(Some(_)) => return NG_STATUS_EXPIRED,
            Ok(None) => return NG_STATUS_INVALID_BUFFER,
            Err(code) => return code,
        };
        // SAFETY: The host publishes the exact scoped general allocation budget for retain.
        let Ok(original) = (unsafe { HostBudget::from_abi(request.allocation) }) else {
            return NG_STATUS_INVALID_BUFFER;
        };
        let Ok(original) = ByteBudget::from_host(original) else {
            return NG_STATUS_RESOURCE_LIMIT;
        };
        // SAFETY: The host publishes this exact admitted response owner for retain.
        let response = match unsafe { NativeResponse::receive(request.response, &original) } {
            Ok(response) => response,
            Err(error) => return capability_status(error),
        };
        let Ok(storage) = Prepared::<ObservedReply>::new(&original) else {
            return NG_STATUS_RESOURCE_LIMIT;
        };
        let binding = target.binding().clone();
        // SAFETY: The request owns the retained original immutable payload and outcome receiver.
        unsafe {
            operation::start(
                binding.handle(),
                &original,
                request.operation,
                output,
                AcknowledgementMode::Direct,
                move |input, cancel| async move {
                    let context = match Context::from_native(deadline, cancel, response) {
                        Ok(context) => context,
                        Err(error) => return Reply::status(capability_status(error)),
                    };
                    match target
                        .invoke(definition, Bytes::from_owner(input), &context)
                        .await
                    {
                        Ok(reply) => Reply::offered(OfferedObject::capability(storage, reply)),
                        Err(code) => Reply::status(code),
                    }
                },
            )
        }
    }));
    accepted.unwrap_or(NG_STATUS_PLUGIN_FAILURE)
}

/// Lend immutable encoded bytes while the host retains the original offered response.
///
/// # Safety
/// The exact original capability reply and exclusive output remain live through this borrow.
pub unsafe extern "C" fn body(raw: NgNativeObject, output: *mut NgByteSlice) -> u32 {
    if raw.kind != NG_OBJECT_CAPABILITY_REPLY
        || raw.reserved != 0
        || output.is_null()
        || !output.is_aligned()
    {
        return NG_STATUS_INVALID_BUFFER;
    }
    // SAFETY: This exact original reply remains retained by the verified caller.
    let Some(reply) = (unsafe { owned::borrow::<ObservedReply>(raw.handle) }) else {
        return NG_STATUS_INVALID_BUFFER;
    };
    let bytes = reply.as_ref();
    // SAFETY: The caller exclusively lends this slot and retains the reply for all subsequent reads.
    unsafe {
        output.write(NgByteSlice {
            data: bytes.as_ptr(),
            len: bytes.len() as u64,
        })
    };
    NG_STATUS_OK
}

fn driver_status(error: DriverError) -> u32 {
    match error {
        DriverError::CapabilityNotSupported { .. } => NG_STATUS_CAPABILITY_UNSUPPORTED,
        DriverError::ConfigurationError(_) | DriverError::ValidationError(_) => {
            NG_STATUS_CONFIGURATION
        }
        DriverError::Timeout(_) => NG_STATUS_EXPIRED,
        DriverError::ServiceUnavailable => NG_STATUS_RESOURCE_RETIRED,
        DriverError::DataAdmission | DriverError::ResourceExhausted { .. } => {
            NG_STATUS_RESOURCE_LIMIT
        }
        _ => NG_STATUS_PLUGIN_FAILURE,
    }
}

fn plugin_status(error: NorthwardError) -> u32 {
    match error {
        NorthwardError::CapabilityNotSupported { .. } => NG_STATUS_CAPABILITY_UNSUPPORTED,
        NorthwardError::ConfigurationError { .. } => NG_STATUS_CONFIGURATION,
        NorthwardError::Timeout { .. } => NG_STATUS_EXPIRED,
        NorthwardError::NotConnected => NG_STATUS_RESOURCE_RETIRED,
        NorthwardError::MemoryAdmission { .. } | NorthwardError::ResourceExhausted { .. } => {
            NG_STATUS_RESOURCE_LIMIT
        }
        _ => NG_STATUS_PLUGIN_FAILURE,
    }
}

/// Keep the original observation's typed failure at the C boundary.
pub fn capability_status(error: CapabilityError) -> u32 {
    match error {
        CapabilityError::ConfigurationError(_) => NG_STATUS_CONFIGURATION,
        CapabilityError::Timeout(_) => NG_STATUS_EXPIRED,
        CapabilityError::ServiceUnavailable => NG_STATUS_RESOURCE_RETIRED,
        CapabilityError::ResourceExhausted { .. } => NG_STATUS_RESOURCE_LIMIT,
        CapabilityError::ExecutionError(_) => NG_STATUS_PLUGIN_FAILURE,
    }
}
