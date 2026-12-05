//! Retain the host engineering original and its committed role through the last byte alias.

use tokio::time;
mod provenance;

use super::{
    abi::{
        NgDeadline, NgEngineeringOriginalRequest, NgEngineeringOriginalView,
        NgHostEngineeringOriginals, NgNativeObject, NgOperationHandle, NgOperationKey,
        NG_ENGINEERING_READ_ORIGINAL, NG_OBJECT_ENGINEERING_ORIGINAL, NG_STATUS_CANCELLED,
        NG_STATUS_CONFIGURATION, NG_STATUS_EXPIRED, NG_STATUS_INVALID_BUFFER, NG_STATUS_OK,
        NG_STATUS_RESOURCE_LIMIT, NG_STATUS_RESOURCE_RETIRED,
    },
    client::{ByteExtent, Call, Controls, Expectation, ReleaseObject},
    object::OfferedObject,
    operation::{Reply, Retained},
    owned,
};
use crate::{
    admission::ByteBudget,
    engineering::{AssetDigest, Original, ReadContext},
    error::{DriverError, DriverResult},
    ffi::owned::Prepared,
};

use bytes::Bytes;
use std::{
    ffi::c_void,
    mem::MaybeUninit,
    num::NonZeroU64,
    sync::atomic::{AtomicU64, Ordering},
    time::{Duration, Instant},
};

type Read =
    unsafe extern "C" fn(*mut c_void, NgEngineeringOriginalRequest, *mut NgOperationHandle) -> u32;
type View = unsafe extern "C" fn(NgNativeObject, *mut NgEngineeringOriginalView) -> u32;

/// One installed original-store reader. Graph construction has separate admission.
pub struct NativeEngineeringOriginals {
    owner: Retained,
    read: Read,
    view: View,
    controls: Controls,
    release_original: ReleaseObject,
    generation: NonZeroU64,
    next: AtomicU64,
    original: ByteBudget,
}

impl NativeEngineeringOriginals {
    /// Retain the exact installed reader and allocation domain.
    ///
    /// # Safety
    /// The complete host-issued callback table is published through installation.
    pub unsafe fn from_abi(
        raw: NgHostEngineeringOriginals,
        original: &ByteBudget,
    ) -> Result<Self, u32> {
        let (
            Some(read),
            Some(view),
            Some(cancel),
            Some(release),
            Some(release_original),
            Some(generation),
        ) = (
            raw.read,
            raw.view,
            raw.cancel,
            raw.release,
            raw.release_original,
            NonZeroU64::new(raw.generation),
        )
        else {
            return Err(NG_STATUS_INVALID_BUFFER);
        };
        // SAFETY: The installing host keeps this exact source authority published through retain.
        let owner = unsafe { Retained::open(raw.owner) }?;
        Ok(Self {
            owner,
            read,
            view,
            controls: Controls { cancel, release },
            release_original,
            generation,
            next: AtomicU64::new(1),
            original: original.clone(),
        })
    }

