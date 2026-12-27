//! Plugin-side allocation and release of ABI factory handles.

use super::{
    abi::{
        NgByteSlice, NgCapabilityDefinition, NgCapabilityVisitor, NgFactoryBootstrap,
        NgFactoryHandle, NgFactoryResult, NgNativeObject, NgOperationHandle, NgOperationRequest,
        NG_CAPABILITY_MAX_DEFINITIONS, NG_CAPABILITY_OS_LINUX, NG_CAPABILITY_OS_MACOS,
        NG_CAPABILITY_OS_WINDOWS, NG_CAPABILITY_REQUIRES_READY, NG_FACTORY_CONVERT_CONFIG,
        NG_FACTORY_DEBUG, NG_FACTORY_VALIDATE_TRANSITION, NG_OBJECT_PLUGIN_CONFIG, NG_STATUS_BUSY,
        NG_STATUS_CONFIGURATION, NG_STATUS_INVALID_BUFFER, NG_STATUS_NATIVE_IO, NG_STATUS_OK,
        NG_STATUS_PLUGIN_FAILURE, NG_STATUS_RESOURCE_LIMIT, NG_STATUS_RESOURCE_RETIRED,
    },
    budget::{BudgetError, HostBudget},
    object::{self, DriverModel, OfferedObject},
    operation::{self, AcknowledgementMode, Input, Reply},
    owned,
    runtime::{LibraryBinding, LibraryRuntime},
};
use crate::{
    admission::ByteBudget,
    allocation::Shared,
    capability::Definition,
    error::{DriverError, NorthwardError},
    ffi::{owned::Prepared, southward_material},
    installation::InstallationRoot,
    northward::PluginFactory,
    southward::DriverFactory,
};

use ng_gateway_models::artifact_platform::BinaryOsType;
#[cfg(not(unix))]
use std::str::from_utf8;
#[cfg(unix)]
use std::{ffi::OsStr, os::unix::ffi::OsStrExt};
use std::{
    io::{Error as IoError, ErrorKind as StdErrorKind, Result as StdResult},
    num::NonZeroUsize,
    panic::{catch_unwind, AssertUnwindSafe},
    path::Path,
    ptr, slice,
};

pub(super) struct Factory<T> {
    pub(super) value: T,
    pub(super) binding: LibraryBinding,
    pub(super) model_budget: ByteBudget,
}

/// Measure the original channel and check an already compiled resource against its pure policy.
///
/// # Safety
/// The factory, issued model, optional same-image material and exclusive output stay borrowed.
pub unsafe extern "C" fn preparation_bytes(
    handle: NgFactoryHandle,
    channel: NgNativeObject,
    prepared: NgNativeObject,
    output: *mut u64,
) -> u32 {
    if output.is_null() || !output.is_aligned() {
        return NG_STATUS_INVALID_BUFFER;
    }
    // SAFETY: The original host lends the complete output location exclusively.
    unsafe { output.write(0) };
    // SAFETY: The original host retains this exact issuing factory and converted channel.
    let (Some(factory), Some(DriverModel::Channel(channel))) = (unsafe {
        (
            owned::borrow::<Factory<Shared<dyn DriverFactory>>>(handle),
            object::driver_model(channel),
        )
    }) else {
        return NG_STATUS_INVALID_BUFFER;
    };
    match catch_unwind(AssertUnwindSafe(|| {
        if !prepared.is_absent() {
            // SAFETY: The verified host retains the exact offered resource from this image.
            let Some(material) = (unsafe { southward_material::borrow(prepared) }) else {
                return Err(DriverError::ValidationError(
                    "foreign prepared channel material".into(),
                ));
            };
            if !material.resources().accepts(channel.as_ref()) {
                return Err(DriverError::ConfigurationError(
                    "prepared channel material policy changed".into(),
                ));
            }
        }
        factory.value.preparation_bytes(channel.as_ref())
    })) {
        Ok(Ok(bytes)) => {
            // SAFETY: The host still exclusively lends this fixed-width output.
            unsafe { output.write(bytes as u64) };
            NG_STATUS_OK
        }
        Ok(Err(DriverError::ConfigurationError(_) | DriverError::ValidationError(_))) => {
            NG_STATUS_CONFIGURATION
        }
        Ok(Err(DriverError::DataAdmission | DriverError::ResourceExhausted { .. })) => {
            NG_STATUS_RESOURCE_LIMIT
        }
        Ok(Err(_)) | Err(_) => NG_STATUS_PLUGIN_FAILURE,
    }
}

