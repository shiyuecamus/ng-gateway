//! Host-issued collection identity, complete coverage and retained result ownership.
//!
//! Returning a driver result does not acknowledge host acceptance. The collector
//! retains the attempt guard and this result until the authoritative ingress has
//! either accepted it or recorded its failure. No northward delivery is implied.
//! Construct results with [`output::CollectionOutput`] before allocating samples;
//! raw-data conversion and post-construction permit attachment are intentionally absent.

use ng_gateway_models::{
    key::{PointKey, SnapshotScope},
    value::NGValue,
};
pub mod compiled;
pub mod output;
pub mod plan;

use self::plan::CollectionPlan;
use crate::{
    admission::ByteLease,
    cancellation::Cancellation,
    error::{DriverError, DriverResult},
    ingress::IngressGeneration,
    northward::NorthwardData,
    southward::types::DataPointType,
};

use std::{
    fmt::{Debug, Formatter, Result as FmtResult},
    future::Future,
    sync::Arc,
    time::{Duration, Instant},
};
use tokio::{sync::OwnedSemaphorePermit, time};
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
    /// Dense generational point handle assigned by the host slot directory.
    pub key: PointKey,
    /// Fixed point namespace scope determined at configuration activation.
    pub scope: SnapshotScope,
    /// Configured key, not a driver-supplied replacement.
    pub point_key: Arc<str>,
    /// Expected telemetry or attribute namespace.
    pub kind: DataPointType,
}

/// One absolute collection deadline and its host-owned expected coverage.
#[derive(Clone, Debug)]
pub struct CollectionContext {
    identity: CollectionIdentity,
    plan: Arc<CollectionPlan>,
    deadline: Instant,
    cancel: Cancellation,
}

impl CollectionContext {
    /// Construct an immutable host capability; expired contexts never authorize work.
    pub fn new(
        identity: CollectionIdentity,
        plan: Arc<CollectionPlan>,
        deadline: Instant,
        cancel: CancellationToken,
    ) -> DriverResult<Self> {
        Self::from_cancellation(identity, plan, deadline, cancel.into())
    }

    pub(crate) fn from_cancellation(
        identity: CollectionIdentity,
        plan: Arc<CollectionPlan>,
        deadline: Instant,
        parent: Cancellation,
    ) -> DriverResult<Self> {
        if identity.attempt == 0 {
            return Err(invalid("collection attempt must be nonzero"));
        }
        let cancel =
            Cancellation::scope(Some(parent), plan.pending_budget.clone()).map_err(|error| {
                DriverError::ResourceExhausted {
                    resource: error.to_string(),
                }
            })?;
        Ok(Self {
            identity,
            plan,
            deadline,
            cancel,
        })
    }

    /// Return the original host identity without renewing its generation.
    pub fn identity(&self) -> CollectionIdentity {
        self.identity
    }
    /// Return the exact expected point set.
    pub fn expected(&self) -> &[CollectionPoint] {
        self.plan.points()
    }
    /// Share the original admitted plan across retries without rebuilding metadata.
    pub fn plan(&self) -> &Arc<CollectionPlan> {
        &self.plan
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
    pub fn cancellation(&self) -> &Cancellation {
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
            _ = time::sleep_until(self.deadline.into()) => { self.cancel.cancel(); Err(DriverError::Timeout(Duration::ZERO)) },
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
    cancel: &'a Cancellation,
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
    /// Single retained owners for shared String/Binary alias backing.
    _materials: Vec<NGValue>,
    /// Keep canonical key backing alive through final host disposition.
    plan_owner: Arc<CollectionPlan>,
    /// Native byte-domain credit retires after every payload and permit-vector allocation.
    byte_quota: Option<OwnedSemaphorePermit>,
    result_lease: ByteLease,
}

/// A rejected incoming native owner outlives the payload it was meant to protect.
struct PendingOutcomePermit {
    /// Payload and its existing guards retire first on failure.
    outcome: CollectionOutcome,
    /// Incoming guard has not yet entered the pre-admitted result storage.
    permit: Option<OwnedSemaphorePermit>,
}

impl Debug for CollectionOutcome {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> FmtResult {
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
    /// An identical list of IDs cannot authorize a result from a different plan.
    pub fn belongs_to(&self, context: &CollectionContext) -> bool {
        self.identity == context.identity() && Arc::ptr_eq(&self.plan_owner, context.plan())
    }

    /// Output credit held until host disposition; shared plan metadata is charged once separately.
    pub fn retained_bytes(&self) -> usize {
        self.result_lease.bytes()
    }

    /// Attach an independent native byte quota after final compaction, without allocating.
    pub fn with_byte_quota(self, permit: OwnedSemaphorePermit) -> DriverResult<Self> {
        let mut pending = PendingOutcomePermit {
            outcome: self,
            permit: Some(permit),
        };
        if pending.outcome.byte_quota.is_some() {
            return Err(invalid("native result byte quota is already attached"));
        }
        let permit = pending
            .permit
            .take()
            .ok_or_else(|| invalid("incoming native permit disappeared"))?;
        pending.outcome.byte_quota = Some(permit);
        Ok(pending.outcome)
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
