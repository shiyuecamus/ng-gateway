//! Host-owned copies of one verified native factory's observational definitions.

use crate::factory::FactoryError;
use ng_gateway_models::artifact_platform::BinaryOsType;
use ng_gateway_runtime::{
    admission::ByteBudget,
    allocation::{Buffer, Shared},
};
use ng_gateway_sdk::{
    capability::{Definition, ResourcePermission},
    ffi::abi::{
        NgByteSlice, NgCapabilityDefinition, NgCapabilityVisitor, NgFactoryHandle,
        NG_CAPABILITY_MAX_DEFINITIONS, NG_CAPABILITY_OS_LINUX, NG_CAPABILITY_OS_MACOS,
        NG_CAPABILITY_OS_WINDOWS, NG_CAPABILITY_REQUIRES_READY, NG_STATUS_CONFIGURATION,
        NG_STATUS_INVALID_BUFFER, NG_STATUS_OK, NG_STATUS_PLUGIN_FAILURE, NG_STATUS_RESOURCE_LIMIT,
    },
};
use std::{
    ffi::c_void,
    panic::{catch_unwind, AssertUnwindSafe},
    ptr::{self, NonNull},
    slice, str,
};

pub(crate) type VisitCapabilities =
    unsafe extern "C" fn(NgFactoryHandle, NgCapabilityVisitor) -> u32;

/// An installed manifest keeps every real host copy within its original admission.
pub struct CapabilityManifest(Buffer<Definition<Shared<str>, Platforms>>);

impl CapabilityManifest {
    /// Borrow the installed definitions in factory order.
    pub fn iter(&self) -> impl ExactSizeIterator<Item = Definition<&str, &[BinaryOsType]>> {
        self.0.iter().map(Definition::borrowed)
    }

    /// # Safety
    /// The outstanding factory and the visitor must belong to the same verified image.
    pub(crate) unsafe fn read(
        original: &ByteBudget,
        factory: NonNull<c_void>,
        visitor: VisitCapabilities,
    ) -> Result<Self, FactoryError> {
        let mut received = Reception {
            original,
            manifest: Self(Buffer::default()),
            failure: None,
        };
        // SAFETY: The image and original factory stay live through this synchronous visit.
        let status = unsafe {
            visitor(
                factory.as_ptr(),
                NgCapabilityVisitor {
                    context: ptr::from_mut(&mut received).cast(),
                    visit: Some(receive),
                },
            )
        };
        match received.failure.unwrap_or(status) {
            NG_STATUS_OK => Ok(received.manifest),
            code => Err(FactoryError::Status(code)),
        }
    }
}

struct Platforms {
    order: [BinaryOsType; 3],
    count: usize,
}

impl AsRef<[BinaryOsType]> for Platforms {
    fn as_ref(&self) -> &[BinaryOsType] {
        &self.order[..self.count]
    }
}

impl TryFrom<&NgCapabilityDefinition> for Platforms {
    type Error = u32;

    fn try_from(raw: &NgCapabilityDefinition) -> Result<Self, Self::Error> {
        let count = usize::from(raw.platform_count);
        if !(1..=raw.platforms.len()).contains(&count)
            || raw.platforms[count..].iter().any(|tag| *tag != 0)
        {
            return Err(NG_STATUS_INVALID_BUFFER);
        }
        let mut order = [BinaryOsType::Unknown; 3];
        for (platform, tag) in order.iter_mut().zip(&raw.platforms[..count]) {
            *platform = match *tag {
                NG_CAPABILITY_OS_WINDOWS => BinaryOsType::Windows,
                NG_CAPABILITY_OS_LINUX => BinaryOsType::Linux,
                NG_CAPABILITY_OS_MACOS => BinaryOsType::Mac,
                _ => return Err(NG_STATUS_INVALID_BUFFER),
            };
        }
        Ok(Self { order, count })
    }
}

struct Reception<'a> {
    original: &'a ByteBudget,
    manifest: CapabilityManifest,
    failure: Option<u32>,
}