/// Construct one concrete factory and transfer only its opaque address to the host.
///
/// # Safety
/// The host must keep the bootstrap context available for retention and supply a
/// writable output slot exclusively for the duration of the call.
pub unsafe fn create<T: Send + Sync + 'static>(
    runtime: &LibraryRuntime,
    bootstrap: NgFactoryBootstrap,
    output: *mut NgFactoryResult,
    name: &'static str,
    make: impl FnOnce(LibraryBinding, bool) -> StdResult<T>,
) -> u32 {
    if output.is_null() || !output.is_aligned() {
        return NG_STATUS_INVALID_BUFFER;
    }
    let mut result = NgFactoryResult {
        handle: ptr::null_mut(),
        os_error: 0,
        reserved: 0,
    };
    let mut status = NG_STATUS_INVALID_BUFFER;
    if let Some((workers, blocking)) = NonZeroUsize::new(bootstrap.worker_threads as usize)
        .zip(NonZeroUsize::new(bootstrap.max_blocking_threads as usize))
        .filter(|_| bootstrap.flags & !NG_FACTORY_DEBUG == 0 && bootstrap.reserved == 0)
    {
        let made = catch_unwind(AssertUnwindSafe(|| {
            // SAFETY: The caller supplies the original retained host accounting table.
            let budget = unsafe { HostBudget::from_abi(bootstrap.budget) }
                .map_err(|error| (budget_status(error), 0))?;
            // SAFETY: The verified host lends both contexts until retention succeeds or creation fails.
            let models = unsafe { HostBudget::from_abi(bootstrap.model_budget) }
                .map_err(|error| (budget_status(error), 0))?;
            let model_budget = ByteBudget::from_host(models).map_err(io_status)?;
            let generation = budget.generation();
            let original = ByteBudget::from_host(budget).map_err(io_status)?;
            let root = bootstrap.installation_root;
            if root.data.is_null() || root.len == 0 || root.len > InstallationRoot::MAX_BYTES as u64
            {
                return Err((NG_STATUS_INVALID_BUFFER, 0));
            }
            // SAFETY: The factory caller keeps the checked immutable slice alive through this call.
            let bytes = unsafe { slice::from_raw_parts(root.data, root.len as usize) };
            #[cfg(unix)]
            let path = Path::new(<OsStr as OsStrExt>::from_bytes(bytes));
            #[cfg(not(unix))]
            let path = Path::new(from_utf8(bytes).map_err(|_| (NG_STATUS_INVALID_BUFFER, 0))?);
            if !path.is_absolute() || bytes.contains(&0) {
                return Err((NG_STATUS_INVALID_BUFFER, 0));
            }
            let slot = Prepared::<Factory<T>>::new(&original).map_err(io_status)?;
            let binding = runtime
                .initialize_native(&original, generation, workers, blocking, path, name)
                .map_err(io_status)?;
            let value = make(binding.clone(), bootstrap.flags & NG_FACTORY_DEBUG != 0)
                .map_err(io_status)?;
            Ok::<_, (u32, i32)>(slot.publish(Factory {
                value,
                binding,
                model_budget,
            }))
        }));
        match made {
            Ok(Ok(handle)) => {
                result.handle = handle;
                status = NG_STATUS_OK;
            }
            Ok(Err((code, os_error))) => {
                result.os_error = os_error;
                status = code;
            }
            Err(_) => status = NG_STATUS_PLUGIN_FAILURE,
        }
    }
    // SAFETY: The output slot belongs to one synchronous factory call.
    unsafe { output.write(result) };
    status
}

/// Release one factory through the image that constructed its opaque handle.
///
/// # Safety
/// The address must be the outstanding handle returned by this factory adapter
/// and can no longer be borrowed by any operation.
pub unsafe extern "C" fn release<T: Send + Sync + 'static>(handle: NgFactoryHandle) -> u32 {
    let dropped = catch_unwind(AssertUnwindSafe(|| {
        // SAFETY: The caller surrenders the unique factory from this image.
        unsafe { owned::retire::<Factory<T>>(handle) }
    }));
    match dropped {
        Ok(true) => NG_STATUS_OK,
        Ok(false) => NG_STATUS_INVALID_BUFFER,
        Err(_) => NG_STATUS_PLUGIN_FAILURE,
    }
}

/// Publish the actual northward factory's definitions while the factory is borrowed.
///
/// # Safety
/// The handle is an outstanding northward factory and the visitor is live until return.
pub unsafe extern "C" fn visit_plugin_capabilities(
    handle: NgFactoryHandle,
    visitor: NgCapabilityVisitor,
) -> u32 {
    let result = catch_unwind(AssertUnwindSafe(|| {
        // SAFETY: The caller borrows its own northward factory from this verified image.
        let Some(factory) =
            (unsafe { owned::borrow::<Factory<Shared<dyn PluginFactory>>>(handle) })
        else {
            return NG_STATUS_INVALID_BUFFER;
        };
        // SAFETY: The host retains its visitor through synchronous enumeration.
        unsafe { visit_capabilities(factory.value.capabilities(), visitor) }
    }));
    result.unwrap_or(NG_STATUS_PLUGIN_FAILURE)
}

