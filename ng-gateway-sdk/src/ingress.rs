//! Host acceptance of southward observations into authoritative current state.
//!
//! An acceptance receipt confirms host storage only. It does not acknowledge a
//! northward destination, broker, remote server, or persistent event journal.

use crate::{
    northward::NorthwardData,
    sample::{
        time::{ProtocolTimestamp, SourceTimeStatus},
        SampleOrigin, SourceQuality, TimeQuality,
    },
    value::NGValue,
};
use chrono::{DateTime, Utc};
use std::{
    fmt::Debug,
    sync::{
        atomic::{AtomicUsize, Ordering},
        Arc,
    },
    time::Instant,
};

/// Shared byte admission for collection results and report patch staging.
#[derive(Debug)]
pub struct PendingIngressBudget {
    limit: usize,
    used: AtomicUsize,
}

impl PendingIngressBudget {
    /// Create one gateway-wide pending-ingress budget.
    pub fn new(limit: usize) -> Self {
        Self {
            limit,
            used: AtomicUsize::new(0),
        }
    }

    /// Maximum bytes owned by pending ingress work at one time.
    pub const fn limit(&self) -> usize {
        self.limit
    }

    /// Bytes currently retained or staged across all owners.
    pub fn used_bytes(&self) -> usize {
        self.used.load(Ordering::Acquire)
    }

    /// Reserve bytes before retaining a result or staging a partial batch.
    pub fn reserve(self: &Arc<Self>, bytes: usize) -> Option<PendingIngressLease> {
        self.used
            .fetch_update(Ordering::AcqRel, Ordering::Acquire, |used| {
                used.checked_add(bytes).filter(|next| *next <= self.limit)
            })
            .ok()?;
        Some(PendingIngressLease {
            owner: Arc::clone(self),
            bytes,
        })
    }
}

/// RAII ownership of one exact pending-ingress byte charge.
pub struct PendingIngressLease {
    owner: Arc<PendingIngressBudget>,
    bytes: usize,
}

impl PendingIngressLease {
    /// Exact bytes held until this lease is dropped.
    pub const fn bytes(&self) -> usize {
        self.bytes
    }

    /// Extend this exact owner's charge before retaining more staged bytes.
    pub fn grow(&mut self, additional: usize) -> bool {
        if additional == 0 {
            return true;
        }
        let Some(next) = self.bytes.checked_add(additional) else {
            return false;
        };
        if self
            .owner
            .used
            .fetch_update(Ordering::AcqRel, Ordering::Acquire, |used| {
                used.checked_add(additional)
                    .filter(|total| *total <= self.owner.limit)
            })
            .is_err()
        {
            return false;
        }
        self.bytes = next;
        true
    }
}

impl Drop for PendingIngressLease {
    fn drop(&mut self) {
        self.owner.used.fetch_sub(self.bytes, Ordering::AcqRel);
    }
}

/// Host-issued fence captured once when a connection attempt starts.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct IngressGeneration {
    /// Host configuration binding, changed when the channel instance is replaced.
    pub config_epoch: u64,
    /// Connection attempt, changed before `Connector::connect` is called.
    pub session_epoch: u64,
}

/// Receipt for an atomic update to the host's latest-state store.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct IngressReceipt {
    /// Samples retained, including observations that merely refresh receipt time.
    pub accepted_samples: usize,
    /// Samples whose value, quality, freshness, or source identity changed.
    pub changed_samples: usize,
}

/// A deadline-bound admission linearized while the host holds its publication gate.
/// `admitted_at` is monotonic; a slow caller may receive this receipt after its
/// deadline even though the complete batch was admitted before it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TimedIngressReceipt {
    /// The host's atomic latest-state acceptance result.
    pub receipt: IngressReceipt,
    /// The instant after validation and budget reservation, before publication.
    pub admitted_at: Instant,
}

/// Source timestamp and clock evidence observed in one field update.
#[derive(Clone, Debug)]
pub struct SourceTimestamp {
    /// Timestamp supplied by the source device.
    pub time: DateTime<Utc>,
    /// Source clock quality, when supplied by the protocol.
    pub quality: Option<TimeQuality>,
}

/// Explicit source-time replacement in a partial observation; absence means unchanged.
#[derive(Clone, Debug)]
pub enum SourceTimeUpdate {
    /// Replace the complete source timestamp and accompanying clock quality.
    Provided(SourceTimestamp),
    /// Clear a previous timestamp using the source's explicit availability evidence.
    Unavailable(SourceTimeStatus),
}

