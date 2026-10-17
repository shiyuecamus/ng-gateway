//! Host-issued collection identity, complete coverage and retained result ownership.
//!
//! Returning a driver result does not acknowledge host acceptance. The collector
//! retains the attempt guard and this result until the authoritative ingress has
//! either accepted it or recorded its failure. No northward delivery is implied.

use crate::{
    error::{DriverError, DriverResult},
    ingress::{IngressGeneration, PendingIngressBudget, PendingIngressLease},
    northward::NorthwardData,
    sample::SampleUpdateKind,
    southward::{types::DataPointType, CollectItem},
};
use std::{
    collections::HashMap,
    fmt,
    future::Future,
    sync::Arc,
    time::{Duration, Instant},
};
use tokio::sync::OwnedSemaphorePermit;
use tokio_util::sync::CancellationToken;

/// A host-issued attempt identifier within one immutable connection binding.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CollectionIdentity {
    /// Configuration and connection fences captured before collection admission.
    pub generation: IngressGeneration,
    /// Nonzero, monotonically increasing host attempt number.
    pub attempt: u64,
}

/// The immutable configured identity of one expected observation.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CollectionPoint {
    /// Device owning this point.
    pub device_id: i32,
    /// Globally unique configured point identifier.
    pub point_id: i32,
    /// Configured key, not a driver-supplied replacement.
    pub point_key: Arc<str>,
    /// Expected telemetry or attribute namespace.
    pub kind: DataPointType,
}

impl CollectionPoint {
    /// Resolve all expected points before starting any driver or semaphore wait.
    pub fn from_items(items: &[CollectItem]) -> DriverResult<Arc<[Self]>> {
        let mut points = Vec::new();
        for (device, configured) in items {
            for point in configured.iter() {
                if point.device_id() != device.id() {
                    return Err(invalid("collection point belongs to another device"));
                }
                points.push(Self {
                    device_id: device.id(),
                    point_id: point.id(),
                    point_key: Arc::from(point.key()),
                    kind: point.r#type(),
                });
            }
        }
        Ok(points.into())
    }
}

/// One absolute collection deadline and its host-owned expected coverage.
#[derive(Clone, Debug)]
pub struct CollectionContext {
    identity: CollectionIdentity,
    expected: Arc<[CollectionPoint]>,
    deadline: Instant,
    cancel: CancellationToken,
    pending_budget: Arc<PendingIngressBudget>,
}

impl CollectionContext {
    /// Construct an immutable host capability; expired contexts never authorize work.
    pub fn new(
        identity: CollectionIdentity,
        expected: Arc<[CollectionPoint]>,
        deadline: Instant,
        cancel: CancellationToken,
        pending_budget: Arc<PendingIngressBudget>,
    ) -> DriverResult<Self> {
        if identity.attempt == 0 {
            return Err(invalid("collection attempt must be nonzero"));
        }
        let mut unique = HashMap::with_capacity(expected.len());
        for point in expected.iter() {
            if point.point_id <= 0
                || point.device_id <= 0
                || unique.insert(point.point_id, ()).is_some()
            {
                return Err(invalid("invalid or duplicate collection point"));
            }
        }
        Ok(Self {
            identity,
            expected,
            deadline,
            cancel,
            pending_budget,
        })
    }

    /// Return the original host identity without renewing its generation.
    pub fn identity(&self) -> CollectionIdentity {
        self.identity
    }
    /// Return the exact expected point set.
    pub fn expected(&self) -> &[CollectionPoint] {
        &self.expected
    }
    /// Restrict a driver-specific deadline without extending the host budget.
    pub fn with_deadline(mut self, deadline: Instant) -> Self {
        self.deadline = self.deadline.min(deadline);
        self
    }
    /// Return the original absolute deadline.
    pub fn deadline(&self) -> Instant {
        self.deadline
    }
    /// Return the shared cancellation signal used by native work owners.
    pub fn cancellation(&self) -> &CancellationToken {
        &self.cancel
    }
    /// Check permission to begin or continue work without extending its lifetime.
    pub fn remaining(&self) -> DriverResult<Duration> {
        if self.cancel.is_cancelled() {
            return Err(DriverError::ServiceUnavailable);
        }
        self.deadline
            .checked_duration_since(Instant::now())
            .filter(|duration| !duration.is_zero())
            .ok_or(DriverError::Timeout(Duration::ZERO))
    }
    /// Restrict a local operation timeout to the remaining host deadline.
    pub fn timeout(&self, local: Duration) -> DriverResult<Duration> {
        Ok(self.remaining()?.min(local))
    }
    /// Drive work under the original deadline. Native owners must also honor this
    /// context so dropping an awaiting caller cannot leave queued work authorized.
    pub async fn run<T>(&self, work: impl Future<Output = DriverResult<T>>) -> DriverResult<T> {
        self.remaining()?;
        let mut pending = PendingCollection {
            cancel: &self.cancel,
            completed: false,
        };
        let result = tokio::select! {
            biased;
            _ = self.cancel.cancelled() => Err(DriverError::ServiceUnavailable),
            _ = tokio::time::sleep_until(self.deadline.into()) => { self.cancel.cancel(); Err(DriverError::Timeout(Duration::ZERO)) },
            result = work => result,
        };
        pending.completed = true;
        // Cooperative timers cannot preempt a decode that completes in one poll.
        // Recheck the same deadline before returning a successful result.
        if result.is_ok() {
            if let Err(error) = self.remaining() {
                self.cancel.cancel();
                return Err(error);
            }
        }
        result
    }
}

