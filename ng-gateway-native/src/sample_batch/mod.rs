//! Decode a borrowed producer batch into the original host's pending ingress domain.

#[cfg(ng_measurement)]
use crate::collection_observation;
use crate::{budget::HostBudgetProvider, endpoint::Endpoint};
use ng_gateway_models::sample::{PointSample, SampleUpdateKind};
use ng_gateway_runtime::{
    admission::{ByteBudget, ByteLease},
    allocation::Buffer,
};
use ng_gateway_sdk::{
    admission::ByteBudget as SdkBudget,
    collection::{
        plan::{CollectionPlan, ProjectedPoints},
        PointCollectionResult, PointCollectionStatus,
    },
    ffi::{
        abi::{
            self, NgDeadline, NgHostSampleBatch, NgHostSampleWork, NgPointPatch,
            NgPointPatchSource, NgPointSample, NgSampleBatchEnvelope, NgSampleBatchResult,
            NgSampleBatchSource, NgSampleGeneration, NgSampleWorkHandle, NG_STATUS_INVALID_BUFFER,
            NG_STATUS_OK, NG_STATUS_RESOURCE_LIMIT,
        },
        sample_work::HostSampleWork,
    },
    ingress::{
        IngressError, IngressGeneration, IngressReceipt, IngressWork, PointPatch, SampleIngress,
        TimedIngressReceipt,
    },
    southward::types::DataPointType,
};
use std::{
    ffi::c_void,
    io::{Error as IoError, ErrorKind as StdErrorKind, Result as StdResult},
    mem::MaybeUninit,
    num::NonZeroU64,
    panic::{catch_unwind, AssertUnwindSafe},
    ptr,
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc,
    },
    time::Instant,
};

/// A device and its original observations, ready for the host admission gate.
pub struct ReceivedSampleEnvelope {
    pub device_id: i32,
    pub telemetry: bool,
    groups: [Buffer<PointSample>; 3],
}

impl ReceivedSampleEnvelope {
    /// Borrow the telemetry group or the three distinct attribute scopes.
    pub fn groups(&self) -> [&[PointSample]; 3] {
        let [first, second, third] = &self.groups;
        [first, second, third]
    }
}

/// The original channel owner uses its current scope and commitment policy.
pub trait NativeSampleSink: SampleIngress {
    /// Reject outdated or inactive sources before any receiving allocations.
    fn check_generation(&self, generation: IngressGeneration) -> Result<(), IngressError>;

    /// Admit the complete decoded batch under the original channel generation.
    fn accept_decoded(
        &self,
        generation: IngressGeneration,
        samples: &[ReceivedSampleEnvelope],
        deadline: Option<Instant>,
        work: Option<&mut IngressWork>,
    ) -> Result<TimedIngressReceipt, IngressError>;
}

struct Installed {
    scope: NonZeroU64,
    original: SdkBudget,
    ingress: Arc<dyn NativeSampleSink>,
    pending: PendingIngress,
}

/// Host decoding and SDK working credit bound to the same original pending budget.
#[derive(Clone)]
pub struct PendingIngress {
    host: ByteBudget,
    sdk: SdkBudget,
}

impl TryFrom<ByteBudget> for PendingIngress {
    type Error = IoError;

    fn try_from(host: ByteBudget) -> StdResult<Self> {
        let sdk = HostBudgetProvider::retained_sdk(&host)?;
        Ok(Self { host, sdk })
    }
}

impl PendingIngress {
    /// Borrow the original host domain for physical receiving backing.
    pub fn host(&self) -> &ByteBudget {
        &self.host
    }

    /// Borrow the exact SDK scope used by plans and reusable ingress work.
    pub fn sdk(&self) -> &SdkBudget {
        &self.sdk
    }
}

static NEXT_SCOPE: AtomicU64 = AtomicU64::new(1);

/// Publish the original channel's admission boundary to its installed native driver.
pub struct SampleBatchProvider {
    endpoint: Endpoint<Installed>,
}