/// Partial source observation merged only into an established current baseline.
/// Missing fields are unchanged, except a changed value without time evidence clears old time.
/// Protocol-level time is replaced per event.
#[derive(Clone, Debug)]
pub struct PointPatch {
    /// Device that owns this point in the current channel configuration.
    pub device_id: i32,
    /// Stable registered point identity.
    pub point_id: i32,
    /// Registered point key, checked again by the host.
    pub point_key: Arc<str>,
    /// New logical value, or unchanged when absent.
    pub value: Option<NGValue>,
    /// New source quality, or unchanged when absent.
    pub source_quality: Option<SourceQuality>,
    /// New source timestamp and quality, or unchanged when absent and the value did not change.
    pub source_time: Option<SourceTimeUpdate>,
    /// Typed protocol-level time; absence clears the previous event's protocol time.
    pub protocol_time: Option<ProtocolTimestamp>,
    /// Time the gateway received this observation.
    pub received_time: DateTime<Utc>,
    /// Exact configuration, association and report-source generation.
    pub origin: SampleOrigin,
}

/// Why the host could not atomically accept an observation batch.
#[derive(Debug, thiserror::Error)]
pub enum IngressError {
    /// This collection was superseded, completed or no longer owns its expected points.
    #[error("obsolete collection attempt")]
    ObsoleteCollection,
    /// The original collection deadline or cancellation boundary has been reached.
    #[error("collection deadline elapsed or collection was cancelled")]
    CollectionExpired,
    /// A deadline-bound baseline reached its deadline before host admission.
    #[error("sample ingress admission deadline elapsed")]
    AdmissionExpired,
    /// The channel is not currently attempting or maintaining a connection.
    #[error("sample ingress is inactive")]
    Inactive,
    /// The producer belongs to a replaced configuration or connection attempt.
    #[error("obsolete ingress generation")]
    ObsoleteGeneration,
    /// The device is absent or does not belong to this producer's channel.
    #[error("device {device_id} is not registered for this ingress")]
    UnregisteredDevice { device_id: i32 },
    /// The point is absent or belongs to another device/channel.
    #[error("point {point_id} is not registered for this ingress")]
    UnregisteredPoint { point_id: i32 },
    /// The configured key, category, type, or source binding does not match.
    #[error("point {point_id} does not match configuration: {reason}")]
    InvalidSample { point_id: i32, reason: &'static str },
    /// An observation cannot be represented by its registered logical type.
    #[error("point {point_id} sample type differs from its registered type")]
    TypeMismatch { point_id: i32 },
    /// Latest-state acceptance does not accept RPC replies or event-log messages.
    #[error("sample ingress accepts telemetry and attributes only")]
    UnsupportedEnvelope,
    /// A generation or state revision cannot safely advance.
    #[error("sample ingress revision exhausted")]
    RevisionExhausted,
    /// Retained samples would exceed an explicitly configured memory budget.
    #[error("sample ingress {scope} budget exceeds {limit} bytes")]
    BudgetExceeded { scope: &'static str, limit: usize },
    /// A partial observation cannot create a baseline or revive stale data.
    #[error("point {point_id} has no current matching baseline for a partial observation")]
    MissingBaseline { point_id: i32 },
    /// Host shutdown or a poisoned control-plane lock prevents safe acceptance.
    #[error("sample ingress host is unavailable")]
    Unavailable,
    /// An observer/recorder cannot establish the required generation withdrawal contract.
    #[error("sample ingress cannot confirm producer-generation retirement")]
    RetirementUnconfirmed,
}

/// The sole admission boundary for southward point state.
pub trait SampleIngress: Send + Sync + Debug {
    /// Capture once in connection initialization, before producing observations.
    /// Do not obtain a fresh generation immediately before every acceptance:
    /// an old connection must keep its old fence and be rejected after reconnect.
    fn generation(&self) -> Result<IngressGeneration, IngressError>;

    /// Permanently fence this exact producer generation and withdraw every matching
    /// Current sample while retaining its value, quality, source time and origin.
    /// Success confirms both obligations, even when the generation was superseded;
    /// newer generations must remain untouched. Failure is not a shutdown receipt:
    /// the producer must retain its owners and retry under its original stop deadline.
    fn retire_generation(&self, generation: IngressGeneration) -> Result<(), IngressError>;

    /// Validate and store every device envelope in one batch before returning success.
    /// Wake-up congestion cannot reject an already stored batch.
    fn accept(
        &self,
        generation: IngressGeneration,
        data: &[NorthwardData],
    ) -> Result<IngressReceipt, IngressError>;

    /// Admit the entire complete baseline before `deadline`, or publish none of
    /// it. The returned monotonic instant is the host's admission point and is
    /// suitable for protocol deadline checks after this synchronous call ends.
    fn accept_before(
        &self,
        generation: IngressGeneration,
        data: &[NorthwardData],
        deadline: Instant,
    ) -> Result<TimedIngressReceipt, IngressError>;

    /// Atomically merge source fields into complete host-owned point states.
    /// A partial update cannot establish Current or change source identity.
    fn accept_patches(
        &self,
        generation: IngressGeneration,
        patches: &[PointPatch],
    ) -> Result<IngressReceipt, IngressError>;
}