impl Reception<'_> {
    /// # Safety
    /// The verified image retains the definition and every field for this synchronous visit.
    unsafe fn add(&mut self, raw: &NgCapabilityDefinition) -> Result<(), u32> {
        if self.manifest.0.len() >= NG_CAPABILITY_MAX_DEFINITIONS
            || raw.flags & !NG_CAPABILITY_REQUIRES_READY != 0
        {
            return Err(NG_STATUS_CONFIGURATION);
        }
        let original = self.original;
        let platforms = Platforms::try_from(raw)?;
        let max_request_bytes =
            usize::try_from(raw.max_request_bytes).map_err(|_| NG_STATUS_CONFIGURATION)?;
        let max_response_bytes =
            usize::try_from(raw.max_response_bytes).map_err(|_| NG_STATUS_CONFIGURATION)?;
        // SAFETY: Every field stays borrowed until the factory's synchronous visit returns.
        let definition = unsafe {
            let permission = if raw.resource.is_absent() && raw.resource_operation.is_absent() {
                None
            } else {
                Some(ResourcePermission {
                    resource: copied_text(original, raw.resource, 64)?,
                    operation: copied_text(original, raw.resource_operation, 64)?,
                })
            };
            Definition {
                id: copied_text(original, raw.id, 255)?,
                permission_scope: copied_text(original, raw.permission_scope, 128)?,
                resource_permission: permission,
                platforms,
                request_schema: copied_text(original, raw.request_schema, 64 * 1024)?,
                response_schema: copied_text(original, raw.response_schema, 64 * 1024)?,
                max_request_bytes,
                max_response_bytes,
                timeout_ms: raw.timeout_ms,
                requires_ready: raw.flags == NG_CAPABILITY_REQUIRES_READY,
            }
        };
        definition.validate().map_err(|_| NG_STATUS_CONFIGURATION)?;
        let id = definition.borrowed().id;
        if self.manifest.iter().any(|entry| entry.id == id) {
            return Err(NG_STATUS_CONFIGURATION);
        }
        self.manifest
            .0
            .try_grow_capacity(original, NG_CAPABILITY_MAX_DEFINITIONS)
            .map_err(|_| NG_STATUS_RESOURCE_LIMIT)?;
        self.manifest
            .0
            .try_push_with(|| definition)
            .map_err(|_| NG_STATUS_RESOURCE_LIMIT)
    }
}

unsafe extern "C" fn receive(
    context: *mut c_void,
    definition: *const NgCapabilityDefinition,
) -> u32 {
    // SAFETY: Only this factory's synchronous visit owns the exclusive receiver borrow.
    let Some(state) = (unsafe { context.cast::<Reception<'_>>().as_mut() }) else {
        return NG_STATUS_INVALID_BUFFER;
    };
    if let Some(prior) = state.failure {
        return prior;
    }
    let result = catch_unwind(AssertUnwindSafe(|| {
        // SAFETY: The verified original image lends a live definition through this call.
        let raw = unsafe { definition.as_ref() }.ok_or(NG_STATUS_INVALID_BUFFER)?;
        // SAFETY: The factory keeps the incoming pointers live through this synchronous copy.
        unsafe { state.add(raw) }
    }));
    let status = match result {
        Ok(Ok(())) => return NG_STATUS_OK,
        Ok(Err(code)) => code,
        Err(_) => NG_STATUS_PLUGIN_FAILURE,
    };
    state.failure = Some(status);
    status
}

/// # Safety
/// The original definition keeps this immutable field live through the copying callback.
unsafe fn copied_text(
    original: &ByteBudget,
    raw: NgByteSlice,
    limit: usize,
) -> Result<Shared<str>, u32> {
    let length = usize::try_from(raw.len).map_err(|_| NG_STATUS_INVALID_BUFFER)?;
    if raw.data.is_null() || length == 0 || length > limit {
        return Err(NG_STATUS_INVALID_BUFFER);
    }
    // SAFETY: The caller holds the source field until this function returns.
    let bytes = unsafe { slice::from_raw_parts(raw.data, length) };
    Shared::try_from_slice(original, bytes)
        .map_err(|_| NG_STATUS_RESOURCE_LIMIT)?
        .try_map(str::from_utf8)
        .map_err(|_| NG_STATUS_INVALID_BUFFER)
}