struct PendingCollection<'a> {
    cancel: &'a CancellationToken,
    completed: bool,
}
impl Drop for PendingCollection<'_> {
    fn drop(&mut self) {
        if !self.completed {
            self.cancel.cancel();
        }
    }
}

/// Per-point evidence from a completed driver call.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PointCollectionStatus {
    /// A source observation was returned; source quality may still be invalid.
    Observed,
    /// The driver explicitly returned a freshness transition without an observation.
    Unavailable,
    /// No result was returned for this expected point.
    Missing,
}

/// Complete coverage entry, including points omitted by a partial native result.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PointCollectionResult {
    /// Configured point identifier.
    pub point_id: i32,
    /// What the driver actually returned for this point.
    pub status: PointCollectionStatus,
}

/// Evidence that the host has disposed of every point in a collection attempt.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CollectionReceipt {
    /// Samples stored in the authoritative current-state store.
    pub accepted_samples: usize,
    /// Points without an accepted observation, including missing results.
    pub failed_points: usize,
}

/// A result whose buffer permits remain owned until host disposition.
pub struct CollectionOutcome {
    identity: CollectionIdentity,
    data: Vec<NorthwardData>,
    coverage: Vec<PointCollectionResult>,
    permits: Vec<OwnedSemaphorePermit>,
    result_lease: PendingIngressLease,
}

impl fmt::Debug for CollectionOutcome {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("CollectionOutcome")
            .field("identity", &self.identity)
            .field("coverage", &self.coverage)
            .field("retained_permits", &self.permits.len())
            .field("retained_bytes", &self.result_lease.bytes())
            .finish_non_exhaustive()
    }
}