impl SampleBatchProvider {
    /// Separate real source staging from the original endpoint control allocation.
    pub fn new(
        original: &ByteBudget,
        pending: PendingIngress,
        ingress: Arc<dyn NativeSampleSink>,
    ) -> StdResult<Self> {
        let identity = NEXT_SCOPE
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |next| {
                next.checked_add(1)
            })
            .map_err(|_| StdErrorKind::OutOfMemory)?;
        let scope = NonZeroU64::new(identity).ok_or(StdErrorKind::OutOfMemory)?;
        let allocation = if pending.host().is_same_domain(original) {
            pending.sdk().clone()
        } else {
            HostBudgetProvider::retained_sdk(original)?
        };
        let endpoint = Endpoint::new(original, || Installed {
            scope,
            original: allocation,
            ingress,
            pending,
        })?;
        Ok(Self { endpoint })
    }

    /// Lend the exact original scoped table until it has been retained.
    pub fn callbacks(&self) -> NgHostSampleBatch {
        NgHostSampleBatch {
            owner: self.endpoint.callbacks(),
            accept: Some(accept),
            accept_patches: Some(accept_patches),
            accept_before: Some(accept_before),
            accept_with_work: Some(accept_with_work),
        }
    }

    /// Offer this exact channel's reusable original working reservations.
    pub fn work_callbacks(&self) -> NgHostSampleWork {
        NgHostSampleWork {
            owner: self.endpoint.callbacks(),
            open: Some(open_work),
            resize: Some(HostSampleWork::resize),
            release: Some(HostSampleWork::release),
        }
    }
}

unsafe extern "C" fn open_work(
    context: *mut c_void,
    generation: NgSampleGeneration,
    output: *mut NgSampleWorkHandle,
) -> u32 {
    if output.is_null() || !output.is_aligned() {
        return NG_STATUS_INVALID_BUFFER;
    }
    // SAFETY: The original borrower lends an exclusive output slot.
    unsafe { output.write(ptr::null_mut()) };
    // SAFETY: The installed channel stays retained through this synchronous call.
    let Some(installed) = (unsafe { Endpoint::<Installed>::accepting(context) }) else {
        return abi::NG_STATUS_SAMPLE_UNAVAILABLE;
    };
    let created = catch_unwind(AssertUnwindSafe(|| {
        let generation =
            IngressGeneration::try_from(generation).map_err(|_| abi::NG_STATUS_INVALID_BUFFER)?;
        let mut detail = NgSampleBatchResult::default();
        installed
            .ingress
            .check_generation(generation)
            .map_err(|error| status(error, &mut detail))?;
        HostSampleWork::allocate(
            &installed.original,
            installed.pending.sdk(),
            generation,
            installed.scope,
        )
        .map_err(|_| NG_STATUS_RESOURCE_LIMIT)
    }));
    match created {
        Ok(Ok(handle)) => {
            // SAFETY: The original caller retains the exclusive output through return.
            unsafe { output.write(handle) };
            NG_STATUS_OK
        }
        Ok(Err(code)) => code,
        Err(_) => abi::NG_STATUS_SAMPLE_UNAVAILABLE,
    }
}

/// An unsolicited report has no prior plan. Keep it whole until Core can
/// check every device, point and duplicate against the installed topology.
pub(crate) struct ReceivedBatch {
    entries: Buffer<ReceivedSampleEnvelope>,
    samples: ByteLease,
}

impl ReceivedBatch {
    fn new(pending: &ByteBudget) -> Self {
        Self {
            entries: Buffer::default(),
            samples: ByteLease::new(pending.clone()),
        }
    }
}

pub(crate) type StagePoint<'a> = dyn FnMut(usize, &PointSample) -> Result<(), u32> + 'a;

