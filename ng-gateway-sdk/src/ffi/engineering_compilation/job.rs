//! Execute the original job through a host-borrowed synchronous scope.

use super::{compile_error, compile_status};
use crate::{
    admission::ByteBudget,
    engineering::{Artifact, Compilation, CompilationValue, CompileContext},
    error::{DriverError, DriverResult},
    ffi::{
        abi::{
            NgDeadline, NgEngineeringCompilationValue, NgEngineeringCompileContext,
            NgEngineeringCompileJob, NgNativeObject, NG_OBJECT_ENGINEERING_ARTIFACT,
            NG_STATUS_EXPIRED, NG_STATUS_INVALID_BUFFER, NG_STATUS_OK, NG_STATUS_PLUGIN_FAILURE,
            NG_STATUS_RESOURCE_LIMIT, NG_STATUS_RESOURCE_RETIRED,
        },
        client::ReleaseObject,
        lease::Endpoint,
        object,
        operation::Retained,
        owned::Prepared,
    },
};

use maitake_sync::{blocking::Mutex, spin::Spinlock};
use std::{
    ffi::c_void,
    io::Result as StdResult,
    mem::{self, MaybeUninit},
    panic::{catch_unwind, AssertUnwindSafe},
    ptr,
    sync::Arc,
    time::Instant,
};

type Execute = unsafe extern "C" fn(
    *mut c_void,
    NgEngineeringCompileContext,
    *mut NgEngineeringCompilationValue,
) -> u32;

struct Pending {
    compiler: Mutex<Option<Box<dyn Compilation>>, Spinlock>,
    original: ByteBudget,
    bytes: usize,
    work: usize,
}

pub(super) struct JobProvider(Endpoint<Pending>);

impl JobProvider {
    pub(super) fn new(original: &ByteBudget, compiler: Box<dyn Compilation>) -> StdResult<Self> {
        let bytes = compiler.max_bytes();
        let work = compiler.max_work();
        let endpoint = Endpoint::new(original, || Pending {
            compiler: Mutex::new_with_raw_mutex(Some(compiler), Spinlock::new()),
            original: original.clone(),
            bytes,
            work,
        })?;
        Ok(Self(endpoint))
    }

    pub(super) fn callbacks(&self) -> NgEngineeringCompileJob {
        NgEngineeringCompileJob {
            owner: self.0.callbacks(),
            max_bytes: self.0.value().bytes as u64,
            max_work: self.0.value().work as u64,
            execute: Some(execute),
            release_artifact: Some(object::release),
        }
    }
}

/// Host-local orchestration for an original job whose code and output remain native.
pub struct ForeignCompilation {
    owner: Retained,
    execute: Execute,
    release_artifact: ReleaseObject,
    max_bytes: usize,
    max_work: usize,
    image: Option<Arc<dyn Send + Sync>>,
}

impl ForeignCompilation {
    /// Recognize the linked SDK's own job callbacks for host-built callers.
    pub fn is_linked(raw: &NgEngineeringCompileJob) -> bool {
        raw.execute
            .is_some_and(|callback| ptr::fn_addr_eq(callback, execute as Execute))
            && raw
                .release_artifact
                .is_some_and(|callback| ptr::fn_addr_eq(callback, object::release as ReleaseObject))
    }

    /// Retain the verified original job for the host's actual admitted worker.
    ///
    /// # Safety
    /// The verified issuing image retains these exact callbacks and context through retain.
    pub unsafe fn from_abi(
        raw: NgEngineeringCompileJob,
        image: Option<Arc<dyn Send + Sync>>,
    ) -> Result<Self, u32> {
        let (Some(execute), Some(release_artifact)) = (raw.execute, raw.release_artifact) else {
            return Err(NG_STATUS_INVALID_BUFFER);
        };
        let max_bytes = usize::try_from(raw.max_bytes).map_err(|_| NG_STATUS_RESOURCE_LIMIT)?;
        let max_work = usize::try_from(raw.max_work).map_err(|_| NG_STATUS_RESOURCE_LIMIT)?;
        if max_bytes == 0 || max_work == 0 {
            return Err(NG_STATUS_RESOURCE_LIMIT);
        }
        // SAFETY: The verified caller publishes the exact original job context during retention.
        let owner = unsafe { Retained::open(raw.owner) }?;
        Ok(Self {
            owner,
            execute,
            release_artifact,
            max_bytes,
            max_work,
            image,
        })
    }
}

impl Compilation for ForeignCompilation {
    fn max_bytes(&self) -> usize {
        self.max_bytes
    }

    fn max_work(&self) -> usize {
        self.max_work
    }

