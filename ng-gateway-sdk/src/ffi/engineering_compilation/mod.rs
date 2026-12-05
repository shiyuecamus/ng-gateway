//! Submit a native CPU job to the original host and claim its result in the issuing image.

use tokio::time;
pub mod job;

use super::{
    abi::{
        NgDeadline, NgEngineeringCompilationReceipt, NgEngineeringCompileRequest,
        NgHostEngineeringCompiler, NgNativeObject, NgOperationHandle, NgOperationKey,
        NG_ENGINEERING_COMPILE, NG_OBJECT_ENGINEERING_ARTIFACT, NG_OBJECT_ENGINEERING_COMPILATION,
        NG_STATUS_CANCELLED, NG_STATUS_CONFIGURATION, NG_STATUS_EXPIRED, NG_STATUS_INVALID_BUFFER,
        NG_STATUS_OK, NG_STATUS_PLUGIN_FAILURE, NG_STATUS_RESOURCE_LIMIT,
        NG_STATUS_RESOURCE_RETIRED,
    },
    client::{Call, Controls, Expectation, ReleaseObject},
    object::OfferedObject,
    operation::{Reply, Retained},
    owned,
};
use crate::{
    admission::ByteBudget,
    allocation::Shared,
    engineering::{Artifact, Compilation, CompilationOutput},
    error::{DriverError, DriverResult},
    ffi::owned::Prepared,
};

use bytes::Bytes;
use job::{ForeignArtifact, JobProvider};
use std::{
    ffi::c_void,
    mem::MaybeUninit,
    num::NonZeroU64,
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc,
    },
    time::{Duration, Instant},
};
use tokio_util::sync::CancellationToken;

type Start =
    unsafe extern "C" fn(*mut c_void, NgEngineeringCompileRequest, *mut NgOperationHandle) -> u32;
type Claim = unsafe extern "C" fn(NgNativeObject, *mut NgEngineeringCompilationReceipt) -> u32;

/// One original engineering compiler and its actual result reservations.
pub struct NativeEngineeringCompiler {
    owner: Retained,
    start: Start,
    claim: Claim,
    controls: Controls,
    release_result: ReleaseObject,
    generation: NonZeroU64,
    next: AtomicU64,
    original: ByteBudget,
}

impl NativeEngineeringCompiler {
    /// Retain the original host compiler.
    ///
    /// # Safety
    /// The complete host table stays published through the initial retain.
    pub unsafe fn from_abi(
        raw: NgHostEngineeringCompiler,
        original: &ByteBudget,
    ) -> Result<Self, u32> {
        let (
            Some(start),
            Some(claim),
            Some(cancel),
            Some(release),
            Some(release_result),
            Some(generation),
        ) = (
            raw.start,
            raw.claim,
            raw.cancel,
            raw.release,
            raw.release_result,
            NonZeroU64::new(raw.generation),
        )
        else {
            return Err(NG_STATUS_INVALID_BUFFER);
        };
        // SAFETY: The installing host retains the exact original engineering context.
        let owner = unsafe { Retained::open(raw.owner) }?;
        Ok(Self {
            owner,
            start,
            claim,
            controls: Controls { cancel, release },
            release_result,
            generation,
            next: AtomicU64::new(1),
            original: original.clone(),
        })
    }

    /// Keep the original worker admitted after its observer leaves and claim its result at most once.
    pub async fn compile(
        &self,
        work: Box<dyn Compilation>,
        deadline: Instant,
        cancel: CancellationToken,
    ) -> DriverResult<Arc<CompilationOutput>> {
        check(deadline, &cancel)?;
        let job = JobProvider::new(&self.original, work).map_err(|_| DriverError::DataAdmission)?;
        let id = self
            .next
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |id| id.checked_add(1))
            .map_err(|_| DriverError::DataAdmission)?;
        let key = NgOperationKey {
            id,
            generation: self.generation.get(),
        };
        let request = Call::dispatch(
            &self.original,
            key,
            NG_ENGINEERING_COMPILE,
            Bytes::new(),
            self.controls,
            Expectation::Object {
                kind: NG_OBJECT_ENGINEERING_COMPILATION,
                release: self.release_result,
            },
            |operation, output| {
                // SAFETY: The original job, host compiler and exclusive operation output remain published.
                unsafe {
                    (self.start)(
                        self.owner.context(),
                        NgEngineeringCompileRequest {
                            operation,
                            deadline: NgDeadline::borrow(Some(&deadline)),
                            job: job.callbacks(),
                        },
                        output,
                    )
                }
            },
        )
        .map_err(compile_error)?;
        let response = tokio::select! {
            biased;
            _ = cancel.cancelled() => return Err(DriverError::ServiceUnavailable),
            _ = time::sleep_until(deadline.into()) => return Err(DriverError::Timeout(Duration::ZERO)),
            response = request.object() => response.map_err(compile_error)?,
        };
        check(deadline, &cancel)?;
        let current =
            Shared::try_new(&self.original, || response).map_err(|_| DriverError::DataAdmission)?;
        let mut output = MaybeUninit::<NgEngineeringCompilationReceipt>::zeroed();
        // SAFETY: The response lease retains the exact original host result through its exclusive claim.
        let status = unsafe { (self.claim)(current.borrow(), output.as_mut_ptr()) };
        if status != NG_STATUS_OK {
            return Err(compile_error(status));
        }
        // SAFETY: The fixed C result contains zero-valid integer and pointer fields.
        let result = unsafe { output.assume_init() };
        if result.artifact.kind != NG_OBJECT_ENGINEERING_ARTIFACT || result.artifact.reserved != 0 {
            return Err(compile_error(NG_STATUS_INVALID_BUFFER));
        }
        // SAFETY: The original host transfers the unique local artifact created by this issuing job.
        let (value, control) = unsafe { owned::take::<Box<dyn Artifact>>(result.artifact.handle) }
            .ok_or_else(|| compile_error(NG_STATUS_INVALID_BUFFER))?;
        drop(control);
        let bytes =
            usize::try_from(result.reserved_bytes).map_err(|_| DriverError::DataAdmission)?;
        if bytes == 0 {
            return Err(compile_error(NG_STATUS_INVALID_BUFFER));
        }
        check(deadline, &cancel)?;
        Ok(Arc::new(CompilationOutput::with_native(
            value, bytes, current,
        )))
    }
}

