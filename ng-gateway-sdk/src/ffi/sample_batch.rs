//! Expose the original observation batch to the host without crossing Rust references.

use super::{
    abi::{
        self, NgDeadline, NgHostSampleBatch, NgPointPatch, NgPointPatchSource, NgPointSample,
        NgSampleBatchEnvelope, NgSampleBatchResult, NgSampleBatchSource, NgSampleGeneration,
        NgSampleWorkHandle, NG_STATUS_INVALID_BUFFER, NG_STATUS_OK,
    },
    operation::Retained,
    sample_work::NativeSampleWork,
};
use crate::{
    ingress::{IngressError, IngressGeneration, IngressReceipt, PointPatch, TimedIngressReceipt},
    northward::NorthwardData,
};
use ng_gateway_models::sample::PointSample;
use std::{
    ffi::c_void,
    panic::{catch_unwind, AssertUnwindSafe},
    ptr,
    time::{Duration, Instant},
};

type Accept<Source> =
    unsafe extern "C" fn(*mut c_void, NgSampleGeneration, Source, *mut NgSampleBatchResult) -> u32;
type AcceptBefore = unsafe extern "C" fn(
    *mut c_void,
    NgSampleGeneration,
    NgSampleBatchSource,
    NgDeadline,
    *mut NgSampleBatchResult,
) -> u32;
type AcceptWithWork = unsafe extern "C" fn(
    *mut c_void,
    NgSampleGeneration,
    NgSampleBatchSource,
    NgDeadline,
    NgSampleWorkHandle,
    *mut NgSampleBatchResult,
) -> u32;

/// A retained connection to the original channel's atomic sample publication.
pub struct NativeSampleBatch {
    endpoint: Retained,
    accept: Accept<NgSampleBatchSource>,
    accept_patches: Accept<NgPointPatchSource>,
    accept_before: AcceptBefore,
    accept_with_work: AcceptWithWork,
}

impl NativeSampleBatch {
    /// Retain the installed channel before exposing any producer samples.
    ///
    /// # Safety
    /// The host provides this complete original table through the initial retain.
    pub unsafe fn from_abi(raw: NgHostSampleBatch) -> Result<Self, u32> {
        let (Some(accept), Some(accept_patches), Some(accept_before), Some(accept_with_work)) = (
            raw.accept,
            raw.accept_patches,
            raw.accept_before,
            raw.accept_with_work,
        ) else {
            return Err(NG_STATUS_INVALID_BUFFER);
        };
        // SAFETY: The host retains the channel owner through this initial borrow.
        let endpoint = unsafe { Retained::open(raw.owner) }?;
        Ok(Self {
            endpoint,
            accept,
            accept_patches,
            accept_before,
            accept_with_work,
        })
    }

    /// Borrow the complete source until the original host returns its atomic receipt.
    pub fn accept(
        &self,
        generation: IngressGeneration,
        source: &[NorthwardData],
    ) -> Result<IngressReceipt, IngressError> {
        let source = Source(source);
        let mut receipt = NgSampleBatchResult::default();
        let table = source.table();
        // SAFETY: The same host stays retained and the source outlives this synchronous call.
        let status = unsafe {
            (self.accept)(
                self.endpoint.context(),
                generation.into(),
                table,
                &mut receipt,
            )
        };
        receipt.confirm_untimed(status)
    }

    /// Admit a complete baseline using the source's original absolute deadline.
    pub fn accept_before(
        &self,
        generation: IngressGeneration,
        source: &[NorthwardData],
        deadline: Instant,
    ) -> Result<TimedIngressReceipt, IngressError> {
        let source = Source(source);
        let table = source.table();
        let deadline = Some(deadline);
        let authority = NgDeadline::borrow(deadline.as_ref());
        let mut receipt = NgSampleBatchResult::default();
        // SAFETY: Both borrowed source contexts remain live through synchronous host acceptance.
        let status = unsafe {
            (self.accept_before)(
                self.endpoint.context(),
                generation.into(),
                table,
                authority,
                &mut receipt,
            )
        };
        receipt.confirm_timed(status, deadline)
    }

    /// Borrow the original work for an atomic host admission and retain its high-water mark.
    pub(super) fn accept_with_work(
        &self,
        generation: IngressGeneration,
        data: &[NorthwardData],
        deadline: Option<Instant>,
        work: &mut NativeSampleWork,
    ) -> Result<TimedIngressReceipt, IngressError> {
        let source = Source(data);
        let mut receipt = NgSampleBatchResult::default();
        // SAFETY: All source fields, the deadline and the caller's exact work stay borrowed.
        let status = unsafe {
            (self.accept_with_work)(
                self.endpoint.context(),
                generation.into(),
                source.table(),
                NgDeadline::borrow(deadline.as_ref()),
                work.handle(),
                &mut receipt,
            )
        };
        if receipt.flags == abi::NG_SAMPLE_WORK_ATTACHED {
            work.observed_capacity(receipt.work_reserved_bytes)
                .map_err(|_| IngressError::Unavailable)?;
            receipt.flags = 0;
            receipt.work_reserved_bytes = 0;
        } else if status == NG_STATUS_OK {
            return Err(IngressError::Unavailable);
        }
        receipt.confirm_timed(status, deadline)
    }

