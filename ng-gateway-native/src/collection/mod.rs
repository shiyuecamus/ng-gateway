//! Host-owned validation of a retained native collection result.

use crate::{
    plugin_identity::resident::ResidentImage,
    sample_batch::{BatchTarget, PendingIngress, StagePoint},
};
use ng_gateway_runtime::{admission::ByteBudget, allocation::Buffer};
use ng_gateway_sdk::{
    collection::{
        CollectionContext, CollectionIdentity, PointCollectionResult, PointCollectionStatus,
    },
    ffi::abi::{
        NgCollectionCoverage, NgCollectionReceiver, NgCollectionResult, NgNativeObject,
        NgOperationHandle, NgSouthwardCollectionPlan, NgSouthwardCollectionRequest,
        NG_COLLECTION_MISSING, NG_COLLECTION_OBSERVED, NG_COLLECTION_UNAVAILABLE,
        NG_STATUS_INVALID_BUFFER, NG_STATUS_OK, NG_STATUS_PLUGIN_FAILURE,
        NG_STATUS_RESOURCE_RETIRED, NG_STATUS_SAMPLE_CAPACITY,
    },
};
use std::{
    ffi::c_void,
    panic::{catch_unwind, AssertUnwindSafe},
    ptr,
};

pub(crate) type VisitCollection = unsafe extern "C" fn(NgNativeObject, NgCollectionReceiver) -> u32;

#[derive(Clone, Copy)]
pub(crate) struct CollectionCallbacks {
    pub(crate) prepare:
        unsafe extern "C" fn(NgNativeObject, NgSouthwardCollectionPlan, *mut NgNativeObject) -> u32,
    pub(crate) start: unsafe extern "C" fn(
        NgNativeObject,
        NgSouthwardCollectionRequest,
        *mut NgOperationHandle,
    ) -> u32,
    pub(crate) visit: VisitCollection,
}

/// Proof that all source points were offered exactly once and projected
/// into the caller's private staging. No pointer into the source survives.
pub struct ReceivedCollection {
    coverage: Buffer<PointCollectionResult>,
}

struct Receiver<'a> {
    image: &'a ResidentImage,
    context: &'a CollectionContext,
    pending: &'a ByteBudget,
    stage: &'a mut StagePoint<'a>,
    disposition: Disposition<ReceivedCollection>,
}

/// Exactly one synchronous offer is allowed. A producer returning success
/// cannot erase a callback failure or choose a different result on a retry.
struct Disposition<T>(Option<Result<T, u32>>);

impl<T> Disposition<T> {
    fn receive(&mut self, decode: impl FnOnce() -> Result<T, u32>) -> u32 {
        if let Some(previous) = &self.0 {
            let status = previous
                .as_ref()
                .err()
                .copied()
                .unwrap_or(NG_STATUS_RESOURCE_RETIRED);
            self.0 = Some(Err(status));
            return status;
        }
        let outcome =
            catch_unwind(AssertUnwindSafe(decode)).unwrap_or(Err(NG_STATUS_PLUGIN_FAILURE));
        let status = outcome.as_ref().err().copied().unwrap_or(NG_STATUS_OK);
        self.0 = Some(outcome);
        status
    }

    fn finish(self, visitor_status: u32) -> Result<T, u32> {
        match self.0 {
            Some(Err(status)) => Err(status),
            _ if visitor_status != NG_STATUS_OK => Err(visitor_status),
            Some(Ok(result)) => Ok(result),
            None => Err(NG_STATUS_INVALID_BUFFER),
        }
    }
}

impl ReceivedCollection {
    /// The complete original disposition, in the authoritative plan's point order.
    pub fn coverage(&self) -> &[PointCollectionResult] {
        &self.coverage
    }

    /// # Safety
    /// The verified originating image and exact outcome stay live through the call.
    pub(crate) unsafe fn read(
        object: NgNativeObject,
        visit: VisitCollection,
        image: &ResidentImage,
        context: &CollectionContext,
        pending: &PendingIngress,
        stage: &mut StagePoint<'_>,
    ) -> Result<Self, u32> {
        if !context.plan().is_admitted_by(pending.sdk()) {
            return Err(NG_STATUS_INVALID_BUFFER);
        }
        let mut receiver = Receiver {
            image,
            context,
            pending: pending.host(),
            stage,
            disposition: Disposition(None),
        };
        // SAFETY: The verified visitor borrows the exact object and exclusive synchronous receiver.
        let status = unsafe {
            visit(
                object,
                NgCollectionReceiver {
                    context: ptr::from_mut(&mut receiver).cast(),
                    receive: Some(receive),
                },
            )
        };
        receiver.disposition.finish(status)
    }

