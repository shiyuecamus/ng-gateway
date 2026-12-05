//! Serve verified original model inputs and their installed parser bounds.

use crate::{budget::HostBudgetProvider, endpoint::Endpoint, engineering_original::source_failure};

use ng_gateway_runtime::admission::ByteBudget;
use ng_gateway_sdk::{
    admission::ByteBudget as SdkBudget,
    engineering::{AssetDigest, Originals, ReadContext},
    ffi::{
        abi::{
            NgEngineeringModelInputRequest, NgHostEngineeringModelInputs, NgOperationHandle,
            NG_ENGINEERING_READ_MODEL_INPUT, NG_STATUS_CANCELLED, NG_STATUS_EXPIRED,
            NG_STATUS_INVALID_BUFFER, NG_STATUS_PLUGIN_FAILURE, NG_STATUS_RESOURCE_LIMIT,
            NG_STATUS_RESOURCE_RETIRED,
        },
        engineering_model, object,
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
    sources: Arc<dyn Originals>,
    runtime: Handle,
    original: SdkBudget,
    generation: NonZeroU64,
}

/// One installed host verifier and original-byte owner.
pub struct EngineeringModelInputProvider {
    endpoint: Endpoint<Installed>,
}

impl EngineeringModelInputProvider {
    /// Admit the original source authority before exposing any callback.
    pub fn new(
        original: &ByteBudget,
        runtime: Handle,
        generation: NonZeroU64,
        sources: Arc<dyn Originals>,
    ) -> StdResult<Self> {
        let operations = HostBudgetProvider::retained_sdk(original)?;
        let endpoint = Endpoint::new(original, || Installed {
            sources,
            runtime,
            original: operations,
            generation,
        })?;
        Ok(Self { endpoint })
    }

    /// Publish the original source verifier during native installation.
    pub fn callbacks(&self) -> NgHostEngineeringModelInputs {
        NgHostEngineeringModelInputs {
            owner: self.endpoint.callbacks(),
            generation: self.endpoint.value().generation.get(),
            read: Some(read),
            cancel: Some(operation::cancel),
            release: Some(operation::release),
            view: Some(engineering_model::view),
            release_input: Some(object::release),
        }
    }
}

unsafe extern "C" fn read(
    context: *mut c_void,
    request: NgEngineeringModelInputRequest,
    output: *mut NgOperationHandle,
) -> u32 {
    if output.is_null() || !output.is_aligned() {
        return NG_STATUS_INVALID_BUFFER;
    }
    // SAFETY: The original caller exclusively lends the operation output.
    unsafe { output.write(ptr::null_mut()) };
    let operation = request.operation;
    if operation.operation != NG_ENGINEERING_READ_MODEL_INPUT
        || !operation.input.bytes.is_absent()
        || operation
            .input
            .objects
            .iter()
            .any(|object| !object.is_absent())
    {
        return NG_STATUS_INVALID_BUFFER;
    }
    // SAFETY: The caller retains the exact installed source verifier.
    let Some(installed) = (unsafe { Endpoint::<Installed>::accepting(context) }) else {
        return NG_STATUS_RESOURCE_RETIRED;
    };
    if operation.key.generation != installed.generation.get() {
        return NG_STATUS_RESOURCE_RETIRED;
    }
    let (Ok(max_bytes), Ok(max_model_bytes)) = (
        usize::try_from(request.max_bytes),
        usize::try_from(request.max_model_bytes),
    ) else {
        return NG_STATUS_RESOURCE_LIMIT;
    };
    if max_bytes == 0 || max_model_bytes == 0 {
        return NG_STATUS_RESOURCE_LIMIT;
    }
    let accepted = catch_unwind(AssertUnwindSafe(|| {
        // SAFETY: The original caller keeps this exact deadline authority live through dispatch.
        let deadline = match unsafe { request.deadline.read() } {
            Ok(Some(deadline)) if deadline > Instant::now() => deadline,
            Ok(Some(_)) => return NG_STATUS_EXPIRED,
            Ok(None) => return NG_STATUS_INVALID_BUFFER,
            Err(code) => return code,
        };
        let digest = AssetDigest::from(request.digest);
        let sources = Arc::clone(&installed.sources);
        let original = installed.original.clone();
        // SAFETY: The installed owner retains both callback contexts before deferring.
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
                        max_model_bytes,
                    };
                    let result = tokio::select! {
                        biased;
                        _ = cancel.cancelled() => return Reply::status(NG_STATUS_CANCELLED),
                        result = sources.model_input(digest, context) => result,
                    };
                    match result {
                        Ok(input)
                            if input.source.digest == digest
                                && input.source.bytes.len() <= max_bytes
                                && input.bounds.max_model_bytes() <= max_model_bytes as u64 =>
                        {
                            engineering_model::offer(input, &original).unwrap_or_else(Reply::status)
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