/// Polling has an authoritative coverage table. A validated ordinal can go
/// directly into private commit staging while the source still owns its image.
pub(crate) enum BatchTarget<'a> {
    Report(&'a mut ReceivedBatch),
    Collection {
        plan: &'a CollectionPlan,
        coverage: &'a [PointCollectionResult],
        stage: &'a mut StagePoint<'a>,
        #[cfg(ng_measurement)]
        point_key_copy_bytes: &'a mut u64,
    },
}

/// Each non-missing ordinal is consumed exactly once. Ordered producers prove
/// uniqueness by the cursor alone. Only a real permutation needs a paid bitmap.
struct CollectionReception<'a> {
    plan: &'a CollectionPlan,
    coverage: &'a [PointCollectionResult],
    projected: ProjectedPoints<'a>,
    prefix: usize,
    seen: Buffer<u64>,
}

impl<'a> CollectionReception<'a> {
    fn new(plan: &'a CollectionPlan, coverage: &'a [PointCollectionResult]) -> Self {
        Self {
            plan,
            coverage,
            projected: plan.projected(coverage),
            prefix: 0,
            seen: Buffer::default(),
        }
    }

    fn resolve(
        &mut self,
        pending: &ByteBudget,
        device_id: i32,
        telemetry: bool,
        group: usize,
        point_id: i32,
    ) -> Result<(usize, &'a Arc<str>, PointCollectionStatus), u32> {
        let next = self.projected.next().ok_or(NG_STATUS_INVALID_BUFFER)?;
        let ordinal = if self.plan.points()[next].point_id == point_id {
            next
        } else {
            let index = self
                .plan
                .point_index(point_id)
                .ok_or(NG_STATUS_INVALID_BUFFER)?;
            if self.seen.is_empty() {
                self.seen = Buffer::try_new(pending, self.coverage.len().div_ceil(64), |_| 0u64)
                    .map_err(|_| abi::NG_STATUS_SAMPLE_CAPACITY)?;
                for prior in self.plan.projected(self.coverage).take(self.prefix) {
                    self.seen[prior / 64] |= 1u64 << (prior % 64);
                }
            }
            index
        };
        let point = &self.plan.points()[ordinal];
        let status = self.coverage[ordinal].status;
        if point.device_id != device_id
            || point.scope.envelope_group() != group
            || (point.kind == DataPointType::Telemetry) != telemetry
            || status == PointCollectionStatus::Missing
        {
            return Err(NG_STATUS_INVALID_BUFFER);
        }
        if self.seen.is_empty() {
            self.prefix += 1;
        } else {
            let word = &mut self.seen[ordinal / 64];
            let mask = 1u64 << (ordinal % 64);
            if *word & mask != 0 {
                return Err(NG_STATUS_INVALID_BUFFER);
            }
            *word |= mask;
        }
        Ok((ordinal, &point.point_key, status))
    }

    fn finish(mut self) -> Result<(), u32> {
        if self.projected.next().is_some() {
            return Err(NG_STATUS_INVALID_BUFFER);
        }
        Ok(())
    }
}