    /// # Safety
    /// The original image retains this complete source and all of its synchronous fields.
    unsafe fn decode(
        raw: NgCollectionResult,
        image: &ResidentImage,
        context: &CollectionContext,
        budget: &ByteBudget,
        stage: &mut StagePoint<'_>,
    ) -> Result<Self, u32> {
        let expected = context.expected();
        let identity = CollectionIdentity {
            generation: raw
                .identity
                .generation
                .try_into()
                .map_err(|_| NG_STATUS_INVALID_BUFFER)?,
            attempt: raw.identity.attempt,
        };
        if identity != context.identity() {
            return Err(NG_STATUS_RESOURCE_RETIRED);
        }
        let read = raw.coverage.ok_or(NG_STATUS_INVALID_BUFFER)?;
        let envelope = raw.samples.envelope.ok_or(NG_STATUS_INVALID_BUFFER)?;
        let sample = raw.samples.point.ok_or(NG_STATUS_INVALID_BUFFER)?;
        for address in [
            read as *const c_void,
            envelope as *const c_void,
            sample as *const c_void,
        ] {
            image
                .verify_address(address)
                .map_err(|_| NG_STATUS_INVALID_BUFFER)?;
        }
        if raw.context.is_null()
            || raw.coverage_count != expected.len() as u64
            || raw.samples.envelope_count > raw.coverage_count
        {
            return Err(NG_STATUS_INVALID_BUFFER);
        }
        let mut offered =
            Buffer::try_new(budget, expected.len(), |_| NgCollectionCoverage::default())
                .map_err(|_| NG_STATUS_SAMPLE_CAPACITY)?;
        // SAFETY: The issuer borrows the exact initialized output array and original outcome.
        let status = unsafe { read(raw.context, offered.as_mut_ptr(), raw.coverage_count) };
        if status != NG_STATUS_OK {
            return Err(status);
        }
        let mut coverage = Buffer::try_with_capacity(budget, expected.len())
            .map_err(|_| NG_STATUS_SAMPLE_CAPACITY)?;
        for (point, result) in expected.iter().zip(offered.iter()) {
            if result.point_id != point.point_id {
                return Err(NG_STATUS_INVALID_BUFFER);
            }
            let status = match result.status {
                NG_COLLECTION_OBSERVED => PointCollectionStatus::Observed,
                NG_COLLECTION_UNAVAILABLE => PointCollectionStatus::Unavailable,
                NG_COLLECTION_MISSING => PointCollectionStatus::Missing,
                _ => return Err(NG_STATUS_INVALID_BUFFER),
            };
            coverage
                .try_push_with(|| PointCollectionResult {
                    point_id: point.point_id,
                    status,
                })
                .map_err(|_| NG_STATUS_SAMPLE_CAPACITY)?;
        }
        drop(offered);
        let target = BatchTarget::Collection {
            plan: context.plan(),
            coverage: &coverage,
            stage,
        };
        // SAFETY: Both sample callbacks remain borrowed within the original visitor.
        unsafe { target.decode(raw.samples, budget) }?;
        Ok(Self { coverage })
    }
}

unsafe extern "C" fn receive(context: *mut c_void, raw: NgCollectionResult) -> u32 {
    // SAFETY: The host lends this exclusive receiver to the verified synchronous visitor.
    let Some(receiver) = (unsafe { context.cast::<Receiver<'_>>().as_mut() }) else {
        return NG_STATUS_INVALID_BUFFER;
    };
    receiver.disposition.receive(|| {
        // SAFETY: The original issuer lends the outcome while retaining its complete backing.
        unsafe {
            ReceivedCollection::decode(
                raw,
                receiver.image,
                receiver.context,
                receiver.pending,
                receiver.stage,
            )
        }
    })
}

#[cfg(test)]
#[path = "../../tests/unit/collection_disposition.rs"]
mod tests;
