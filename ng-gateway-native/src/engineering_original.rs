//! Serve exact digest-verified originals from the installed engineering owner.

use crate::{budget::HostBudgetProvider, endpoint::Endpoint};
use ng_gateway_runtime::admission::ByteBudget;
use ng_gateway_sdk::{
    admission::ByteBudget as SdkBudget,
    engineering::{AssetDigest, Originals, ReadContext},
    error::DriverError,
    ffi::{
        abi::{
            NgEngineeringOriginalRequest, NgHostEngineeringOriginals, NgOperationHandle,
            NG_ENGINEERING_READ_ORIGINAL, NG_STATUS_CANCELLED, NG_STATUS_CONFIGURATION,
            NG_STATUS_EXPIRED, NG_STATUS_INVALID_BUFFER, NG_STATUS_PLUGIN_FAILURE,
            NG_STATUS_RESOURCE_LIMIT, NG_STATUS_RESOURCE_RETIRED,
        },
        engineering_original, object,
        operation::{self, AcknowledgementMode, Reply},
    },
};
use std::{
    ffi::c_void,
    io::Result as StdResult,
    num::NonZeroU64,
    panic::{catch_unwind, AssertUnwindSafe},
    ptr,
    sync::Arc,
    time::Instant,
};
use tokio::runtime::Handle;

struct Installed {
    originals: Arc<dyn Originals>,
    runtime: Handle,
    original: SdkBudget,
    generation: NonZeroU64,
}

/// Lend the installed original store, leaving its actual byte ownership in place.
pub struct EngineeringOriginalProvider {
    endpoint: Endpoint<Installed>,
}

impl EngineeringOriginalProvider {
    /// Admit the source authority independently from any loaded native image.
    pub fn new(
        original: &ByteBudget,
        runtime: Handle,
        generation: NonZeroU64,
        originals: Arc<dyn Originals>,
    ) -> StdResult<Self> {
        let operations = HostBudgetProvider::retained_sdk(original)?;
        let endpoint = Endpoint::new(original, || Installed {
            originals,
            runtime,
            original: operations,
            generation,
        })?;
        Ok(Self { endpoint })
    }

    /// Publish the original scoped callbacks during installation.
    pub fn callbacks(&self) -> NgHostEngineeringOriginals {
        NgHostEngineeringOriginals {
            owner: self.endpoint.callbacks(),
            generation: self.endpoint.value().generation.get(),
            read: Some(read),
            cancel: Some(operation::cancel),
            release: Some(operation::release),
            view: Some(engineering_original::view),
            release_original: Some(object::release),
        }
    }

    /// Retire new reads while existing original owners continue through release.
    pub fn close(&self) {
        self.endpoint.close();
    }
}

unsafe extern "C" fn read(
    context: *mut c_void,
    request: NgEngineeringOriginalRequest,
    output: *mut NgOperationHandle,
) -> u32 {
    if output.is_null() || !output.is_aligned() {
        return NG_STATUS_INVALID_BUFFER;
    }
    // SAFETY: This call exclusively owns the actual output until it returns.
    unsafe { output.write(ptr::null_mut()) };
    let operation = request.operation;
    if operation.operation != NG_ENGINEERING_READ_ORIGINAL
        || !operation.input.bytes.is_absent()
        || operation.input.objects.iter().any(|item| !item.is_absent())
    {
        return NG_STATUS_INVALID_BUFFER;
    }
    // SAFETY: The installer retains this exact original reader throughout the dispatch.
    let Some(installed) = (unsafe { Endpoint::<Installed>::accepting(context) }) else {
        return NG_STATUS_RESOURCE_RETIRED;
    };
    if operation.key.generation != installed.generation.get() || request.max_bytes == 0 {
        return NG_STATUS_RESOURCE_RETIRED;
    }
    let Ok(max_bytes) = usize::try_from(request.max_bytes) else {
        return NG_STATUS_RESOURCE_LIMIT;
    };
    let accepted = catch_unwind(AssertUnwindSafe(|| {
        // SAFETY: The original caller lends its exact deadline synchronously.
        let deadline = match unsafe { request.deadline.read() } {
            Ok(Some(deadline)) if deadline > Instant::now() => deadline,
            Ok(Some(_)) => return NG_STATUS_EXPIRED,
            Ok(None) => return NG_STATUS_INVALID_BUFFER,
            Err(code) => return code,
        };
        let original = installed.original.clone();
        let sources = Arc::clone(&installed.originals);
        let digest = AssetDigest::from(request.digest);
        // SAFETY: The original host executor retains both request contexts before deferring.
        unsafe {
            operation::start(
                &installed.runtime,
                &installed.original,
                operation,
                output,
                AcknowledgementMode::Direct,
                move |input, cancel| async move {
                    drop(input);
                    let context = ReadContext {
                        deadline,
                        cancel: Default::default(),
                        max_bytes,
                        max_model_bytes: 0,
                    };
                    let signal = context.cancel.clone();
                    let result = tokio::select! {
                        biased;
                        _ = cancel.cancelled() => {
                            signal.cancel();
                            return Reply::status(NG_STATUS_CANCELLED);
                        }
                        result = sources.read(digest, context) => result,
                    };
                    match result {
                        Ok(source)
                            if source.digest == digest && source.bytes.len() <= max_bytes =>
                        {
                            engineering_original::offer(source, &original)
                                .unwrap_or_else(Reply::status)
                        }
                        Ok(_) => Reply::status(NG_STATUS_INVALID_BUFFER),
                        Err(error) => Reply::status(source_failure(error)),
                    }
                },
            )
        }
    }));
    accepted.unwrap_or(NG_STATUS_PLUGIN_FAILURE)
}

pub(crate) fn source_failure(error: DriverError) -> u32 {
    match error {
        DriverError::Timeout(_) => NG_STATUS_EXPIRED,
        DriverError::ServiceUnavailable => NG_STATUS_RESOURCE_RETIRED,
        DriverError::ValidationError(_) | DriverError::ConfigurationError(_) => {
            NG_STATUS_CONFIGURATION
        }
        DriverError::DataAdmission | DriverError::ResourceExhausted { .. } => {
            NG_STATUS_RESOURCE_LIMIT
        }
        _ => NG_STATUS_PLUGIN_FAILURE,
    }
}