impl BatchTarget<'_> {
    /// # Safety
    /// The source context and all borrowed records stay valid through the complete decoding call.
    pub(crate) unsafe fn decode(
        mut self,
        source: NgSampleBatchSource,
        pending: &ByteBudget,
    ) -> Result<(), u32> {
        let (Some(envelope), Some(point)) = (source.envelope, source.point) else {
            return Err(NG_STATUS_INVALID_BUFFER);
        };
        if source.context.is_null() {
            return Err(NG_STATUS_INVALID_BUFFER);
        }
        let count =
            usize::try_from(source.envelope_count).map_err(|_| abi::NG_STATUS_SAMPLE_CAPACITY)?;
        let mut reception = match &self {
            Self::Collection { plan, coverage, .. } => {
                Some(CollectionReception::new(plan, coverage))
            }
            Self::Report(_) => None,
        };
        if let Self::Report(batch) = &mut self {
            batch.entries = Buffer::try_with_capacity(pending, count)
                .map_err(|_| abi::NG_STATUS_SAMPLE_CAPACITY)?;
        }
        #[cfg(ng_measurement)]
        let measure_copies = collection_observation::measure_copies();
        for entry in 0..source.envelope_count {
            let mut candidate = MaybeUninit::<NgSampleBatchEnvelope>::zeroed();
            // SAFETY: The source retains its data and initializes the whole result on success.
            let status = unsafe { envelope(source.context, entry, candidate.as_mut_ptr()) };
            if status != NG_STATUS_OK {
                return Err(status);
            }
            // SAFETY: This C record consists exclusively of integers and was zero-initialized.
            let candidate = unsafe { candidate.assume_init() };
            if reception.is_some() && candidate.point_counts == [0; 3] {
                return Err(NG_STATUS_INVALID_BUFFER);
            }
            let telemetry = match candidate.kind {
                abi::NG_SAMPLE_TELEMETRY_BATCH if candidate.point_counts[1..] == [0; 2] => true,
                abi::NG_SAMPLE_ATTRIBUTE_BATCH => false,
                _ => return Err(NG_STATUS_INVALID_BUFFER),
            };
            let mut groups = [Buffer::default(), Buffer::default(), Buffer::default()];
            for (index, (group, count)) in groups.iter_mut().zip(candidate.point_counts).enumerate()
            {
                let slots = usize::try_from(count).map_err(|_| abi::NG_STATUS_SAMPLE_CAPACITY)?;
                if let Some(collection) = &reception {
                    if slots > collection.coverage.len() {
                        return Err(NG_STATUS_INVALID_BUFFER);
                    }
                } else {
                    group
                        .try_grow_capacity(pending, slots)
                        .map_err(|_| abi::NG_STATUS_SAMPLE_CAPACITY)?;
                }
                for offset in 0..count {
                    let mut raw = MaybeUninit::<NgPointSample>::zeroed();
                    // SAFETY: The source initializes the entire record on success and borrows its fields.
                    let status = unsafe {
                        point(
                            source.context,
                            entry,
                            index as u32,
                            offset,
                            raw.as_mut_ptr(),
                        )
                    };
                    if status != NG_STATUS_OK {
                        return Err(status);
                    }
                    // SAFETY: All fields are zero-valid C integers or raw pointers; the source remains live.
                    let raw = unsafe { raw.assume_init() };
                    let mut credit = ByteLease::new(pending.clone());
                    let limit = credit.budget().limit();
                    let expected = reception
                        .as_mut()
                        .map(|collection| {
                            collection.resolve(
                                pending,
                                candidate.device_id,
                                telemetry,
                                index,
                                raw.point_id,
                            )
                        })
                        .transpose()?;
                    let registered = expected.map(|(_, key, _)| key);
                    // SAFETY: The callback lends the sample and all nested slices until the admitted copy returns.
                    let sample = unsafe {
                        raw.copy_with(limit, registered, &mut |bytes| credit.grow(bytes))
                    }
                    .map_err(|code| {
                        if code == abi::NG_STATUS_RESOURCE_LIMIT {
                            abi::NG_STATUS_SAMPLE_CAPACITY
                        } else {
                            code
                        }
                    })?;
                    match (&mut self, expected) {
                        (
                            Self::Collection {
                                stage,
                                #[cfg(ng_measurement)]
                                point_key_copy_bytes,
                                ..
                            },
                            Some((ordinal, key, status)),
                        ) => {
                            let actual = match sample.update_kind {
                                SampleUpdateKind::Observation => PointCollectionStatus::Observed,
                                SampleUpdateKind::Freshness | SampleUpdateKind::SourceGap => {
                                    PointCollectionStatus::Unavailable
                                }
                            };
                            let borrowed = Arc::ptr_eq(key, &sample.point_key);
                            #[cfg(ng_measurement)]
                            if measure_copies && !borrowed {
                                **point_key_copy_bytes += raw.point_key.len;
                            }
                            if actual != status || !borrowed {
                                return Err(NG_STATUS_INVALID_BUFFER);
                            }
                            // The received sample drops before its working credit.
                            // Only separately admitted host slot backing can survive.
                            stage(ordinal, &sample)?;
                        }
                        (Self::Report(batch), None) => {
                            if !batch.samples.merge(&mut credit) {
                                return Err(NG_STATUS_INVALID_BUFFER);
                            }
                            group
                                .try_push_with(|| sample)
                                .map_err(|_| abi::NG_STATUS_SAMPLE_CAPACITY)?;
                        }
                        _ => return Err(NG_STATUS_INVALID_BUFFER),
                    }
                }
            }
            if let Self::Report(batch) = &mut self {
                batch
                    .entries
                    .try_push_with(|| ReceivedSampleEnvelope {
                        device_id: candidate.device_id,
                        telemetry,
                        groups,
                    })
                    .map_err(|_| abi::NG_STATUS_SAMPLE_CAPACITY)?;
            }
        }
        if let Some(collection) = reception {
            collection.finish()?;
        }
        Ok(())
    }
}