    fn execute(self: Box<Self>, context: CompileContext<'_>) -> DriverResult<CompilationValue> {
        context.check()?;
        let mut output = MaybeUninit::<NgEngineeringCompilationValue>::zeroed();
        // SAFETY: The original retained job borrows this exact synchronous scope and exclusive output.
        let status = unsafe {
            (self.execute)(
                self.owner.context(),
                NgEngineeringCompileContext {
                    deadline: NgDeadline::borrow(Some(&context.deadline)),
                    cancellation_context: ptr::from_ref(&context).cast(),
                    cancelled: Some(cancelled),
                    max_bytes: context.max_bytes as u64,
                    max_work: context.max_work as u64,
                },
                output.as_mut_ptr(),
            )
        };
        if status != NG_STATUS_OK {
            return Err(compile_error(status));
        }
        // SAFETY: This fixed C result uses only zero-valid pointer and integer fields.
        let result = unsafe { output.assume_init() };
        if result.artifact.kind != NG_OBJECT_ENGINEERING_ARTIFACT
            || result.artifact.reserved != 0
            || result.artifact.handle.is_null()
        {
            return Err(compile_error(NG_STATUS_INVALID_BUFFER));
        }
        let native = NativeArtifact {
            raw: result.artifact,
            release: self.release_artifact,
            _image: self.image.clone(),
        };
        let retained_bytes =
            usize::try_from(result.retained_bytes).map_err(|_| DriverError::DataAdmission)?;
        if retained_bytes == 0 || retained_bytes > context.max_bytes {
            return Err(compile_error(NG_STATUS_RESOURCE_LIMIT));
        }
        context.check()?;
        Ok(CompilationValue {
            value: Box::new(ForeignArtifact(Mutex::new_with_raw_mutex(
                Some(native),
                Spinlock::new(),
            ))),
            retained_bytes,
        })
    }
}

pub(super) struct ForeignArtifact(Mutex<Option<NativeArtifact>, Spinlock>);

impl ForeignArtifact {
    pub(super) fn take(&self) -> Option<NgNativeObject> {
        let mut actual = self.0.lock().take()?;
        Some(mem::replace(&mut actual.raw, NgNativeObject::absent()))
    }
}

struct NativeArtifact {
    raw: NgNativeObject,
    release: ReleaseObject,
    _image: Option<Arc<dyn Send + Sync>>,
}

// SAFETY: The issuing image allows retirement of the unique artifact on the original host worker.
unsafe impl Send for NativeArtifact {}

impl Drop for NativeArtifact {
    fn drop(&mut self) {
        if !self.raw.is_absent() {
            // SAFETY: This is the unique unclaimed artifact and the original issuing release.
            let status = unsafe { (self.release)(self.raw) };
            if status != NG_STATUS_OK {
                tracing::error!(
                    status,
                    "original native compilation artifact release refused"
                );
            }
        }
    }
}

unsafe extern "C" fn cancelled(raw: *const c_void) -> u32 {
    // SAFETY: The worker retains the exact caller's borrowed compile context through the synchronous job.
    let Some(scope) = (unsafe { raw.cast::<CompileContext<'_>>().as_ref() }) else {
        return 1;
    };
    catch_unwind(AssertUnwindSafe(|| u32::from(scope.is_cancelled()))).unwrap_or(1)
}

unsafe extern "C" fn execute(
    raw: *mut c_void,
    context: NgEngineeringCompileContext,
    output: *mut NgEngineeringCompilationValue,
) -> u32 {
    if output.is_null() || !output.is_aligned() {
        return NG_STATUS_INVALID_BUFFER;
    }
    // SAFETY: The host lends the complete result exclusively through execution.
    unsafe {
        output.write(NgEngineeringCompilationValue {
            artifact: NgNativeObject::absent(),
            retained_bytes: 0,
        })
    };
    // SAFETY: The accepted host job retains its exact original native publication.
    let Some(pending) = (unsafe { Endpoint::<Pending>::retained(raw) }) else {
        return NG_STATUS_RESOURCE_RETIRED;
    };
    if context.max_bytes != pending.bytes as u64
        || context.max_work != pending.work as u64
        || context.cancellation_context.is_null()
    {
        return NG_STATUS_INVALID_BUFFER;
    }
    let Some(cancelled) = context.cancelled else {
        return NG_STATUS_INVALID_BUFFER;
    };
    let result = catch_unwind(AssertUnwindSafe(|| {
        // SAFETY: The original admitted worker lends a synchronous absolute deadline.
        let deadline = unsafe { context.deadline.read() }?.ok_or(NG_STATUS_INVALID_BUFFER)?;
        if Instant::now() >= deadline {
            return Err(NG_STATUS_EXPIRED);
        }
        // The synchronous job cannot retain the borrowed cancellation outside this scope.
        // SAFETY: The job borrows the callback and cancellation context only for this synchronous call.
        let cancelled = || unsafe { cancelled(context.cancellation_context) != 0 };
        let scope = CompileContext::new(deadline, pending.bytes, pending.work, &cancelled);
        scope.check().map_err(compile_status)?;
        let storage = Prepared::<Box<dyn Artifact>>::new(&pending.original)
            .map_err(|_| NG_STATUS_RESOURCE_LIMIT)?;
        let compiler = pending
            .compiler
            .lock()
            .take()
            .ok_or(NG_STATUS_RESOURCE_RETIRED)?;
        let value = compiler.execute(scope).map_err(compile_status)?;
        if value.retained_bytes == 0 || value.retained_bytes > pending.bytes {
            return Err(NG_STATUS_RESOURCE_LIMIT);
        }
        Ok(NgEngineeringCompilationValue {
            artifact: NgNativeObject {
                handle: storage.publish(value.value),
                kind: NG_OBJECT_ENGINEERING_ARTIFACT,
                reserved: 0,
            },
            retained_bytes: value.retained_bytes as u64,
        })
    }));
    match result {
        Ok(Ok(value)) => {
            // SAFETY: The original host still exclusively lends the initialized result.
            unsafe { output.write(value) };
            NG_STATUS_OK
        }
        Ok(Err(code)) => code,
        Err(_) => NG_STATUS_PLUGIN_FAILURE,
    }
}