/// Publish the actual southward factory's definitions while the factory is borrowed.
///
/// # Safety
/// The handle is an outstanding southward factory and the visitor is live until return.
pub unsafe extern "C" fn visit_driver_capabilities(
    handle: NgFactoryHandle,
    visitor: NgCapabilityVisitor,
) -> u32 {
    let result = catch_unwind(AssertUnwindSafe(|| {
        // SAFETY: The caller borrows its own southward factory from this verified image.
        let Some(factory) =
            (unsafe { owned::borrow::<Factory<Shared<dyn DriverFactory>>>(handle) })
        else {
            return NG_STATUS_INVALID_BUFFER;
        };
        // SAFETY: The host retains its visitor through synchronous enumeration.
        unsafe { visit_capabilities(factory.value.capabilities(), visitor) }
    }));
    result.unwrap_or(NG_STATUS_PLUGIN_FAILURE)
}

/// # Safety
/// The receiving context is owned by the synchronous caller.
unsafe fn visit_capabilities(definitions: &[Definition], visitor: NgCapabilityVisitor) -> u32 {
    let Some(visit) = visitor.visit else {
        return NG_STATUS_INVALID_BUFFER;
    };
    if definitions.len() > NG_CAPABILITY_MAX_DEFINITIONS {
        return NG_STATUS_CONFIGURATION;
    }
    for definition in definitions {
        let mut platforms = [0; 3];
        let platform_count = definition.platforms.len();
        if !(1..=platforms.len()).contains(&platform_count) {
            return NG_STATUS_CONFIGURATION;
        }
        for (index, platform) in definition.platforms.iter().enumerate() {
            let tag = match platform {
                BinaryOsType::Windows => NG_CAPABILITY_OS_WINDOWS,
                BinaryOsType::Linux => NG_CAPABILITY_OS_LINUX,
                BinaryOsType::Mac => NG_CAPABILITY_OS_MACOS,
                BinaryOsType::Unknown => return NG_STATUS_CONFIGURATION,
            };
            if platforms[..index].contains(&tag) {
                return NG_STATUS_CONFIGURATION;
            }
            platforms[index] = tag;
        }
        let (resource, resource_operation) = definition.resource_permission.map_or_else(
            || (NgByteSlice::absent(), NgByteSlice::absent()),
            |permission| {
                (
                    NgByteSlice::from_static(permission.resource.as_bytes()),
                    NgByteSlice::from_static(permission.operation.as_bytes()),
                )
            },
        );
        let raw = NgCapabilityDefinition {
            id: NgByteSlice::from_static(definition.id.as_bytes()),
            permission_scope: NgByteSlice::from_static(definition.permission_scope.as_bytes()),
            resource,
            resource_operation,
            request_schema: NgByteSlice::from_static(definition.request_schema.as_bytes()),
            response_schema: NgByteSlice::from_static(definition.response_schema.as_bytes()),
            max_request_bytes: definition.max_request_bytes as u64,
            max_response_bytes: definition.max_response_bytes as u64,
            timeout_ms: definition.timeout_ms,
            platforms,
            platform_count: platform_count as u8,
            flags: if definition.requires_ready {
                NG_CAPABILITY_REQUIRES_READY
            } else {
                0
            },
        };
        // SAFETY: Every field and the stack definition remain readable through this visit.
        let status = unsafe { visit(visitor.context, &raw) };
        if status != NG_STATUS_OK {
            return status;
        }
    }
    NG_STATUS_OK
}