struct ReceivedPatches {
    points: Buffer<PointPatch>,
    _values: ByteLease,
}

impl ReceivedPatches {
    /// # Safety
    /// The original patch list and all borrowed fields remain live through decoding.
    unsafe fn decode(source: NgPointPatchSource, pending: &ByteBudget) -> Result<Self, u32> {
        let read = source
            .point
            .filter(|_| !source.context.is_null())
            .ok_or(NG_STATUS_INVALID_BUFFER)?;
        let count = usize::try_from(source.count).map_err(|_| abi::NG_STATUS_SAMPLE_CAPACITY)?;
        let mut values = ByteLease::new(pending.clone());
        let mut points = Buffer::try_with_capacity(pending, count)
            .map_err(|_| abi::NG_STATUS_SAMPLE_CAPACITY)?;
        for index in 0..source.count {
            let mut raw = MaybeUninit::<NgPointPatch>::zeroed();
            // SAFETY: The original peer lends the complete source through this call.
            let code = unsafe { read(source.context, index, raw.as_mut_ptr()) };
            if code != NG_STATUS_OK {
                return Err(code);
            }
            // SAFETY: The record contains only zero-valid C fields; source bytes remain live.
            let mut credit = ByteLease::new(values.budget().clone());
            let limit = credit.budget().limit();
            // SAFETY: The successful producer call initialized this slot before returning it.
            let patch = unsafe {
                raw.assume_init()
                    .copy_with(limit, &mut |bytes| credit.grow(bytes))
            }
            .map_err(|code| {
                if code == abi::NG_STATUS_RESOURCE_LIMIT {
                    abi::NG_STATUS_SAMPLE_CAPACITY
                } else {
                    code
                }
            })?;
            if !values.merge(&mut credit) {
                return Err(NG_STATUS_INVALID_BUFFER);
            }
            points
                .try_push_with(|| patch)
                .map_err(|_| abi::NG_STATUS_SAMPLE_CAPACITY)?;
        }
        Ok(Self {
            points,
            _values: values,
        })
    }
}

unsafe extern "C" fn accept(
    context: *mut c_void,
    generation: NgSampleGeneration,
    source: NgSampleBatchSource,
    result: *mut NgSampleBatchResult,
) -> u32 {
    // SAFETY: The driver retains the original scope, source and exclusive result through this call.
    unsafe {
        with_generation(
            context,
            generation,
            result,
            |installed, generation, receipt| {
                let mut batch = ReceivedBatch::new(installed.pending.host());
                BatchTarget::Report(&mut batch)
                    .decode(source, installed.pending.host())
                    .inspect_err(|code| {
                        receiving_limit(*code, installed.pending.host(), receipt)
                    })?;
                installed
                    .ingress
                    .accept_decoded(generation, &batch.entries, None, None)
                    .map(|confirmed| confirmed.receipt)
                    .map_err(|error| status(error, receipt))
            },
        )
    }
}