    /// Borrow partial source observations until the original host confirms their atomic merge.
    pub fn accept_patches(
        &self,
        generation: IngressGeneration,
        source: &[PointPatch],
    ) -> Result<IngressReceipt, IngressError> {
        let source = PatchSource(source);
        let table = NgPointPatchSource {
            context: ptr::from_ref(&source).cast(),
            count: source.0.len() as u64,
            point: Some(patch),
        };
        let mut receipt = NgSampleBatchResult::default();
        // SAFETY: The retained original host borrows the source only through this call.
        let status = unsafe {
            (self.accept_patches)(
                self.endpoint.context(),
                generation.into(),
                table,
                &mut receipt,
            )
        };
        receipt.confirm_untimed(status)
    }
}

impl NgSampleBatchResult {
    fn confirm_untimed(self, status: u32) -> Result<IngressReceipt, IngressError> {
        if self.remaining_before_deadline_ns != 0 {
            return Err(IngressError::Unavailable);
        }
        self.confirm(status)
    }

    fn confirm_timed(
        self,
        status: u32,
        deadline: Option<Instant>,
    ) -> Result<TimedIngressReceipt, IngressError> {
        let remaining = self.remaining_before_deadline_ns;
        let receipt = self.confirm(status)?;
        let admitted_no_later_than = match deadline {
            Some(deadline) => deadline
                .checked_sub(Duration::from_nanos(remaining))
                .filter(|bound| *bound < deadline)
                .ok_or(IngressError::Unavailable)?,
            None if remaining == 0 => Instant::now(),
            None => return Err(IngressError::Unavailable),
        };
        Ok(TimedIngressReceipt {
            receipt,
            admitted_no_later_than,
        })
    }

    fn confirm(self, status: u32) -> Result<IngressReceipt, IngressError> {
        if self.flags != 0 || self.work_reserved_bytes != 0 {
            return Err(IngressError::Unavailable);
        }
        if status != NG_STATUS_OK {
            return Err(ingress_error(status, &self));
        }
        let accepted_samples =
            usize::try_from(self.accepted_samples).map_err(|_| IngressError::Unavailable)?;
        let changed_samples =
            usize::try_from(self.changed_samples).map_err(|_| IngressError::Unavailable)?;
        if changed_samples > accepted_samples || self.byte_limit != 0 || self.subject_id != 0 {
            return Err(IngressError::Unavailable);
        }
        Ok(IngressReceipt {
            accepted_samples,
            changed_samples,
        })
    }
}

struct PatchSource<'a>(&'a [PointPatch]);

unsafe extern "C" fn patch(context: *const c_void, index: u64, output: *mut NgPointPatch) -> u32 {
    if output.is_null() || !output.is_aligned() {
        return NG_STATUS_INVALID_BUFFER;
    }
    // SAFETY: The original driver borrows all patch data through the synchronous host call.
    let Some(source) = (unsafe { context.cast::<PatchSource<'_>>().as_ref() }) else {
        return NG_STATUS_INVALID_BUFFER;
    };
    let Some(patch) = usize::try_from(index)
        .ok()
        .and_then(|index| source.0.get(index))
    else {
        return NG_STATUS_INVALID_BUFFER;
    };
    let converted = catch_unwind(AssertUnwindSafe(|| NgPointPatch::borrow(patch)));
    match converted {
        Ok(raw) => {
            // SAFETY: The host lends the raw result exclusively to this call.
            unsafe { output.write(raw) };
            NG_STATUS_OK
        }
        Err(_) => abi::NG_STATUS_PLUGIN_FAILURE,
    }
}

pub(super) struct Source<'a>(pub(super) &'a [NorthwardData]);