    /// Read and retain the digest-verified original with its admitted metadata.
    pub async fn read(&self, digest: AssetDigest, context: ReadContext) -> DriverResult<Original> {
        check(&context)?;
        let id = self
            .next
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |id| id.checked_add(1))
            .map_err(|_| DriverError::DataAdmission)?;
        let key = NgOperationKey {
            id,
            generation: self.generation.get(),
        };
        let operation = Call::dispatch(
            &self.original,
            key,
            NG_ENGINEERING_READ_ORIGINAL,
            Bytes::new(),
            self.controls,
            Expectation::Object {
                kind: NG_OBJECT_ENGINEERING_ORIGINAL,
                release: self.release_original,
            },
            |operation, output| {
                // SAFETY: The exact installed scope, receiver and deadline remain published for dispatch.
                unsafe {
                    (self.read)(
                        self.owner.context(),
                        NgEngineeringOriginalRequest {
                            operation,
                            digest: digest.into(),
                            deadline: NgDeadline::borrow(Some(&context.deadline)),
                            max_bytes: context.max_bytes as u64,
                        },
                        output,
                    )
                }
            },
        )
        .map_err(read_error)?;
        let object = tokio::select! {
            biased;
            _ = context.cancel.cancelled() => return Err(DriverError::ServiceUnavailable),
            _ = time::sleep_until(context.deadline.into()) => return Err(DriverError::Timeout(Duration::ZERO)),
            object = operation.object() => object.map_err(read_error)?,
        };
        let mut raw = MaybeUninit::<NgEngineeringOriginalView>::zeroed();
        // SAFETY: This live result was issued by the exact original reader retained above.
        let status = unsafe { (self.view)(object.borrow(), raw.as_mut_ptr()) };
        if status != NG_STATUS_OK {
            return Err(read_error(status));
        }
        // SAFETY: The complete C record contains zero-valid integer and pointer fields.
        let raw = unsafe { raw.assume_init() };
        if raw.digest != <[u8; 32]>::from(digest) || raw.reserved != 0 {
            return Err(read_error(NG_STATUS_INVALID_BUFFER));
        }
        let extent = ByteExtent::receive(raw.bytes, context.max_bytes).map_err(read_error)?;
        // SAFETY: This host's entire provenance stays immutable while its exact owner is live.
        let provenance = unsafe { raw.receive_provenance(&self.original) }.map_err(read_error)?;
        check(&context)?;
        // SAFETY: This object owns the exact original immutable bytes.
        let bytes = unsafe { object.into_bytes(extent) };
        Ok(Original::received(digest, provenance, bytes))
    }
}

/// Offer the original engineering bytes from the installed host without copying.
pub fn offer(original: Original, budget: &ByteBudget) -> Result<Reply, u32> {
    let storage = Prepared::<Original>::new(budget).map_err(|_| NG_STATUS_RESOURCE_LIMIT)?;
    Ok(Reply::offered(OfferedObject::engineering_original(
        storage, original,
    )))
}

/// Borrow the complete committed provenance and byte extent until the original handle retires.
///
/// # Safety
/// This exact original and the exclusive output are retained by the borrower.
pub unsafe extern "C" fn view(raw: NgNativeObject, output: *mut NgEngineeringOriginalView) -> u32 {
    if raw.kind != NG_OBJECT_ENGINEERING_ORIGINAL
        || raw.reserved != 0
        || output.is_null()
        || !output.is_aligned()
    {
        return NG_STATUS_INVALID_BUFFER;
    }
    // SAFETY: The exact host-issued original stays live during the borrow.
    let Some(original) = (unsafe { owned::borrow::<Original>(raw.handle) }) else {
        return NG_STATUS_INVALID_BUFFER;
    };
    // SAFETY: The caller retains the original through all subsequent pointer reads.
    unsafe { output.write(NgEngineeringOriginalView::borrow(original)) };
    NG_STATUS_OK
}

pub(super) fn check(context: &ReadContext) -> DriverResult<()> {
    if context.cancel.is_cancelled() || context.max_bytes == 0 {
        return Err(DriverError::ServiceUnavailable);
    }
    if Instant::now() >= context.deadline {
        return Err(DriverError::Timeout(Duration::ZERO));
    }
    Ok(())
}

pub(super) fn read_error(code: u32) -> DriverError {
    match code {
        NG_STATUS_EXPIRED => DriverError::Timeout(Duration::ZERO),
        NG_STATUS_RESOURCE_RETIRED | NG_STATUS_CANCELLED => DriverError::ServiceUnavailable,
        NG_STATUS_RESOURCE_LIMIT => DriverError::ResourceExhausted {
            resource: "original engineering bytes".into(),
        },
        NG_STATUS_INVALID_BUFFER | NG_STATUS_CONFIGURATION => {
            DriverError::ValidationError("invalid original engineering source or provenance".into())
        }
        _ => DriverError::ExecutionError("original engineering read did not complete".into()),
    }
}