unsafe extern "C" fn accept_patches(
    context: *mut c_void,
    generation: NgSampleGeneration,
    source: NgPointPatchSource,
    result: *mut NgSampleBatchResult,
) -> u32 {
    // SAFETY: The driver retains the original scope, patch list and exclusive result through this call.
    unsafe {
        with_generation(
            context,
            generation,
            result,
            |installed, generation, receipt| {
                let patches = ReceivedPatches::decode(source, installed.pending.host())
                    .inspect_err(|code| {
                        receiving_limit(*code, installed.pending.host(), receipt)
                    })?;
                installed
                    .ingress
                    .accept_patches(generation, &patches.points)
                    .map_err(|error| status(error, receipt))
            },
        )
    }
}

unsafe extern "C" fn accept_before(
    context: *mut c_void,
    generation: NgSampleGeneration,
    source: NgSampleBatchSource,
    authority: NgDeadline,
    result: *mut NgSampleBatchResult,
) -> u32 {
    // SAFETY: The driver retains the original scope, deadline, source and exclusive receipt.
    unsafe {
        with_generation(
            context,
            generation,
            result,
            |installed, generation, receipt| {
                let deadline = authority.read()?.ok_or(NG_STATUS_INVALID_BUFFER)?;
                let mut batch = ReceivedBatch::new(installed.pending.host());
                BatchTarget::Report(&mut batch)
                    .decode(source, installed.pending.host())
                    .inspect_err(|code| {
                        receiving_limit(*code, installed.pending.host(), receipt)
                    })?;
                let confirmed = installed
                    .ingress
                    .accept_decoded(generation, &batch.entries, Some(deadline), None)
                    .map_err(|error| status(error, receipt))?;
                timed_receipt(confirmed, Some(deadline), receipt)
            },
        )
    }
}

unsafe extern "C" fn accept_with_work(
    context: *mut c_void,
    generation: NgSampleGeneration,
    source: NgSampleBatchSource,
    authority: NgDeadline,
    work: NgSampleWorkHandle,
    result: *mut NgSampleBatchResult,
) -> u32 {
    // SAFETY: The caller retains its exact original scope, work, source and deadline.
    unsafe {
        with_generation(
            context,
            generation,
            result,
            |installed, generation, receipt| {
                let (outcome, reserved) =
                    HostSampleWork::with_scope(work, installed.scope, generation, |work| {
                        let deadline = authority.read()?;
                        let mut batch = ReceivedBatch::new(installed.pending.host());
                        BatchTarget::Report(&mut batch)
                            .decode(source, installed.pending.host())
                            .inspect_err(|code| {
                                receiving_limit(*code, installed.pending.host(), receipt)
                            })?;
                        let confirmed = installed
                            .ingress
                            .accept_decoded(generation, &batch.entries, deadline, Some(work))
                            .map_err(|error| status(error, receipt))?;
                        timed_receipt(confirmed, deadline, receipt)
                    })?;
                receipt.flags = abi::NG_SAMPLE_WORK_ATTACHED;
                receipt.work_reserved_bytes = reserved as u64;
                outcome
            },
        )
    }
}

fn timed_receipt(
    confirmed: TimedIngressReceipt,
    deadline: Option<Instant>,
    result: &mut NgSampleBatchResult,
) -> Result<IngressReceipt, u32> {
    if let Some(deadline) = deadline {
        result.remaining_before_deadline_ns = deadline
            .checked_duration_since(confirmed.admitted_no_later_than)
            .filter(|remaining| !remaining.is_zero())
            .and_then(|remaining| u64::try_from(remaining.as_nanos()).ok())
            .ok_or(NG_STATUS_INVALID_BUFFER)?;
    }
    Ok(confirmed.receipt)
}