impl Source<'_> {
    pub(super) fn table(&self) -> NgSampleBatchSource {
        NgSampleBatchSource {
            context: ptr::from_ref(self).cast(),
            envelope_count: self.0.len() as u64,
            envelope: Some(envelope),
            point: Some(point),
        }
    }

    fn group(&self, index: u64) -> Result<(i32, u32, [&[PointSample]; 3]), u32> {
        let index = usize::try_from(index).map_err(|_| NG_STATUS_INVALID_BUFFER)?;
        match self.0.get(index) {
            Some(NorthwardData::Telemetry(value)) => Ok((
                value.device_id,
                abi::NG_SAMPLE_TELEMETRY_BATCH,
                [value.values.as_slice(), &[], &[]],
            )),
            Some(NorthwardData::Attributes(value)) => Ok((
                value.device_id,
                abi::NG_SAMPLE_ATTRIBUTE_BATCH,
                [
                    &value.client_attributes,
                    &value.shared_attributes,
                    &value.server_attributes,
                ],
            )),
            Some(_) => Err(abi::NG_STATUS_SAMPLE_UNSUPPORTED),
            None => Err(NG_STATUS_INVALID_BUFFER),
        }
    }
}

unsafe extern "C" fn envelope(
    context: *const c_void,
    index: u64,
    output: *mut NgSampleBatchEnvelope,
) -> u32 {
    // SAFETY: The original SDK caller retains this source until the host's accept returns.
    let Some(source) = (unsafe { context.cast::<Source<'_>>().as_ref() }) else {
        return NG_STATUS_INVALID_BUFFER;
    };
    if output.is_null() || !output.is_aligned() {
        return NG_STATUS_INVALID_BUFFER;
    }
    match source.group(index) {
        Ok((device_id, kind, groups)) => {
            // SAFETY: The host exclusively lends this exact record throughout the call.
            unsafe {
                output.write(NgSampleBatchEnvelope {
                    device_id,
                    kind,
                    point_counts: groups.map(|group| group.len() as u64),
                })
            };
            NG_STATUS_OK
        }
        Err(status) => status,
    }
}

unsafe extern "C" fn point(
    context: *const c_void,
    envelope_index: u64,
    group_index: u32,
    point_index: u64,
    output: *mut NgPointSample,
) -> u32 {
    // SAFETY: The original SDK caller retains this source until the host's accept returns.
    let Some(source) = (unsafe { context.cast::<Source<'_>>().as_ref() }) else {
        return NG_STATUS_INVALID_BUFFER;
    };
    if output.is_null() || !output.is_aligned() {
        return NG_STATUS_INVALID_BUFFER;
    }
    let found = catch_unwind(AssertUnwindSafe(|| {
        let (_, _, groups) = source.group(envelope_index)?;
        let index = usize::try_from(point_index).map_err(|_| NG_STATUS_INVALID_BUFFER)?;
        let value = groups
            .get(group_index as usize)
            .and_then(|known| known.get(index))
            .ok_or(NG_STATUS_INVALID_BUFFER)?;
        NgPointSample::borrow(value)
    }));
    match found {
        Ok(Ok(value)) => {
            // SAFETY: The host exclusively lends this exact record throughout the call.
            unsafe { output.write(value) };
            NG_STATUS_OK
        }
        Ok(Err(status)) => status,
        Err(_) => abi::NG_STATUS_PLUGIN_FAILURE,
    }
}

pub(super) fn ingress_error(status: u32, detail: &NgSampleBatchResult) -> IngressError {
    match status {
        abi::NG_STATUS_RESOURCE_RETIRED => IngressError::ObsoleteGeneration,
        abi::NG_STATUS_SAMPLE_INACTIVE => IngressError::Inactive,
        abi::NG_STATUS_SAMPLE_RETIREMENT_UNCONFIRMED => IngressError::RetirementUnconfirmed,
        abi::NG_STATUS_SAMPLE_REVISION_EXHAUSTED => IngressError::RevisionExhausted,
        abi::NG_STATUS_SAMPLE_UNREGISTERED_DEVICE => IngressError::UnregisteredDevice {
            device_id: detail.subject_id,
        },
        abi::NG_STATUS_SAMPLE_UNREGISTERED_POINT => IngressError::UnregisteredPoint {
            point_id: detail.subject_id,
        },
        abi::NG_STATUS_SAMPLE_INVALID => IngressError::InvalidSample {
            point_id: detail.subject_id,
            reason: "original host rejected sample evidence",
        },
        abi::NG_STATUS_SAMPLE_TYPE_MISMATCH => IngressError::TypeMismatch {
            point_id: detail.subject_id,
        },
        abi::NG_STATUS_SAMPLE_UNSUPPORTED => IngressError::UnsupportedEnvelope,
        abi::NG_STATUS_SAMPLE_CAPACITY => IngressError::BudgetExceeded {
            scope: "original sample ingress",
            limit: usize::try_from(detail.byte_limit).unwrap_or(usize::MAX),
        },
        abi::NG_STATUS_SAMPLE_ADMISSION_EXPIRED => IngressError::AdmissionExpired,
        abi::NG_STATUS_SAMPLE_MISSING_BASELINE => IngressError::MissingBaseline {
            point_id: detail.subject_id,
        },
        _ => IngressError::Unavailable,
    }
}