/// Offer the original host result while its actual engineering reservation remains held.
pub fn offer(result: Arc<CompilationOutput>, original: &ByteBudget) -> Result<Reply, u32> {
    if result.value::<ForeignArtifact>().is_none() {
        return Err(NG_STATUS_INVALID_BUFFER);
    }
    let storage =
        Prepared::<Arc<CompilationOutput>>::new(original).map_err(|_| NG_STATUS_RESOURCE_LIMIT)?;
    Ok(Reply::offered(OfferedObject::compilation(storage, result)))
}

/// Transfer the original artifact once while keeping its host reservation within the reply.
///
/// # Safety
/// The caller retains this exact host-issued result and lends an exclusive output.
pub unsafe extern "C" fn claim(
    raw: NgNativeObject,
    output: *mut NgEngineeringCompilationReceipt,
) -> u32 {
    if raw.kind != NG_OBJECT_ENGINEERING_COMPILATION
        || raw.reserved != 0
        || output.is_null()
        || !output.is_aligned()
    {
        return NG_STATUS_INVALID_BUFFER;
    }
    // SAFETY: The original request retains the exact published host result while claiming.
    let Some(result) = (unsafe { owned::borrow::<Arc<CompilationOutput>>(raw.handle) }) else {
        return NG_STATUS_INVALID_BUFFER;
    };
    let Some(artifact) = result.value::<ForeignArtifact>() else {
        return NG_STATUS_INVALID_BUFFER;
    };
    let Some(value) = artifact.take() else {
        return NG_STATUS_RESOURCE_RETIRED;
    };
    // SAFETY: Only this borrower holds the whole output, and the value's ownership transfers once.
    unsafe {
        output.write(NgEngineeringCompilationReceipt {
            artifact: value,
            reserved_bytes: result.reserved_bytes as u64,
        })
    };
    NG_STATUS_OK
}

fn check(deadline: Instant, cancel: &CancellationToken) -> DriverResult<()> {
    if cancel.is_cancelled() {
        return Err(DriverError::ServiceUnavailable);
    }
    if Instant::now() >= deadline {
        return Err(DriverError::Timeout(Duration::ZERO));
    }
    Ok(())
}

/// Encode an original compilation failure without exposing native error layout.
pub fn compile_status(error: DriverError) -> u32 {
    match error {
        DriverError::Timeout(_) => NG_STATUS_EXPIRED,
        DriverError::ServiceUnavailable => NG_STATUS_RESOURCE_RETIRED,
        DriverError::DataAdmission | DriverError::ResourceExhausted { .. } => {
            NG_STATUS_RESOURCE_LIMIT
        }
        DriverError::ValidationError(_) | DriverError::ConfigurationError(_) => {
            NG_STATUS_CONFIGURATION
        }
        _ => NG_STATUS_PLUGIN_FAILURE,
    }
}

fn compile_error(status: u32) -> DriverError {
    match status {
        NG_STATUS_EXPIRED => DriverError::Timeout(Duration::ZERO),
        NG_STATUS_CANCELLED | NG_STATUS_RESOURCE_RETIRED => DriverError::ServiceUnavailable,
        NG_STATUS_RESOURCE_LIMIT => DriverError::ResourceExhausted {
            resource: "original engineering compile admission".into(),
        },
        NG_STATUS_CONFIGURATION | NG_STATUS_INVALID_BUFFER => {
            DriverError::ValidationError("original engineering compile scope refused".into())
        }
        _ => DriverError::ExecutionError("original native engineering compilation failed".into()),
    }
}