/// # Safety
/// The original endpoint is retained and the driver lends an exclusive result through return.
unsafe fn with_generation(
    context: *mut c_void,
    generation: NgSampleGeneration,
    result: *mut NgSampleBatchResult,
    receive: impl FnOnce(
        &Installed,
        IngressGeneration,
        &mut NgSampleBatchResult,
    ) -> Result<IngressReceipt, u32>,
) -> u32 {
    if result.is_null() || !result.is_aligned() {
        return NG_STATUS_INVALID_BUFFER;
    }
    // SAFETY: The calling driver exclusively lends this exact result through return.
    let receipt = unsafe {
        result.write(NgSampleBatchResult::default());
        &mut *result
    };
    // SAFETY: The driver retains this original installed channel through the synchronous call.
    let Some(installed) = (unsafe { Endpoint::<Installed>::accepting(context) }) else {
        return abi::NG_STATUS_SAMPLE_UNAVAILABLE;
    };
    let accepted = catch_unwind(AssertUnwindSafe(|| {
        let generation =
            IngressGeneration::try_from(generation).map_err(|_| abi::NG_STATUS_INVALID_BUFFER)?;
        installed
            .ingress
            .check_generation(generation)
            .map_err(|error| status(error, receipt))?;
        receive(installed, generation, receipt)
    }));
    match accepted {
        Ok(Ok(value)) => {
            receipt.accepted_samples = value.accepted_samples as u64;
            receipt.changed_samples = value.changed_samples as u64;
            NG_STATUS_OK
        }
        Ok(Err(code)) => code,
        Err(_) => abi::NG_STATUS_SAMPLE_UNAVAILABLE,
    }
}

fn receiving_limit(code: u32, pending: &ByteBudget, receipt: &mut NgSampleBatchResult) {
    if code == abi::NG_STATUS_SAMPLE_CAPACITY {
        receipt.byte_limit = pending.limit() as u64;
    }
}

fn status(error: IngressError, receipt: &mut NgSampleBatchResult) -> u32 {
    match error {
        IngressError::ObsoleteGeneration => abi::NG_STATUS_RESOURCE_RETIRED,
        IngressError::Inactive => abi::NG_STATUS_SAMPLE_INACTIVE,
        IngressError::RetirementUnconfirmed => abi::NG_STATUS_SAMPLE_RETIREMENT_UNCONFIRMED,
        IngressError::RevisionExhausted => abi::NG_STATUS_SAMPLE_REVISION_EXHAUSTED,
        IngressError::UnregisteredDevice { device_id } => {
            receipt.subject_id = device_id;
            abi::NG_STATUS_SAMPLE_UNREGISTERED_DEVICE
        }
        IngressError::UnregisteredPoint { point_id } => {
            receipt.subject_id = point_id;
            abi::NG_STATUS_SAMPLE_UNREGISTERED_POINT
        }
        IngressError::InvalidSample { point_id, .. } => {
            receipt.subject_id = point_id;
            abi::NG_STATUS_SAMPLE_INVALID
        }
        IngressError::TypeMismatch { point_id } => {
            receipt.subject_id = point_id;
            abi::NG_STATUS_SAMPLE_TYPE_MISMATCH
        }
        IngressError::UnsupportedEnvelope => abi::NG_STATUS_SAMPLE_UNSUPPORTED,
        IngressError::BudgetExceeded { limit, .. } => {
            receipt.byte_limit = limit as u64;
            abi::NG_STATUS_SAMPLE_CAPACITY
        }
        IngressError::AdmissionExpired => abi::NG_STATUS_SAMPLE_ADMISSION_EXPIRED,
        IngressError::MissingBaseline { point_id } => {
            receipt.subject_id = point_id;
            abi::NG_STATUS_SAMPLE_MISSING_BASELINE
        }
        _ => abi::NG_STATUS_SAMPLE_UNAVAILABLE,
    }
}

#[cfg(test)]
#[path = "../../tests/unit/collection_reception.rs"]
mod collection_reception;
