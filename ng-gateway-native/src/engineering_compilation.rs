//! Admit the exact issuing-image job on the original bounded engineering worker.

use crate::{
    budget::HostBudgetProvider, endpoint::Endpoint, plugin_identity::resident::ResidentImage,
};

use ng_gateway_runtime::admission::ByteBudget;
use ng_gateway_sdk::{
    admission::ByteBudget as SdkBudget,
    engineering::Originals,
    ffi::{
        abi::{
            NgEngineeringCompileJob, NgEngineeringCompileRequest, NgHostEngineeringCompiler,
            NgOperationHandle, NG_ENGINEERING_COMPILE, NG_STATUS_CANCELLED, NG_STATUS_EXPIRED,
            NG_STATUS_INVALID_BUFFER, NG_STATUS_PLUGIN_FAILURE, NG_STATUS_RESOURCE_RETIRED,
        },
        engineering_compilation::{self, job::ForeignCompilation},
        object,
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
    image: Option<Arc<ResidentImage>>,
    runtime: Handle,
    original: SdkBudget,
    generation: NonZeroU64,
}

/// Scope original compilation admission to one resident image or the linked SDK.
pub struct EngineeringCompilerProvider {
    endpoint: Endpoint<Installed>,
}

impl EngineeringCompilerProvider {
    /// Publish the original worker and verify native callback origins before retaining them.
    pub fn new(
        original: &ByteBudget,
        runtime: Handle,
        generation: NonZeroU64,
        originals: Arc<dyn Originals>,
        image: Option<Arc<ResidentImage>>,
    ) -> StdResult<Self> {
        let operations = HostBudgetProvider::retained_sdk(original)?;
        let endpoint = Endpoint::new(original, || Installed {
            originals,
            image,
            runtime,
            original: operations,
            generation,
        })?;
        Ok(Self { endpoint })
    }

    /// Borrow the exact original compilation scope for installation.
    pub fn callbacks(&self) -> NgHostEngineeringCompiler {
        NgHostEngineeringCompiler {
            owner: self.endpoint.callbacks(),
            generation: self.endpoint.value().generation.get(),
            start: Some(start),
            cancel: Some(operation::cancel),
            release: Some(operation::release),
            claim: Some(engineering_compilation::claim),
            release_result: Some(object::release),
        }
    }

    /// Refuse new jobs while keeping admitted work and results with their original owners.
    pub fn close(&self) {
        self.endpoint.close();
    }
}

impl Installed {
    fn recognizes(&self, job: &NgEngineeringCompileJob) -> bool {
        let (Some(retain), Some(release), Some(execute), Some(release_artifact)) = (
            job.owner.retain,
            job.owner.release,
            job.execute,
            job.release_artifact,
        ) else {
            return false;
        };
        if job.owner.context.is_null() {
            return false;
        }
        match &self.image {
            Some(image) => [
                retain as *const c_void,
                release as *const c_void,
                execute as *const c_void,
                release_artifact as *const c_void,
            ]
            .into_iter()
            .all(|address| image.verify_address(address).is_ok()),
            None => ForeignCompilation::is_linked(job),
        }
    }
}

unsafe extern "C" fn start(
    context: *mut c_void,
    request: NgEngineeringCompileRequest,
    output: *mut NgOperationHandle,
) -> u32 {
    if output.is_null() || !output.is_aligned() {
        return NG_STATUS_INVALID_BUFFER;
    }
    // SAFETY: The original caller lends its exclusive operation output.
    unsafe { output.write(ptr::null_mut()) };
    let operation = request.operation;
    if operation.operation != NG_ENGINEERING_COMPILE
        || !operation.input.bytes.is_absent()
        || operation
            .input
            .objects
            .iter()
            .any(|object| !object.is_absent())
    {
        return NG_STATUS_INVALID_BUFFER;
    }
    // SAFETY: The originating guest keeps its exact original compiler scope retained.
    let Some(installed) = (unsafe { Endpoint::<Installed>::accepting(context) }) else {
        return NG_STATUS_RESOURCE_RETIRED;
    };
    if operation.key.generation != installed.generation.get() {
        return NG_STATUS_RESOURCE_RETIRED;
    }
    let accepted = catch_unwind(AssertUnwindSafe(|| {
        if !installed.recognizes(&request.job) {
            return NG_STATUS_INVALID_BUFFER;
        }
        // SAFETY: The exact original caller lends the absolute deadline during this dispatch.
        let deadline = match unsafe { request.deadline.read() } {
            Ok(Some(deadline)) if deadline > Instant::now() => deadline,
            Ok(Some(_)) => return NG_STATUS_EXPIRED,
            Ok(None) => return NG_STATUS_INVALID_BUFFER,
            Err(status) => return status,
        };
        let image = installed
            .image
            .as_ref()
            .map(|image| Arc::clone(image) as Arc<dyn Send + Sync>);
        // SAFETY: Both callback provenance and retained context are verified for the installing owner.
        let job = match unsafe { ForeignCompilation::from_abi(request.job, image) } {
            Ok(job) => job,
            Err(status) => return status,
        };
        let originals = Arc::clone(&installed.originals);
        let original = installed.original.clone();
        // SAFETY: This accepted worker retains the request, reply and original job through admission.
        unsafe {
            operation::start(
                &installed.runtime,
                &installed.original,
                operation,
                output,
                AcknowledgementMode::Direct,
                move |input, cancel| async move {
                    drop(input);
                    let result = tokio::select! {
                        biased;
                        // Dropping the observer future forwards cancellation to the original owner.
                        _ = cancel.cancelled() => return Reply::status(NG_STATUS_CANCELLED),
                        result = originals.compile(Box::new(job), deadline, Default::default()) => result,
                    };
                    match result {
                        Ok(result) => engineering_compilation::offer(result, &original)
                            .unwrap_or_else(Reply::status),
                        Err(error) => Reply::status(engineering_compilation::compile_status(error)),
                    }
                },
            )
        }
    }));
    accepted.unwrap_or(NG_STATUS_PLUGIN_FAILURE)
}
