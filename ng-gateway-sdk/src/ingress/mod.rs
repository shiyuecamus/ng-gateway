//! Host acceptance of southward observations into authoritative current state.
//!
//! An acceptance receipt confirms host storage only. It does not acknowledge a
//! northward destination, broker, remote server, or persistent event journal.

/// Decode a typed scalar while retaining its original byte domain.
pub mod scalar;

use crate::{
    admission::{ByteBudget, ByteLease},
    ffi::{abi::NG_STATUS_SAMPLE_CAPACITY, sample_work::NativeSampleWork},
    northward::NorthwardData,
};

use chrono::{DateTime, Utc};
use ng_gateway_models::{
    generation::{ConfigEpoch, SessionEpoch},
    sample::{
        time::{ProtocolTimestamp, SourceTimeStatus},
        SampleOrigin, SourceQuality, TimeQuality,
    },
    value::NGValue,
};
use std::{fmt::Debug, sync::Arc, time::Instant};

/// Source-owned admission for repeated host preparation under one captured
/// generation. A live source retains its bounded working high-water reservation
/// across retransmissions; temporary payloads must retire before returning a borrow.
pub struct IngressWork {
    /// Original source fence; this capability cannot follow a newer connection.
    generation: IngressGeneration,
    /// Last owned field, retained until the actual source has stopped.
    storage: IngressWorkStorage,
}

enum IngressWorkStorage {
    Local(ByteLease),
    Native {
        pending: ByteBudget,
        reservation: NativeSampleWork,
    },
}

impl IngressWork {
    /// Capture one source without allocating or reserving unused payload storage.
    pub fn new(generation: IngressGeneration, budget: &ByteBudget) -> Self {
        Self {
            generation,
            storage: IngressWorkStorage::Local(ByteLease::new(budget.clone())),
        }
    }

    /// Admit a complete simultaneous working footprint before any allocation.
    /// Repeated calls reuse credit; a changed source or byte domain is rejected.
    pub fn ensure(
        &mut self,
        generation: IngressGeneration,
        budget: &ByteBudget,
        bytes: usize,
    ) -> Result<(), IngressError> {
        if self.generation != generation {
            return Err(IngressError::ObsoleteGeneration);
        }
        let exhausted = || IngressError::BudgetExceeded {
            scope: "pending ingress bytes",
            limit: budget.limit(),
        };
        match &mut self.storage {
            IngressWorkStorage::Local(lease) if lease.is_admitted_by(budget) => {
                if lease.grow(bytes.saturating_sub(lease.bytes())) {
                    Ok(())
                } else {
                    Err(exhausted())
                }
            }
            IngressWorkStorage::Native {
                pending,
                reservation,
            } if pending.is_same_domain(budget) => reservation.ensure(bytes).map_err(|status| {
                if status == NG_STATUS_SAMPLE_CAPACITY {
                    exhausted()
                } else {
                    IngressError::Unavailable
                }
            }),
            _ => Err(IngressError::Unavailable),
        }
    }

    /// Working credit retained by this exact source until destruction.
    pub const fn reserved_bytes(&self) -> usize {
        match &self.storage {
            IngressWorkStorage::Local(lease) => lease.bytes(),
            IngressWorkStorage::Native { reservation, .. } => reservation.reserved_bytes(),
        }
    }

    /// Return failed-attempt growth only after all corresponding temporary
    /// allocations have retired. Successful source capacity remains reusable.
    pub fn rollback_to(&mut self, bytes: usize) -> Result<(), IngressError> {
        match &mut self.storage {
            IngressWorkStorage::Local(lease) => {
                if lease.shrink_to(bytes) {
                    Ok(())
                } else {
                    Err(IngressError::Unavailable)
                }
            }
            IngressWorkStorage::Native { reservation, .. } => reservation
                .rollback_to(bytes)
                .map_err(|_| IngressError::Unavailable),
        }
    }

    pub(crate) fn from_native(
        generation: IngressGeneration,
        pending: ByteBudget,
        reservation: NativeSampleWork,
    ) -> Self {
        Self {
            generation,
            storage: IngressWorkStorage::Native {
                pending,
                reservation,
            },
        }
    }

    pub(crate) fn native_reservation(
        &mut self,
        generation: IngressGeneration,
        original: &ByteBudget,
    ) -> Result<&mut NativeSampleWork, IngressError> {
        if self.generation != generation {
            return Err(IngressError::ObsoleteGeneration);
        }
        match &mut self.storage {
            IngressWorkStorage::Native {
                pending,
                reservation,
            } if pending.is_same_domain(original) => Ok(reservation),
            _ => Err(IngressError::Unavailable),
        }
    }
}

/// Host-issued fence captured once when a connection attempt starts.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct IngressGeneration {
    /// Host configuration binding, changed when the channel instance is replaced.
    pub config_epoch: ConfigEpoch,
    /// Connection attempt, changed before `Connector::connect` is called.
    pub session_epoch: SessionEpoch,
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
/// A caller can receive the receipt after the complete batch was already admitted.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TimedIngressReceipt {
    /// The host's atomic latest-state acceptance result.
    pub receipt: IngressReceipt,
    /// A monotonic upper bound for the actual admission, strictly before an applicable deadline.
    /// Local results contain the exact gate time. Native results account for cross-image sampling.
    pub admitted_no_later_than: Instant,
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
    /// Open source-owned reusable working credit in this ingress domain.
    fn open_work(
        &self,
        generation: IngressGeneration,
        pending: &ByteBudget,
    ) -> Result<IngressWork, IngressError> {
        Ok(IngressWork::new(generation, pending))
    }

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

    /// Admit using the original source's reusable host working reservation.
    /// Implementations must honor its generation and byte domain, and must not
    /// silently replace this capability with a fresh one-shot reservation.
    fn accept_with_work(
        &self,
        generation: IngressGeneration,
        data: &[NorthwardData],
        deadline: Option<Instant>,
        work: &mut IngressWork,
    ) -> Result<TimedIngressReceipt, IngressError>;

    /// Atomically merge source fields into complete host-owned point states.
    /// A partial update cannot establish Current or change source identity.
    fn accept_patches(
        &self,
        generation: IngressGeneration,
        patches: &[PointPatch],
    ) -> Result<IngressReceipt, IngressError>;
}
