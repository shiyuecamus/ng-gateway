//! Host-owned validation of a retained native collection result.

#[cfg(feature = "phase01-observation")]
use crate::collection_observation::{self, Event as CollectionEvent};
use crate::{
    plugin_identity::resident::ResidentImage,
    sample_batch::{ReceivedBatch, ReceivedSampleEnvelope},
};
use ng_gateway_models::sample::SampleUpdateKind;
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
    southward::types::DataPointType,
};
use std::{
    ffi::c_void,
    panic::{catch_unwind, AssertUnwindSafe},
    ptr,
};

#[cfg(feature = "phase01-observation")]
use std::time::Instant;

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

/// Complete decoded result whose variable backing remains retained in the pending domain.
pub struct ReceivedCollection {
    coverage: Buffer<PointCollectionResult>,
    batch: ReceivedBatch,
}

struct Receiver<'a> {
    image: &'a ResidentImage,
    context: &'a CollectionContext,
    pending: &'a ByteBudget,
    result: Option<ReceivedCollection>,
    #[cfg(feature = "phase01-observation")]
    callbacks: usize,
}

impl ReceivedCollection {
    /// The complete original disposition, in the authoritative plan's point order.
    pub fn coverage(&self) -> &[PointCollectionResult] {
        &self.coverage
    }

    /// The complete accepted shape, still borrowed from this receiving owner.
    pub fn samples(&self) -> &[ReceivedSampleEnvelope] {
        self.batch.entries()
    }

    /// Retained point-key bytes copied by the actual C sample decoder.
    #[cfg(feature = "phase01-observation")]
    pub fn point_key_copy_bytes(&self) -> u64 {
        self.batch.point_key_copy_bytes
    }

    /// # Safety
    /// The verified originating image and exact outcome stay live through the call.
    pub(crate) unsafe fn read(
        object: NgNativeObject,
        visit: VisitCollection,
        image: &ResidentImage,
        context: &CollectionContext,
        pending: &crate::sample_batch::PendingIngress,
    ) -> Result<Self, u32> {
        if !context.plan().is_admitted_by(pending.sdk()) {
            return Err(NG_STATUS_INVALID_BUFFER);
        }
        let mut receiver = Receiver {
            image,
            context,
            pending: pending.host(),
            result: None,
            #[cfg(feature = "phase01-observation")]
            callbacks: 0,
        };
        #[cfg(feature = "phase01-observation")]
        let started = collection_observation::start();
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
        if status != NG_STATUS_OK {
            return Err(status);
        }
        let result = receiver.result.ok_or(NG_STATUS_INVALID_BUFFER)?;
        #[cfg(feature = "phase01-observation")]
        if let Some(started) = started {
            let finished = Instant::now();
            let entries = result.batch.entries();
            CollectionEvent::Receive {
                ns: finished.duration_since(started).as_nanos(),
                callbacks: receiver.callbacks,
                envelopes: entries.len(),
                points: entries
                    .iter()
                    .flat_map(ReceivedSampleEnvelope::groups)
                    .map(<[_]>::len)
                    .sum(),
                lease_bytes: result.batch.lease_bytes(),
                key_copy_bytes: result.batch.point_key_copy_bytes,
            }
            .record(context.identity(), finished);
        }
        Ok(result)
    }

    /// # Safety
    /// The original image retains this complete source and all of its synchronous fields.
    unsafe fn decode(
        raw: NgCollectionResult,
        image: &ResidentImage,
        context: &CollectionContext,
        budget: &ByteBudget,
    ) -> Result<Self, u32> {
        let expected = context.expected();
        let identity = CollectionIdentity {
            generation: raw.identity.generation.into(),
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
        // SAFETY: Both sample callbacks remain borrowed within the original visitor.
        let batch = unsafe { ReceivedBatch::decode(raw.samples, budget) }?;
        let mut seen = Buffer::try_new(budget, expected.len(), |_| false)
            .map_err(|_| NG_STATUS_SAMPLE_CAPACITY)?;
        for entry in batch.entries() {
            let kind = if entry.telemetry {
                DataPointType::Telemetry
            } else {
                DataPointType::Attribute
            };
            for sample in entry.groups().into_iter().flatten() {
                let index = expected
                    .binary_search_by_key(&sample.point_id, |point| point.point_id)
                    .map_err(|_| NG_STATUS_INVALID_BUFFER)?;
                let point = &expected[index];
                let sample_status = match sample.update_kind {
                    SampleUpdateKind::Observation => PointCollectionStatus::Observed,
                    SampleUpdateKind::Freshness => PointCollectionStatus::Unavailable,
                };
                if seen[index]
                    || point.device_id != entry.device_id
                    || point.kind != kind
                    || point.point_key != sample.point_key
                    || coverage[index].status != sample_status
                {
                    return Err(NG_STATUS_INVALID_BUFFER);
                }
                seen[index] = true;
            }
        }
        if coverage
            .iter()
            .zip(seen.iter())
            .any(|(point, seen)| *seen != (point.status != PointCollectionStatus::Missing))
        {
            return Err(NG_STATUS_INVALID_BUFFER);
        }
        Ok(Self { coverage, batch })
    }
}

unsafe extern "C" fn receive(context: *mut c_void, raw: NgCollectionResult) -> u32 {
    // SAFETY: The host lends this exclusive receiver to the verified synchronous visitor.
    let Some(receiver) = (unsafe { context.cast::<Receiver<'_>>().as_mut() }) else {
        return NG_STATUS_INVALID_BUFFER;
    };
    #[cfg(feature = "phase01-observation")]
    {
        receiver.callbacks = receiver.callbacks.saturating_add(1);
    }
    if receiver.result.is_some() {
        return NG_STATUS_RESOURCE_RETIRED;
    }
    let decoded = catch_unwind(AssertUnwindSafe(|| {
        // SAFETY: The original issuer lends the outcome while retaining its complete backing.
        unsafe {
            ReceivedCollection::decode(raw, receiver.image, receiver.context, receiver.pending)
        }
    }));
    match decoded {
        Ok(Ok(result)) => {
            receiver.result = Some(result);
            NG_STATUS_OK
        }
        Ok(Err(status)) => status,
        Err(_) => NG_STATUS_PLUGIN_FAILURE,
    }
}
