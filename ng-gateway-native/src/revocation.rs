//! Expose the original durable revocation authority to a verified native driver.

use crate::{budget::HostBudgetProvider, endpoint::Endpoint};
use ng_gateway_runtime::{
    admission::{ByteBudget, ByteLease, DataLease},
    allocation::Buffer,
};
use ng_gateway_sdk::{
    admission::ByteBudget as SdkBudget,
    error::DriverError,
    ffi::{
        abi::{
            NgCrlBatch, NgCrlGeneration, NgHostRevocationAuthority, NgHostRevocationRead,
            NgOperationHandle, NgRevocationAdmission, NG_CRL_GENERATION_SIZE, NG_REVOCATION_ADMIT,
            NG_STATUS_CONFIGURATION, NG_STATUS_EXPIRED, NG_STATUS_INVALID_BUFFER, NG_STATUS_OK,
            NG_STATUS_PLUGIN_FAILURE, NG_STATUS_RESOURCE_RETIRED, NG_STATUS_REVOCATION_CAPACITY,
            NG_STATUS_REVOCATION_VALIDATION,
        },
        operation::{self, AcknowledgementMode, Reply},
    },
    revocation::{Authority, Context, CrlGeneration},
};
use std::{
    ffi::c_void,
    io::{ErrorKind as StdErrorKind, Result as StdResult},
    mem::size_of,
    num::NonZeroU64,
    panic::{catch_unwind, AssertUnwindSafe},
    ptr, slice,
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc,
    },
};
use tokio::runtime::Handle;

struct Installed {
    generation: NonZeroU64,
    runtime: Handle,
    original: ByteBudget,
    operations: SdkBudget,
    authority: Arc<dyn Authority>,
}

static NEXT_GENERATION: AtomicU64 = AtomicU64::new(1);

/// Retain the host's original revocation authority and its actual executor.
pub struct RevocationProvider {
    endpoint: Endpoint<Installed>,
}

impl RevocationProvider {
    /// Admit the actual original callback before it can be published.
    pub fn new(
        original: &ByteBudget,
        runtime: Handle,
        authority: Arc<dyn Authority>,
    ) -> StdResult<Self> {
        let generation = NEXT_GENERATION
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |next| {
                next.checked_add(1)
            })
            .map_err(|_| StdErrorKind::OutOfMemory)?;
        let generation = NonZeroU64::new(generation).ok_or(StdErrorKind::OutOfMemory)?;
        let operations = HostBudgetProvider::retained_sdk(original)?;
        let endpoint = Endpoint::new(original, || Installed {
            generation,
            runtime,
            original: original.clone(),
            operations,
            authority,
        })?;
        Ok(Self { endpoint })
    }

    /// Borrow the original host for synchronous retention by the native driver.
    pub fn callbacks(&self) -> NgHostRevocationAuthority {
        NgHostRevocationAuthority {
            owner: self.endpoint.callbacks(),
            generation: self.endpoint.value().generation.get(),
            check: Some(check),
            admit: Some(admit),
            cancel: Some(operation::cancel),
            release: Some(operation::release),
        }
    }

    /// Lend the original floor for pre-installation comparisons only.
    pub fn comparison(&self) -> NgHostRevocationRead {
        NgHostRevocationRead {
            owner: self.endpoint.callbacks(),
            check: Some(check),
        }
    }
}

unsafe extern "C" fn check(context: *mut c_void, batch: NgCrlBatch) -> u32 {
    // SAFETY: The verified driver retains its exact installed original comparison context.
    let Some(installed) = (unsafe { Endpoint::<Installed>::accepting(context) }) else {
        return NG_STATUS_RESOURCE_RETIRED;
    };
    let Ok(count) = usize::try_from(batch.count) else {
        return NG_STATUS_REVOCATION_CAPACITY;
    };
    if count > isize::MAX as usize / size_of::<NgCrlGeneration>() {
        return NG_STATUS_INVALID_BUFFER;
    }
    let result = catch_unwind(AssertUnwindSafe(|| {
        let mut decoded = Buffer::try_with_capacity(&installed.original, count)
            .map_err(|_| NG_STATUS_REVOCATION_CAPACITY)?;
        if count != 0 {
            if batch.generations.is_null() || !batch.generations.is_aligned() {
                return Err(NG_STATUS_INVALID_BUFFER);
            }
            // SAFETY: The native driver borrows its entire validated range through this call.
            let offered = unsafe { slice::from_raw_parts(batch.generations, count) };
            for raw in offered {
                let generation = CrlGeneration::try_from(raw)?;
                decoded
                    .try_push_with(|| generation)
                    .map_err(|_| NG_STATUS_REVOCATION_CAPACITY)?;
            }
        }
        installed.authority.check(&decoded).map_err(reject)
    }));
    match result {
        Ok(Ok(())) => NG_STATUS_OK,
        Ok(Err(status)) => status,
        Err(_) => NG_STATUS_PLUGIN_FAILURE,
    }
}