/// Dispatch a request to the existing northward configuration converter.
///
/// # Safety
/// The handle came from this plugin factory. The host supplies retainable
/// request contexts and exclusively owns the output.
pub unsafe extern "C" fn start_plugin(
    handle: NgFactoryHandle,
    request: NgOperationRequest,
    output: *mut NgOperationHandle,
) -> u32 {
    if request.operation == NG_FACTORY_VALIDATE_TRANSITION {
        // SAFETY: The native table verifies and retains both original configurations before use.
        return unsafe {
            start(
                handle,
                request,
                output,
                &[NG_FACTORY_VALIDATE_TRANSITION],
                |factory: Shared<dyn PluginFactory>, input, budget| {
                    let [previous, candidate] = input.objects();
                    let (Some(previous), Some(candidate)) = (
                        object::plugin_config(previous),
                        object::plugin_config(candidate),
                    ) else {
                        return Reply::status(NG_STATUS_INVALID_BUFFER);
                    };
                    match factory.validate_config_transition(previous.as_ref(), candidate.as_ref())
                    {
                        Ok(()) => Reply::status(NG_STATUS_OK),
                        Err(error) => northward_error(error, budget),
                    }
                },
            )
        };
    }
    // SAFETY: The native plugin table issues only handles of the indicated factory type.
    unsafe {
        start(
            handle,
            request,
            output,
            &[NG_FACTORY_CONVERT_CONFIG],
            |factory: Shared<dyn PluginFactory>, input, budget| {
                let config = match serde_json::from_slice(input.bytes()) {
                    Ok(config) => config,
                    Err(error) => {
                        return Reply::diagnostic(
                            NG_STATUS_INVALID_BUFFER,
                            budget,
                            format_args!("{error}"),
                        );
                    }
                };
                let Ok(storage) = Prepared::new(budget) else {
                    return Reply::status(NG_STATUS_RESOURCE_LIMIT);
                };
                match factory.convert_plugin_config(config) {
                    Ok(config) => Reply::offered(OfferedObject::plugin(storage, config)),
                    Err(error) => northward_error(error, budget),
                }
            },
        )
    }
}

unsafe fn start<T: Clone + Send + Sync + 'static>(
    handle: NgFactoryHandle,
    request: NgOperationRequest,
    output: *mut NgOperationHandle,
    allowed_operations: &[u32],
    check: impl FnOnce(T, Input, &ByteBudget) -> Reply + Send + 'static,
) -> u32 {
    if output.is_null() || !output.is_aligned() {
        return NG_STATUS_INVALID_BUFFER;
    }
    // SAFETY: The host retains this synchronous result for the whole request.
    unsafe { output.write(ptr::null_mut()) };
    if !allowed_operations.contains(&request.operation) || !valid_input(&request) {
        return NG_STATUS_INVALID_BUFFER;
    }
    // SAFETY: The selected table created this handle as a Factory<T>.
    let Some(factory) = (unsafe { owned::borrow::<Factory<T>>(handle) }) else {
        return NG_STATUS_INVALID_BUFFER;
    };
    let keepalive = factory.value.clone();
    let budget = factory.binding.budget().clone();
    let result = catch_unwind(AssertUnwindSafe(|| {
        // SAFETY: Request contexts support retention until the actual worker retires.
        unsafe {
            operation::start(
                factory.binding.handle(),
                factory.binding.budget(),
                request,
                output,
                AcknowledgementMode::Direct,
                move |input, _| async move { check(keepalive, input, &budget) },
            )
        }
    }));
    result.unwrap_or(NG_STATUS_PLUGIN_FAILURE)
}

fn valid_input(request: &NgOperationRequest) -> bool {
    match request.operation {
        NG_FACTORY_CONVERT_CONFIG => request
            .input
            .objects
            .iter()
            .all(|object| object.is_absent()),
        NG_FACTORY_VALIDATE_TRANSITION => {
            request.input.bytes.len == 0
                && request.input.bytes.data.is_null()
                && request.input.objects.iter().all(|object| {
                    object.kind == NG_OBJECT_PLUGIN_CONFIG
                        && object.reserved == 0
                        && !object.handle.is_null()
                })
        }
        _ => false,
    }
}

pub(super) fn northward_error(error: NorthwardError, budget: &ByteBudget) -> Reply {
    match error {
        NorthwardError::MemoryAdmission { .. } => Reply::status(NG_STATUS_RESOURCE_LIMIT),
        NorthwardError::ConfigurationError { message } => {
            Reply::diagnostic(NG_STATUS_CONFIGURATION, budget, format_args!("{message}"))
        }
        other => Reply::diagnostic(NG_STATUS_PLUGIN_FAILURE, budget, format_args!("{other}")),
    }
}

fn budget_status(error: BudgetError) -> u32 {
    match error {
        BudgetError::Capacity => NG_STATUS_RESOURCE_LIMIT,
        BudgetError::Retired => NG_STATUS_RESOURCE_RETIRED,
        BudgetError::Invalid => NG_STATUS_INVALID_BUFFER,
        BudgetError::Callback(_) => NG_STATUS_PLUGIN_FAILURE,
    }
}

fn io_status(error: IoError) -> (u32, i32) {
    if let Some(errno) = error.raw_os_error() {
        return (NG_STATUS_NATIVE_IO, errno);
    }
    let status = match error.kind() {
        StdErrorKind::InvalidInput => NG_STATUS_INVALID_BUFFER,
        StdErrorKind::OutOfMemory => NG_STATUS_RESOURCE_LIMIT,
        StdErrorKind::WouldBlock => NG_STATUS_BUSY,
        _ => NG_STATUS_PLUGIN_FAILURE,
    };
    (status, 0)
}