impl CollectionOutcome {
    /// Validate identity and enumerate complete coverage without acknowledging ingress.
    pub fn from_data(
        context: &CollectionContext,
        mut data: Vec<NorthwardData>,
    ) -> DriverResult<Self> {
        if data.len() > context.expected().len().saturating_mul(2).max(1) {
            return Err(invalid(
                "collection envelope count exceeds expected coverage",
            ));
        }
        let mut expected = context
            .expected()
            .iter()
            .enumerate()
            .map(|(index, point)| (point.point_id, (index, point)))
            .collect::<HashMap<_, _>>();
        let mut coverage = context
            .expected()
            .iter()
            .map(|point| PointCollectionResult {
                point_id: point.point_id,
                status: PointCollectionStatus::Missing,
            })
            .collect::<Vec<_>>();
        let mut retained_bytes = std::mem::size_of::<NorthwardData>()
            .saturating_mul(data.capacity())
            .saturating_add(
                std::mem::size_of::<PointCollectionResult>().saturating_mul(coverage.capacity()),
            );
        for envelope in &data {
            retained_bytes = retained_bytes.saturating_add(match envelope {
                NorthwardData::Telemetry(value) if value.metadata.is_empty() => {
                    value.device_name.capacity().saturating_add(
                        std::mem::size_of::<crate::sample::PointSample>()
                            .saturating_mul(value.values.capacity()),
                    )
                }
                NorthwardData::Attributes(value) => value.device_name.capacity().saturating_add(
                    std::mem::size_of::<crate::sample::PointSample>().saturating_mul(
                        value
                            .client_attributes
                            .capacity()
                            .saturating_add(value.shared_attributes.capacity())
                            .saturating_add(value.server_attributes.capacity()),
                    ),
                ),
                _ => {
                    return Err(invalid(
                        "collection accepts samples without discarded envelope metadata",
                    ))
                }
            });
            let groups = match envelope {
                NorthwardData::Telemetry(value) => [
                    (DataPointType::Telemetry, value.values.as_slice()),
                    (DataPointType::Attribute, &[]),
                    (DataPointType::Attribute, &[]),
                ],
                NorthwardData::Attributes(value) => [
                    (DataPointType::Attribute, value.client_attributes.as_slice()),
                    (DataPointType::Attribute, value.shared_attributes.as_slice()),
                    (DataPointType::Attribute, value.server_attributes.as_slice()),
                ],
                _ => return Err(invalid("collection returned a non-sample envelope")),
            };
            for (kind, samples) in groups {
                for sample in samples {
                    retained_bytes =
                        retained_bytes
                            .saturating_add(sample.point_key.len())
                            .saturating_add(
                                sample
                                    .origin
                                    .source_id
                                    .as_ref()
                                    .map_or(0, |source| source.len()),
                            )
                            .saturating_add(match &sample.value {
                                Some(crate::value::NGValue::String(value)) => value.len(),
                                Some(crate::value::NGValue::Binary(value)) => value.len(),
                                _ => 0,
                            })
                            .saturating_add(sample.source_quality.raw.as_ref().map_or(0, |raw| {
                                raw.bytes.len().saturating_add(raw.protocol.len())
                            }))
                            .saturating_add(
                                sample
                                    .time_quality
                                    .as_ref()
                                    .and_then(|quality| quality.raw.as_ref())
                                    .map_or(0, |raw| {
                                        raw.bytes.len().saturating_add(raw.protocol.len())
                                    }),
                            );
                    let (index, point) = expected.remove(&sample.point_id).ok_or_else(|| {
                        invalid("collection returned an unplanned or duplicate point")
                    })?;
                    if point.device_id != envelope.device_id()
                        || point.point_key != sample.point_key
                        || point.kind != kind
                    {
                        return Err(invalid(
                            "collection result differs from expected point identity",
                        ));
                    }
                    coverage[index].status = match sample.update_kind {
                        SampleUpdateKind::Observation => PointCollectionStatus::Observed,
                        SampleUpdateKind::Freshness => PointCollectionStatus::Unavailable,
                    };
                }
            }
        }
        let result_bytes = context
            .pending_budget
            .reserve(retained_bytes)
            .ok_or_else(|| DriverError::ResourceExhausted {
                resource: "retained collection result bytes".into(),
            })?;
        // A short Bytes slice must not keep an unaccounted large receive frame
        // alive across the FFI queue. Fully owned exact-size buffers remain zero-copy.
        for envelope in &mut data {
            let groups: [&mut [crate::sample::PointSample]; 3] = match envelope {
                NorthwardData::Telemetry(value) => [&mut value.values, &mut [], &mut []],
                NorthwardData::Attributes(value) => [
                    &mut value.client_attributes,
                    &mut value.shared_attributes,
                    &mut value.server_attributes,
                ],
                _ => return Err(invalid("collection accepts only point observations")),
            };
            for group in groups {
                for sample in group {
                    if let Some(crate::value::NGValue::Binary(value)) = &mut sample.value {
                        *value = match std::mem::take(value).try_into_mut() {
                            Ok(buffer) if buffer.capacity() == buffer.len() => buffer.freeze(),
                            Ok(buffer) => bytes::Bytes::copy_from_slice(&buffer),
                            Err(buffer) => bytes::Bytes::copy_from_slice(&buffer),
                        };
                    }
                }
            }
        }
        Ok(Self {
            identity: context.identity(),
            data,
            coverage,
            permits: Vec::new(),
            result_lease: result_bytes,
        })
    }
    /// Preserve a native buffer or result-count reservation through host acceptance.
    pub fn retain_permit(&mut self, permit: OwnedSemaphorePermit) {
        self.permits.push(permit);
    }
    /// Return the host identity this result belongs to.
    pub fn identity(&self) -> CollectionIdentity {
        self.identity
    }
    /// Inspect results without moving them out of their resource owner.
    pub fn data(&self) -> &[NorthwardData] {
        &self.data
    }
    /// Return one explicit disposition for every expected point.
    pub fn coverage(&self) -> &[PointCollectionResult] {
        &self.coverage
    }
    /// Whether every expected point returned an observation (not host acceptance).
    pub fn fully_observed(&self) -> bool {
        self.coverage
            .iter()
            .all(|point| point.status == PointCollectionStatus::Observed)
    }
}

fn invalid(reason: &str) -> DriverError {
    DriverError::ValidationError(reason.into())
}