unsafe extern "C" fn admit(
    context: *mut c_void,
    request: NgRevocationAdmission,
    output: *mut NgOperationHandle,
) -> u32 {
    if output.is_null() || !output.is_aligned() {
        return NG_STATUS_INVALID_BUFFER;
    }
    // SAFETY: The verified caller owns the exclusive result through this dispatch.
    unsafe { output.write(ptr::null_mut()) };
    if request.operation.operation != NG_REVOCATION_ADMIT
        || request
            .operation
            .input
            .objects
            .iter()
            .any(|object| !object.is_absent())
    {
        return NG_STATUS_INVALID_BUFFER;
    }
    // SAFETY: The driver retains the installed original authority through dispatch.
    let Some(installed) = (unsafe { Endpoint::<Installed>::accepting(context) }) else {
        return NG_STATUS_RESOURCE_RETIRED;
    };
    if request.operation.key.generation != installed.generation.get() {
        return NG_STATUS_RESOURCE_RETIRED;
    }
    let started = catch_unwind(AssertUnwindSafe(|| {
        // SAFETY: The original deadline is lent by the caller through synchronous dispatch.
        let deadline = match unsafe { request.deadline.read() } {
            Ok(Some(deadline)) => deadline,
            Ok(None) => return NG_STATUS_INVALID_BUFFER,
            Err(code) => return code,
        };
        let authority = Arc::clone(&installed.authority);
        let original = installed.original.clone();
        // SAFETY: The caller retains input and terminal contexts through the initial retain.
        unsafe {
            operation::start(
                &installed.runtime,
                &installed.operations,
                request.operation,
                output,
                AcknowledgementMode::Direct,
                move |input, cancellation| async move {
                    let receiving = DataLease::from(ByteLease::new(original.clone()));
                    let evidence = match decode(input.bytes(), &receiving) {
                        Ok(evidence) => evidence,
                        Err(code) => return Reply::status(code),
                    };
                    drop(input);
                    let context = Context::new(deadline);
                    let admitted = tokio::select! {
                        biased;
                        _ = cancellation.cancelled() => {
                            context.cancel.cancel();
                            return Reply::status(NG_STATUS_RESOURCE_RETIRED);
                        }
                        result = authority.admit(evidence, context.clone()) => result,
                    };
                    Reply::status(admitted.map_or_else(reject, |()| NG_STATUS_OK))
                },
            )
        }
    }));
    started.unwrap_or(NG_STATUS_PLUGIN_FAILURE)
}

fn decode(bytes: &[u8], receiving: &DataLease) -> Result<Vec<CrlGeneration>, u32> {
    let (packed, trailing) = bytes.as_chunks::<NG_CRL_GENERATION_SIZE>();
    if !trailing.is_empty() {
        return Err(NG_STATUS_INVALID_BUFFER);
    }
    let mut decoded = Buffer::try_with_capacity(receiving.budget(), packed.len())
        .map_err(|_| NG_STATUS_REVOCATION_CAPACITY)?;
    for record in packed {
        let record = NgCrlGeneration::try_from(record.as_slice())?;
        let generation = CrlGeneration::try_from(&record)?;
        decoded
            .try_push_with(|| generation)
            .map_err(|_| NG_STATUS_REVOCATION_CAPACITY)?;
    }
    decoded
        .transfer(receiving)
        .map_err(|_| NG_STATUS_REVOCATION_CAPACITY)
}

fn reject(error: DriverError) -> u32 {
    match error {
        DriverError::ValidationError(_) => NG_STATUS_REVOCATION_VALIDATION,
        DriverError::ConfigurationError(_) => NG_STATUS_CONFIGURATION,
        DriverError::ResourceExhausted { .. } | DriverError::DataAdmission => {
            NG_STATUS_REVOCATION_CAPACITY
        }
        DriverError::Timeout(_) => NG_STATUS_EXPIRED,
        _ => NG_STATUS_PLUGIN_FAILURE,
    }
}
