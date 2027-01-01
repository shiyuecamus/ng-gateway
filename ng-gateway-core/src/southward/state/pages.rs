//! Hot/cold dense 64-point state pages with budgeted compact payload backing.
//!
//! Scalar values live inline in [`SlotValue`] (`<= 24` bytes, 8-byte aligned).
//! `String` and `Binary` payloads use exact-capacity [`BudgetedText`] and
//! [`BudgetedBinary`] handles charged directly to the channel's [`ByteBudget`]
//! so small slices never pin large parent network buffers. Rare protocol
//! metadata (`RawQuality`, `TimeQuality`, `ProtocolTimestamp`, `source_id`)
//! lives in an optional cold `Shared<SlotEvidence>`.

use super::slots::PointStaticMeta;
use chrono::{DateTime, Utc};
use ng_gateway_models::{
    key::SnapshotScope,
    sample::{
        time::ProtocolTimestamp, FeedbackBasis, Freshness, PointSample, QualityValidity,
        RawQuality, RetainedBacking, SampleOrigin, SampleUpdateKind, SourceQuality, TimeQuality,
    },
    snapshot::{OriginEpochs, RevisionPair, SlotStateFlags},
    value::{binary::BinaryValue, NGValue},
};
use ng_gateway_runtime::{
    admission::{ByteBudget, ByteLease},
    allocation::Shared,
};
use std::{
    alloc::Layout,
    any::Any,
    array,
    io::{ErrorKind as StdErrorKind, Result as StdResult},
    mem::{align_of, size_of},
    ops::ControlFlow,
    ptr,
    sync::Arc,
};
use thiserror::Error;

/// Default number of dense point slots stored in one leaf page.
pub(crate) const DEFAULT_PAGE_SIZE: usize = 64;

/// Why an incoming sample or freshness update cannot replace an existing slot state.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Error)]
pub(crate) enum SampleRejection {
    /// Candidate belongs to an older configuration, session, or source epoch.
    #[error("obsolete sample generation")]
    ObsoleteGeneration,
    /// Competing producer attempted to write under the current epoch tuple.
    #[error("conflicting sample source")]
    ConflictingSource,
    /// Freshness update does not match the established source identity.
    #[error("freshness update does not match the observed source")]
    FreshnessSourceMismatch,
    /// Semantic or observation revision reached `u64::MAX` and failed closed.
    #[error("point revision exhausted")]
    RevisionExhausted,
}

#[derive(Debug)]
struct BudgetedTextInner {
    /// Exact-capacity UTF-8 text (`Arc<str>` has zero spare capacity).
    text: Arc<str>,
    /// Last field: releases physical bytes only after `text` drops.
    _lease: ByteLease,
}

/// Compact 8-byte budgeted handle for retained UTF-8 string values.
#[derive(Clone, Debug)]
pub(crate) struct BudgetedText(Arc<BudgetedTextInner>);

impl BudgetedText {
    /// Copy `text` into an exact-size allocation charged to `budget`.
    #[cfg(test)]
    pub(crate) fn try_new(budget: &ByteBudget, text: &str) -> StdResult<Self> {
        let str_bytes = arc_slice_bytes(text.len())?;
        let inner_bytes = arc_sized_bytes::<BudgetedTextInner>()?;
        let total = str_bytes
            .checked_add(inner_bytes)
            .ok_or(StdErrorKind::OutOfMemory)?;
        let lease = budget.reserve(total).ok_or(StdErrorKind::OutOfMemory)?;
        let owned: Arc<str> = Arc::from(text);
        Ok(Self(Arc::new(BudgetedTextInner {
            text: owned,
            _lease: lease,
        })))
    }

    /// Retain an already exact-capacity `Arc<str>` charged to `budget` without copying bytes.
    pub(crate) fn try_from_arc_str(budget: &ByteBudget, text: &Arc<str>) -> StdResult<Self> {
        let str_bytes = arc_slice_bytes(text.len())?;
        let inner_bytes = arc_sized_bytes::<BudgetedTextInner>()?;
        let total = str_bytes
            .checked_add(inner_bytes)
            .ok_or(StdErrorKind::OutOfMemory)?;
        let lease = budget.reserve(total).ok_or(StdErrorKind::OutOfMemory)?;
        Ok(Self(Arc::new(BudgetedTextInner {
            text: Arc::clone(text),
            _lease: lease,
        })))
    }

    /// Borrow the underlying UTF-8 text without allocating.
    pub(crate) fn as_str(&self) -> &str {
        self.0.text.as_ref()
    }

    /// Clone the underlying `Arc<str>` in O(1) without copying bytes.
    pub(crate) fn to_arc_str(&self) -> Arc<str> {
        Arc::clone(&self.0.text)
    }

    /// Clone the reference-counted lease owner so exported samples retain physical billing until last drop.
    pub(crate) fn owner_arc(&self) -> Arc<dyn Any + Send + Sync> {
        Arc::clone(&self.0) as Arc<dyn Any + Send + Sync>
    }
}

impl PartialEq for BudgetedText {
    fn eq(&self, other: &Self) -> bool {
        self.as_str() == other.as_str()
    }
}

impl Eq for BudgetedText {}

/// Budgeted handle for retained binary values whose exported [`BinaryValue`] clones carry the physical lease.
///
/// Wrapped in `Arc<BinaryValue>` so `SlotValue` stays compact (`<= 24` bytes) while every
/// exported `BinaryValue` clone shares the underlying `Bytes::from_owner` lease until last drop.
#[derive(Clone, Debug)]
pub(crate) struct BudgetedBinary(Arc<BinaryValue>);

impl BudgetedBinary {
    /// Copy `bytes` into an exact-capacity compact `Box<[u8]>` charged to `budget`.
    ///
    /// The physical [`ByteLease`] lives inside the `Bytes` owner vtable so detached
    /// [`BinaryValue`] clones stay billed until the very last holder drops.
    pub(crate) fn try_new(budget: &ByteBudget, bytes: &BinaryValue) -> StdResult<Self> {
        let owner = BinaryValue::retained_layout::<ByteLease>(bytes.len())
            .ok_or(StdErrorKind::OutOfMemory)?;
        let total = arc_sized_bytes::<BinaryValue>()?
            .checked_add(owner)
            .ok_or(StdErrorKind::OutOfMemory)?;
        let lease = budget.reserve(total).ok_or(StdErrorKind::OutOfMemory)?;
        let value = bytes
            .try_with_retention(lease)
            .map_err(|_| StdErrorKind::OutOfMemory)?;
        Ok(Self(Arc::new(value)))
    }

    /// Borrow raw payload bytes without allocating.
    pub(crate) fn as_slice(&self) -> &[u8] {
        self.0.as_ref().as_ref()
    }

    /// Clone the underlying lease-carrying `BinaryValue` in O(1) without copying bytes.
    pub(crate) fn to_binary_value(&self) -> BinaryValue {
        (*self.0).clone()
    }
}

impl PartialEq for BudgetedBinary {
    fn eq(&self, other: &Self) -> bool {
        self.as_slice() == other.as_slice()
    }
}

impl Eq for BudgetedBinary {}

/// Compact inline value representation stored inside hot state pages.
///
/// `Int128` is stored in little-endian byte form so the enum stays 8-byte aligned
/// and `<= 24` bytes total (half the size of `NGValue`).
#[derive(Clone, Debug, Default)]
pub(crate) enum SlotValue {
    /// No value observed or value explicitly absent.
    #[default]
    None,
    /// Boolean scalar.
    Boolean(bool),
    /// Signed 8-bit integer.
    Int8(i8),
    /// Unsigned 8-bit integer.
    UInt8(u8),
    /// Signed 16-bit integer.
    Int16(i16),
    /// Unsigned 16-bit integer.
    UInt16(u16),
    /// Signed 32-bit integer.
    Int32(i32),
    /// Unsigned 32-bit integer.
    UInt32(u32),
    /// Signed 64-bit integer.
    Int64(i64),
    /// Unsigned 64-bit integer.
    UInt64(u64),
    /// Exact signed 128-bit integer in little-endian bytes (8-byte aligned enum).
    Int128([u8; 16]),
    /// IEEE-754 single-precision float stored as exact raw bits.
    Float32(u32),
    /// IEEE-754 double-precision float stored as exact raw bits.
    Float64(u64),
    /// Millisecond Unix timestamp.
    Timestamp(i64),
    /// Budgeted compact UTF-8 text handle (8 bytes).
    String(BudgetedText),
    /// Budgeted compact binary payload handle (8 bytes).
    Binary(BudgetedBinary),
}

const _: () = assert!(size_of::<SlotValue>() <= 24);
const _: () = assert!(align_of::<SlotValue>() <= 8);

impl SlotValue {
    /// Convert an optional `NGValue` into a compact budgeted `SlotValue`.
    pub(crate) fn try_from_ng(budget: &ByteBudget, value: Option<&NGValue>) -> StdResult<Self> {
        Ok(match value {
            None => Self::None,
            Some(NGValue::Boolean(v)) => Self::Boolean(*v),
            Some(NGValue::Int8(v)) => Self::Int8(*v),
            Some(NGValue::UInt8(v)) => Self::UInt8(*v),
            Some(NGValue::Int16(v)) => Self::Int16(*v),
            Some(NGValue::UInt16(v)) => Self::UInt16(*v),
            Some(NGValue::Int32(v)) => Self::Int32(*v),
            Some(NGValue::UInt32(v)) => Self::UInt32(*v),
            Some(NGValue::Int64(v)) => Self::Int64(*v),
            Some(NGValue::UInt64(v)) => Self::UInt64(*v),
            Some(NGValue::Int128(v)) => Self::Int128(v.to_le_bytes()),
            Some(NGValue::Float32(v)) => Self::Float32(v.to_bits()),
            Some(NGValue::Float64(v)) => Self::Float64(v.to_bits()),
            Some(NGValue::Timestamp(v)) => Self::Timestamp(*v),
            Some(NGValue::String(v)) => Self::String(BudgetedText::try_from_arc_str(budget, v)?),
            Some(NGValue::Binary(v)) => Self::Binary(BudgetedBinary::try_new(budget, v)?),
        })
    }

    /// Materialize an `Option<NGValue>` without copying `String` or `Binary` payloads.
    pub(crate) fn to_ng_value(&self) -> Option<NGValue> {
        match self {
            Self::None => None,
            Self::Boolean(v) => Some(NGValue::Boolean(*v)),
            Self::Int8(v) => Some(NGValue::Int8(*v)),
            Self::UInt8(v) => Some(NGValue::UInt8(*v)),
            Self::Int16(v) => Some(NGValue::Int16(*v)),
            Self::UInt16(v) => Some(NGValue::UInt16(*v)),
            Self::Int32(v) => Some(NGValue::Int32(*v)),
            Self::UInt32(v) => Some(NGValue::UInt32(*v)),
            Self::Int64(v) => Some(NGValue::Int64(*v)),
            Self::UInt64(v) => Some(NGValue::UInt64(*v)),
            Self::Int128(bytes) => Some(NGValue::Int128(i128::from_le_bytes(*bytes))),
            Self::Float32(bits) => Some(NGValue::Float32(f32::from_bits(*bits))),
            Self::Float64(bits) => Some(NGValue::Float64(f64::from_bits(*bits))),
            Self::Timestamp(v) => Some(NGValue::Timestamp(*v)),
            Self::String(text) => Some(NGValue::String(text.to_arc_str())),
            Self::Binary(bin) => Some(NGValue::Binary(bin.to_binary_value())),
        }
    }

    /// Exact bitwise equality preserving IEEE-754 NaN payloads and signed zeros.
    pub(crate) fn same_as(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::None, Self::None) => true,
            (Self::Boolean(a), Self::Boolean(b)) => a == b,
            (Self::Int8(a), Self::Int8(b)) => a == b,
            (Self::UInt8(a), Self::UInt8(b)) => a == b,
            (Self::Int16(a), Self::Int16(b)) => a == b,
            (Self::UInt16(a), Self::UInt16(b)) => a == b,
            (Self::Int32(a), Self::Int32(b)) => a == b,
            (Self::UInt32(a), Self::UInt32(b)) => a == b,
            (Self::Int64(a), Self::Int64(b)) => a == b,
            (Self::UInt64(a), Self::UInt64(b)) => a == b,
            (Self::Int128(a), Self::Int128(b)) => a == b,
            (Self::Float32(a), Self::Float32(b)) => a == b,
            (Self::Float64(a), Self::Float64(b)) => a == b,
            (Self::Timestamp(a), Self::Timestamp(b)) => a == b,
            (Self::String(a), Self::String(b)) => a == b,
            (Self::Binary(a), Self::Binary(b)) => a == b,
            _ => false,
        }
    }

    /// Compare directly against an optional `NGValue` without allocating.
    pub(crate) fn same_as_ng(&self, other: Option<&NGValue>) -> bool {
        match (self, other) {
            (Self::None, None) => true,
            (Self::Boolean(a), Some(NGValue::Boolean(b))) => a == b,
            (Self::Int8(a), Some(NGValue::Int8(b))) => a == b,
            (Self::UInt8(a), Some(NGValue::UInt8(b))) => a == b,
            (Self::Int16(a), Some(NGValue::Int16(b))) => a == b,
            (Self::UInt16(a), Some(NGValue::UInt16(b))) => a == b,
            (Self::Int32(a), Some(NGValue::Int32(b))) => a == b,
            (Self::UInt32(a), Some(NGValue::UInt32(b))) => a == b,
            (Self::Int64(a), Some(NGValue::Int64(b))) => a == b,
            (Self::UInt64(a), Some(NGValue::UInt64(b))) => a == b,
            (Self::Int128(a), Some(NGValue::Int128(b))) => *a == b.to_le_bytes(),
            (Self::Float32(a), Some(NGValue::Float32(b))) => *a == b.to_bits(),
            (Self::Float64(a), Some(NGValue::Float64(b))) => *a == b.to_bits(),
            (Self::Timestamp(a), Some(NGValue::Timestamp(b))) => a == b,
            (Self::String(a), Some(NGValue::String(b))) => a.as_str() == b.as_ref(),
            (Self::Binary(a), Some(NGValue::Binary(b))) => a.as_slice() == b.as_ref(),
            _ => false,
        }
    }
}

/// Optional cold protocol metadata shared out-of-line only when present.
#[derive(Debug)]
pub(crate) struct SlotEvidence {
    /// Original protocol quality bits when supplied.
    pub(crate) raw_quality: Option<RawQuality>,
    /// Source clock quality evidence when supplied.
    pub(crate) time_quality: Option<TimeQuality>,
    /// Protocol-level clock evidence distinct from `source_time`.
    pub(crate) protocol_time: Option<ProtocolTimestamp>,
    /// Stable producer source binding identifier when supplied.
    pub(crate) source_id: Option<Arc<str>>,
    /// Last field: retains physical heap charge for nested Arc slices until drop.
    _extra_lease: ByteLease,
}

impl SlotEvidence {
    /// Construct cold evidence charged to `budget`, or return `Ok(None)` when all fields are absent.
    pub(crate) fn try_from_sample(
        budget: &ByteBudget,
        sample: &PointSample,
    ) -> StdResult<Option<Shared<Self>>> {
        let raw_quality = sample.source_quality.raw.clone();
        let time_quality = sample.time_quality.clone();
        let protocol_time = sample.protocol_time;
        let source_id = sample.origin.source_id.clone();
        if raw_quality.is_none()
            && time_quality.is_none()
            && protocol_time.is_none()
            && source_id.is_none()
        {
            return Ok(None);
        }
        let extra_bytes = evidence_heap_bytes(
            raw_quality.as_ref(),
            time_quality.as_ref(),
            source_id.as_ref(),
        )?;
        let extra_lease = budget
            .reserve(extra_bytes)
            .ok_or(StdErrorKind::OutOfMemory)?;
        let shared = Shared::try_new(budget, || Self {
            raw_quality,
            time_quality,
            protocol_time,
            source_id,
            _extra_lease: extra_lease,
        })?;
        Ok(Some(shared))
    }

    /// Compare semantic fields of cold evidence (deliberately ignoring `protocol_time`).
    pub(crate) fn same_semantic(&self, other: Option<&Self>) -> bool {
        match other {
            Some(right) => {
                self.raw_quality == right.raw_quality
                    && self.time_quality == right.time_quality
                    && self.source_id == right.source_id
            }
            None => {
                self.raw_quality.is_none()
                    && self.time_quality.is_none()
                    && self.source_id.is_none()
            }
        }
    }
}

/// Dense hot state stored for one point slot inside a leaf [`StatePage`].
#[derive(Clone, Debug)]
pub(crate) struct SlotState {
    /// Inline scalar or compact 8-byte budgeted payload handle.
    pub(crate) value: SlotValue,
    /// Lossless bit-packed validity, freshness, clock status, test flag, update kind, and scope.
    pub(crate) flags: SlotStateFlags,
    /// Logical retained sample byte charge used by `RetainedStateQuotaOwner`.
    pub(crate) logical_bytes: u32,
    /// Source-supplied timestamp, strictly independent of gateway receipt clock.
    pub(crate) source_time: Option<DateTime<Utc>>,
    /// Gateway receipt wall clock for the latest observation.
    pub(crate) received_time: Option<DateTime<Utc>>,
    /// Wall clock when this slot's semantic state last changed.
    pub(crate) state_changed_at: DateTime<Utc>,
    /// Monotonic local millisecond clock of the most recent source observation.
    pub(crate) last_observed_ms: u64,
    /// Only the admitted polling path can supply this proof.
    pub(crate) complete_read: bool,
    /// Independent semantic and observation revision counters.
    pub(crate) revisions: RevisionPair,
    /// Compact inline origin generation epochs (`0` = absent).
    pub(crate) origin_epochs: OriginEpochs,
    /// Monotonic `ChannelStateVersion::version` at which this slot was last mutated.
    ///
    /// Stamped atomically in `ChannelStateVersion::try_next` so multi-version WS deltas
    /// (`v10 -> v11(A) -> v12(B)`) identify every point modified strictly after `base_version`
    /// without retaining any historical `ChannelStateVersion`.
    pub(crate) last_channel_version: u64,
    /// Optional out-of-line cold protocol evidence (`None` on scalar hot paths).
    pub(crate) evidence: Option<Shared<SlotEvidence>>,
}

impl Default for SlotState {
    fn default() -> Self {
        Self::empty()
    }
}

impl SlotState {
    /// Only current, finite observations with the explicitly requested
    /// quality proof can establish a feedback or commissioning fact.
    pub(crate) fn qualifies(&self, basis: FeedbackBasis) -> bool {
        if self.flags.update_kind() != SampleUpdateKind::Observation
            || self.flags.freshness() != Freshness::Current
            || self.flags.source_test() == Some(true)
            || self.received_time.is_none()
        {
            return false;
        }
        let usable = match self.value {
            SlotValue::None => false,
            SlotValue::Float32(bits) => f32::from_bits(bits).is_finite(),
            SlotValue::Float64(bits) => f64::from_bits(bits).is_finite(),
            _ => true,
        };
        usable
            && match basis {
                FeedbackBasis::SourceGood => self.flags.validity() == QualityValidity::Good,
                FeedbackBasis::CompleteRead => {
                    self.complete_read
                        && self.flags.validity() == QualityValidity::Unknown
                        && self
                            .evidence
                            .as_ref()
                            .is_none_or(|original| original.raw_quality.is_none())
                }
            }
    }

    /// Construct an empty unpopulated slot placeholder.
    pub(crate) fn empty() -> Self {
        Self {
            value: SlotValue::None,
            flags: SlotStateFlags::default(),
            logical_bytes: 0,
            source_time: None,
            received_time: None,
            state_changed_at: DateTime::<Utc>::UNIX_EPOCH,
            last_observed_ms: 0,
            complete_read: false,
            revisions: RevisionPair::default(),
            origin_epochs: OriginEpochs::default(),
            last_channel_version: 0,
            evidence: None,
        }
    }

    /// Build the first admitted state for an unpopulated slot.
    pub(crate) fn try_initial(
        budget: &ByteBudget,
        scope: SnapshotScope,
        sample: &PointSample,
        logical_bytes: usize,
        now_ms: u64,
    ) -> StdResult<Self> {
        let value = SlotValue::try_from_ng(budget, sample.value.as_ref())?;
        let evidence = SlotEvidence::try_from_sample(budget, sample)?;
        let observation = matches!(sample.update_kind, SampleUpdateKind::Observation);
        let flags = SlotStateFlags::pack(
            sample.source_quality.validity,
            sample.freshness,
            sample.source_time_status,
            sample.source_quality.test,
            sample.update_kind,
            scope,
            sample.value_type.is_some(),
        );
        let origin_epochs = OriginEpochs::from(&sample.origin);
        Ok(Self {
            value,
            flags,
            logical_bytes: u32::try_from(logical_bytes).unwrap_or(u32::MAX),
            source_time: sample.source_time,
            received_time: sample.received_time,
            state_changed_at: sample.state_changed_at,
            last_observed_ms: if observation { now_ms } else { 0 },
            complete_read: false,
            revisions: RevisionPair {
                semantic: 1,
                observation: u64::from(observation),
            },
            origin_epochs,
            last_channel_version: 0,
            evidence,
        })
    }

    /// Project one incoming sample against this existing slot state.
    ///
    /// Returns `(next_slot, semantically_changed)` while preserving all origin fencing,
    /// freshness promotion rules, independent receipt/change clocks, and checked revisions.
    pub(crate) fn project_sample(
        &self,
        budget: &ByteBudget,
        scope: SnapshotScope,
        incoming: &PointSample,
        logical_bytes: usize,
        now_ms: u64,
    ) -> Result<StdResult<(Self, bool)>, SampleRejection> {
        let incoming_epochs = OriginEpochs::from(&incoming.origin);
        let current_source_id = self.source_id();
        validate_origin(
            self.origin_epochs,
            current_source_id,
            incoming_epochs,
            incoming.origin.source_id.as_deref(),
        )?;

        let observation = matches!(incoming.update_kind, SampleUpdateKind::Observation);
        let candidate = match incoming.update_kind {
            SampleUpdateKind::Observation => {
                // Reuse existing budgeted text/binary/evidence handles when unchanged to avoid allocation.
                let value = if self.value.same_as_ng(incoming.value.as_ref()) {
                    self.value.clone()
                } else {
                    match SlotValue::try_from_ng(budget, incoming.value.as_ref()) {
                        Ok(value) => value,
                        Err(error) => return Ok(Err(error)),
                    }
                };
                let evidence =
                    match reuse_or_build_evidence(budget, self.evidence.as_ref(), incoming) {
                        Ok(evidence) => evidence,
                        Err(error) => return Ok(Err(error)),
                    };
                let flags = SlotStateFlags::pack(
                    incoming.source_quality.validity,
                    incoming.freshness,
                    incoming.source_time_status,
                    incoming.source_quality.test,
                    SampleUpdateKind::Observation,
                    scope,
                    incoming.value_type.is_some(),
                );
                Self {
                    value,
                    flags,
                    logical_bytes: u32::try_from(logical_bytes).unwrap_or(u32::MAX),
                    source_time: incoming.source_time,
                    received_time: incoming.received_time,
                    state_changed_at: incoming.state_changed_at,
                    last_observed_ms: self.last_observed_ms,
                    complete_read: false,
                    revisions: self.revisions,
                    origin_epochs: incoming_epochs,
                    last_channel_version: self.last_channel_version,
                    evidence,
                }
            }
            SampleUpdateKind::SourceGap | SampleUpdateKind::Freshness => {
                if (incoming.update_kind == SampleUpdateKind::SourceGap
                    && incoming.freshness != Freshness::Stale)
                    || (self.flags.update_kind() == SampleUpdateKind::SourceGap
                        && incoming.freshness == Freshness::Current)
                {
                    return Err(SampleRejection::FreshnessSourceMismatch);
                }
                let same_observation_origin = self.origin_epochs == incoming_epochs
                    && current_source_id == incoming.origin.source_id.as_deref();
                let same_source_in_new_session = incoming.freshness != Freshness::Current
                    && incoming_epochs.config_epoch == self.origin_epochs.config_epoch
                    && current_source_id == incoming.origin.source_id.as_deref()
                    && incoming_epochs.source_epoch == self.origin_epochs.source_epoch
                    && incoming_epochs.session_epoch > self.origin_epochs.session_epoch;
                if !same_observation_origin && !same_source_in_new_session {
                    return Err(SampleRejection::FreshnessSourceMismatch);
                }
                let mut next = self.clone();
                if incoming.update_kind == SampleUpdateKind::SourceGap {
                    next.flags = next.flags.with_gap();
                    next.state_changed_at = incoming.state_changed_at;
                    next.complete_read = false;
                } else if next.flags.update_kind() != SampleUpdateKind::SourceGap
                    && next.flags.freshness() != incoming.freshness
                {
                    next.flags = next.flags.with_freshness(incoming.freshness);
                    next.state_changed_at = incoming.state_changed_at;
                }
                next
            }
        };

        let changed = !self.has_same_semantic_state(&candidate);
        let semantic = if changed {
            self.revisions
                .checked_next_semantic()
                .ok_or(SampleRejection::RevisionExhausted)?
        } else {
            self.revisions.semantic
        };
        let (observation_rev, last_observed_ms) = if observation {
            (
                self.revisions
                    .checked_next_observation()
                    .ok_or(SampleRejection::RevisionExhausted)?,
                now_ms,
            )
        } else {
            (self.revisions.observation, self.last_observed_ms)
        };

        let mut finalized = candidate;
        if !changed {
            finalized.state_changed_at = self.state_changed_at;
        }
        finalized.revisions = RevisionPair {
            semantic,
            observation: observation_rev,
        };
        finalized.last_observed_ms = last_observed_ms;
        Ok(Ok((finalized, changed)))
    }

    /// Apply a host-initiated freshness transition without allocating new payloads.
    pub(crate) fn project_freshness(
        &self,
        freshness: Freshness,
        changed_at: DateTime<Utc>,
    ) -> Result<(Self, bool), SampleRejection> {
        if self.flags.update_kind() == SampleUpdateKind::SourceGap
            && freshness == Freshness::Current
        {
            return Err(SampleRejection::FreshnessSourceMismatch);
        }
        if self.flags.with_freshness(freshness) == self.flags || self.flags.freshness() == freshness
        {
            return Ok((self.clone(), false));
        }
        let semantic = self
            .revisions
            .checked_next_semantic()
            .ok_or(SampleRejection::RevisionExhausted)?;
        let mut next = self.clone();
        next.flags = next.flags.with_freshness(freshness);
        next.state_changed_at = changed_at;
        next.revisions.semantic = semantic;
        Ok((next, true))
    }

    /// Borrow optional source identifier from cold evidence.
    pub(crate) fn source_id(&self) -> Option<&str> {
        self.evidence
            .as_ref()
            .and_then(|evidence| evidence.source_id.as_deref())
    }

    /// Compare semantic state matching `PointSample::has_same_state` bit-for-bit.
    pub(crate) fn has_same_semantic_state(&self, other: &Self) -> bool {
        self.flags.semantic_bits() == other.flags.semantic_bits()
            && self.value.same_as(&other.value)
            && self.source_time == other.source_time
            && self.origin_epochs == other.origin_epochs
            && same_semantic_evidence(self.evidence.as_deref(), other.evidence.as_deref())
    }

    /// Reconstruct a lossless [`PointSample`] carrying physical backing leases until last drop.
    pub(crate) fn to_point_sample(&self, meta: &PointStaticMeta) -> PointSample {
        let value = self.value.to_ng_value();
        let value_type = match &value {
            Some(v) => Some(v.data_type()),
            None if self.flags.has_value_type() => Some(meta.logical_data_type),
            None => None,
        };
        let (raw_quality, time_quality, protocol_time, source_id) = match &self.evidence {
            Some(evidence) => (
                evidence.raw_quality.clone(),
                evidence.time_quality.clone(),
                evidence.protocol_time,
                evidence.source_id.clone(),
            ),
            None => (None, None, None, None),
        };
        let retained_backing = match (&self.value, &self.evidence) {
            (SlotValue::String(text), Some(evidence)) => {
                RetainedBacking::from_owner(Arc::new((text.clone(), evidence.clone())))
            }
            (SlotValue::String(text), None) => RetainedBacking::from_owner(text.owner_arc()),
            (_, Some(evidence)) => RetainedBacking::from_owner(Arc::new(evidence.clone())),
            (_, None) => RetainedBacking::default(),
        };
        PointSample {
            point_id: meta.point_id,
            point_key: Arc::clone(&meta.point_key),
            value,
            value_type,
            source_quality: SourceQuality {
                validity: self.flags.validity(),
                raw: raw_quality,
                test: self.flags.source_test(),
            },
            freshness: self.flags.freshness(),
            source_time: self.source_time,
            source_time_status: self.flags.time_status(),
            time_quality,
            protocol_time,
            received_time: self.received_time,
            state_changed_at: self.state_changed_at,
            origin: SampleOrigin {
                source_id,
                config_epoch: self.origin_epochs.config_epoch,
                session_epoch: self.origin_epochs.session_epoch,
                source_epoch: self.origin_epochs.source_epoch,
            },
            update_kind: self.flags.update_kind(),
            retained_backing,
        }
    }
}

/// Fixed-size dense leaf page holding up to `P` point slots (`P <= 64`, default `64`).
///
/// `present_mask` bit `i` indicates whether `slots[i]` holds an admitted state,
/// allowing O(popcount) iteration via `trailing_zeros()`.
#[derive(Clone, Debug)]
pub(crate) struct StatePage<const P: usize = DEFAULT_PAGE_SIZE> {
    /// Bitmask of populated slots within `0..P`.
    pub(crate) present_mask: u64,
    pub(crate) populated: [u32; SnapshotScope::COUNT],
    pub(crate) max_version: u64,
    /// Per-slot retirement cuts share the leaf's admission and immutable lifetime.
    pub(crate) last_loss: [u64; P],
    /// Batch-shared acceptance wall-clock timestamp (Unix nanoseconds).
    pub(crate) last_batch_accepted_ns: i64,
    /// Dense inline slot storage.
    pub(crate) slots: [SlotState; P],
}

impl<const P: usize> StatePage<P> {
    /// Create an empty page with all slots absent.
    pub(crate) fn empty() -> Self {
        Self {
            present_mask: 0,
            populated: [0; SnapshotScope::COUNT],
            max_version: 0,
            last_loss: [0; P],
            last_batch_accepted_ns: 0,
            slots: array::from_fn(|_| SlotState::empty()),
        }
    }

    /// Check whether slot `offset` within this page holds an admitted observation.
    pub(crate) fn is_present(&self, offset: usize) -> bool {
        offset < P && (self.present_mask & (1u64 << offset)) != 0
    }

    /// Borrow slot `offset` if populated.
    pub(crate) fn get(&self, offset: usize) -> Option<&SlotState> {
        if self.is_present(offset) {
            self.slots.get(offset)
        } else {
            None
        }
    }

    /// Write slot `offset` and mark it present.
    pub(crate) fn set(&mut self, offset: usize, state: SlotState) {
        if let Some(target) = self.slots.get_mut(offset) {
            if self.present_mask & (1u64 << offset) != 0 {
                if target.flags.freshness() == Freshness::Current
                    && state.flags.freshness() != Freshness::Current
                {
                    self.last_loss[offset] = state.last_channel_version;
                }
                self.populated[target.flags.scope().index()] -= 1;
            }
            self.populated[state.flags.scope().index()] += 1;
            self.max_version = self.max_version.max(state.last_channel_version);
            *target = state;
            self.present_mask |= 1u64 << offset;
        }
    }

    /// Build a bitmask covering `[start_offset, end_offset)` clamped to `0..P`.
    pub(crate) fn window_mask(start_offset: usize, end_offset: usize) -> u64 {
        let start = start_offset.min(P);
        let end = end_offset.min(P);
        if start >= end {
            return 0;
        }
        let width = end - start;
        let low = if width >= 64 {
            u64::MAX
        } else {
            (1u64 << width) - 1
        };
        low << start
    }

    /// Visit every populated slot in `[start_offset, end_offset)` using bit-scanning.
    pub(crate) fn visit_window(
        &self,
        start_offset: usize,
        end_offset: usize,
        mut visit: impl FnMut(usize, &SlotState) -> ControlFlow<()>,
    ) -> ControlFlow<()> {
        let mut mask = self.present_mask & Self::window_mask(start_offset, end_offset);
        while mask != 0 {
            let offset = mask.trailing_zeros() as usize;
            if let Some(slot) = self.slots.get(offset) {
                visit(offset, slot)?;
            }
            mask &= mask - 1;
        }
        ControlFlow::Continue(())
    }
}

fn validate_origin(
    current: OriginEpochs,
    current_source: Option<&str>,
    incoming: OriginEpochs,
    incoming_source: Option<&str>,
) -> Result<(), SampleRejection> {
    if incoming < current {
        return Err(SampleRejection::ObsoleteGeneration);
    }
    if incoming == current && incoming_source != current_source {
        return Err(SampleRejection::ConflictingSource);
    }
    Ok(())
}

fn same_semantic_evidence(left: Option<&SlotEvidence>, right: Option<&SlotEvidence>) -> bool {
    match (left, right) {
        (None, None) => true,
        (Some(a), Some(b)) => ptr::eq(a, b) || a.same_semantic(Some(b)),
        (Some(a), None) => a.same_semantic(None),
        (None, Some(b)) => b.same_semantic(None),
    }
}

fn reuse_or_build_evidence(
    budget: &ByteBudget,
    existing: Option<&Shared<SlotEvidence>>,
    sample: &PointSample,
) -> StdResult<Option<Shared<SlotEvidence>>> {
    if let Some(current) = existing {
        if current.raw_quality == sample.source_quality.raw
            && current.time_quality == sample.time_quality
            && current.protocol_time == sample.protocol_time
            && current.source_id == sample.origin.source_id
        {
            return Ok(Some(Shared::clone(current)));
        }
    }
    SlotEvidence::try_from_sample(budget, sample)
}

fn arc_sized_bytes<T>() -> StdResult<usize> {
    Layout::new::<[usize; 2]>()
        .extend(Layout::new::<T>())
        .map(|(layout, _)| layout.pad_to_align().size())
        .map_err(|_| StdErrorKind::OutOfMemory.into())
}

fn arc_slice_bytes(len: usize) -> StdResult<usize> {
    let slice = Layout::array::<u8>(len).map_err(|_| StdErrorKind::OutOfMemory)?;
    Layout::new::<[usize; 2]>()
        .extend(slice)
        .map(|(layout, _)| layout.pad_to_align().size())
        .map_err(|_| StdErrorKind::OutOfMemory.into())
}

fn raw_quality_heap_bytes(raw: &RawQuality) -> StdResult<usize> {
    let proto = arc_slice_bytes(raw.protocol.len())?;
    let bytes = arc_slice_bytes(raw.bytes.len())?;
    proto
        .checked_add(bytes)
        .ok_or_else(|| StdErrorKind::OutOfMemory.into())
}

fn evidence_heap_bytes(
    raw_quality: Option<&RawQuality>,
    time_quality: Option<&TimeQuality>,
    source_id: Option<&Arc<str>>,
) -> StdResult<usize> {
    let mut total = 0usize;
    if let Some(raw) = raw_quality {
        total = total
            .checked_add(raw_quality_heap_bytes(raw)?)
            .ok_or(StdErrorKind::OutOfMemory)?;
    }
    if let Some(tq) = time_quality {
        if let Some(raw) = tq.raw.as_ref() {
            total = total
                .checked_add(raw_quality_heap_bytes(raw)?)
                .ok_or(StdErrorKind::OutOfMemory)?;
        }
    }
    if let Some(source) = source_id {
        total = total
            .checked_add(arc_slice_bytes(source.len())?)
            .ok_or(StdErrorKind::OutOfMemory)?;
    }
    Ok(total)
}

#[cfg(test)]
mod tests {
    use super::{BudgetedBinary, BudgetedText, SampleRejection, SlotState, SlotValue, StatePage};
    use crate::southward::state::slots::PointStaticMeta;
    use bytes::Bytes;
    use chrono::{Duration, Utc};
    use ng_gateway_models::{
        generation::{ConfigEpoch, SessionEpoch},
        key::{PointKey, SnapshotScope},
        sample::{
            time::{ProtocolTimeKind, ProtocolTimestamp, SourceTimeStatus},
            FeedbackBasis, PointSample, QualityValidity, RawQuality, TimeQuality,
        },
        value::{binary::BinaryValue, data_type::DataType, NGValue},
    };
    use ng_gateway_runtime::admission::ByteBudget;
    use ng_gateway_sdk::southward::types::DataPointType;
    use std::{
        num::NonZeroU32,
        ops::ControlFlow,
        sync::{
            atomic::{AtomicBool, Ordering},
            Arc,
        },
    };

    fn test_budget(extra: usize) -> ByteBudget {
        let root = ByteBudget::control_bytes().expect("root control bytes");
        ByteBudget::try_new(root + extra).expect("budget")
    }

    fn stub_meta(data_type: DataType) -> PointStaticMeta {
        PointStaticMeta {
            key: PointKey::new(0, NonZeroU32::MIN),
            local_slot: 0,
            local_device_idx: 0,
            point_id: 7,
            device_id: 10,
            channel_id: 1,
            point_key: Arc::from("p-7"),
            point_type: DataPointType::Telemetry,
            fixed_scope: SnapshotScope::Telemetry,
            logical_data_type: data_type,
            feedback_basis: None,
        }
    }

    #[test]
    fn only_a_complete_poll_can_supply_the_explicit_no_quality_feedback_policy() {
        let budget = test_budget(64 * 1024);
        for (validity, native_read, good) in [
            (QualityValidity::Unknown, true, false),
            (QualityValidity::Good, false, true),
            (QualityValidity::Questionable, false, false),
            (QualityValidity::Invalid, false, false),
        ] {
            let now = Utc::now();
            let mut sample = PointSample::observed(7, Arc::from("p-7"), NGValue::UInt16(42), now);
            sample.source_quality.validity = validity;
            let mut slot =
                SlotState::try_initial(&budget, SnapshotScope::Telemetry, &sample, 16, 1)
                    .expect("complete slot");
            assert!(!slot.qualifies(FeedbackBasis::CompleteRead));
            slot.complete_read = true;
            assert_eq!(slot.qualifies(FeedbackBasis::CompleteRead), native_read);
            assert_eq!(slot.qualifies(FeedbackBasis::SourceGood), good);
            assert_eq!(
                slot.to_point_sample(&stub_meta(DataType::UInt16))
                    .source_quality
                    .validity,
                validity
            );
            sample.source_quality.test = Some(true);
            let mut test =
                SlotState::try_initial(&budget, SnapshotScope::Telemetry, &sample, 16, 1)
                    .expect("test slot");
            test.complete_read = true;
            assert!(!test.qualifies(FeedbackBasis::CompleteRead));
            assert!(!test.qualifies(FeedbackBasis::SourceGood));
        }
    }

    #[test]
    fn wide_integers_non_finite_floats_and_cold_evidence_round_trip_losslessly() {
        let budget = test_budget(64 * 1024);
        let now = Utc::now();
        let nan_bits = f64::from_bits(0x7ff8_0000_0000_0042);
        let cases = [
            (DataType::Int64, NGValue::Int64(i64::MIN)),
            (DataType::UInt64, NGValue::UInt64(u64::MAX)),
            (DataType::Int128, NGValue::Int128(i128::MIN)),
            (DataType::Int128, NGValue::Int128(i128::MAX)),
            (DataType::Float64, NGValue::Float64(nan_bits)),
            (DataType::Float64, NGValue::Float64(-0.0)),
            (DataType::String, NGValue::String(Arc::from("utf8-hello"))),
            (
                DataType::Binary,
                NGValue::Binary(BinaryValue::from(vec![1u8, 2, 3, 255])),
            ),
        ];

        for (dt, value) in cases {
            let meta = stub_meta(dt);
            let mut sample = PointSample::observed(7, Arc::from("p-7"), value.clone(), now);
            sample.source_quality.validity = QualityValidity::Questionable;
            sample.source_quality.test = Some(true);
            sample.source_quality.raw = Some(RawQuality {
                protocol: Arc::from("iec61850"),
                bytes: Arc::from([0xab, 0xcd].as_slice()),
                bit_len: 13,
            });
            sample.source_time = Some(now - Duration::milliseconds(5));
            sample.source_time_status = SourceTimeStatus::Provided;
            sample.time_quality = Some(TimeQuality {
                validity: QualityValidity::Good,
                clock_failure: Some(false),
                clock_not_synchronized: None,
                leap_seconds_known: Some(true),
                summer_time: None,
                substituted: Some(false),
                accuracy: Some(10),
                raw: None,
            });
            sample.protocol_time = Some(ProtocolTimestamp {
                kind: ProtocolTimeKind::ReportCreated,
                time: now,
            });
            sample.origin.config_epoch = ConfigEpoch::from_raw(1);
            sample.origin.session_epoch = SessionEpoch::from_raw(2);
            sample.origin.source_epoch = Some(3);
            sample.origin.source_id = Some(Arc::from("rcb-1"));

            let slot = SlotState::try_initial(&budget, SnapshotScope::Telemetry, &sample, 256, 100)
                .expect("initial slot");
            let restored = slot.to_point_sample(&meta);
            assert!(sample.has_same_state(&restored));
            assert_eq!(restored.protocol_time, sample.protocol_time);
            assert_eq!(restored.received_time, sample.received_time);
            assert_eq!(restored.state_changed_at, sample.state_changed_at);

            // Re-observing identical NaN payload / value does not advance semantic revision.
            let mut same = sample.clone();
            same.received_time = Some(now + Duration::seconds(1));
            let (next, changed) = slot
                .project_sample(&budget, SnapshotScope::Telemetry, &same, 256, 200)
                .expect("origin valid")
                .expect("budget ok");
            assert!(!changed);
            assert_eq!(next.revisions.semantic, 1);
            assert_eq!(next.revisions.observation, 2);
            assert_eq!(next.state_changed_at, sample.state_changed_at);
            assert_eq!(next.received_time, same.received_time);
        }
    }

    #[test]
    fn small_binary_slice_does_not_pin_large_parent_buffer() {
        struct TrackedLarge {
            data: Vec<u8>,
            dropped: Arc<AtomicBool>,
        }
        impl AsRef<[u8]> for TrackedLarge {
            fn as_ref(&self) -> &[u8] {
                &self.data
            }
        }
        impl Drop for TrackedLarge {
            fn drop(&mut self) {
                self.dropped.store(true, Ordering::Release);
            }
        }

        let budget = test_budget(4096);
        let root_used = budget.used_bytes();
        let dropped = Arc::new(AtomicBool::new(false));
        let large = Bytes::from_owner(TrackedLarge {
            data: vec![0x5a; 1024 * 1024],
            dropped: Arc::clone(&dropped),
        });
        let tiny_slice = large.slice(10..18);
        drop(large);
        assert!(!dropped.load(Ordering::Acquire));

        let compact = BudgetedBinary::try_new(&budget, &BinaryValue::from(tiny_slice.as_ref()))
            .expect("compact copy");
        drop(tiny_slice);
        assert!(
            dropped.load(Ordering::Acquire),
            "1 MiB parent buffer must drop immediately after compacting 8-byte slice"
        );
        assert_eq!(compact.as_slice(), &[0x5a; 8]);
        assert!(budget.used_bytes() > root_used);
        assert!(budget.used_bytes() - root_used < 256);

        let text = BudgetedText::try_new(&budget, "sensor-a").expect("compact text");
        assert_eq!(text.as_str(), "sensor-a");
        drop(compact);
        drop(text);
        assert_eq!(budget.used_bytes(), root_used);
    }

    #[test]
    fn negative_and_positive_zero_are_distinct_and_obsolete_origin_is_rejected() {
        let budget = test_budget(16 * 1024);
        let now = Utc::now();
        let mut s1 = PointSample::observed(7, Arc::from("f"), NGValue::Float64(0.0), now);
        s1.origin.config_epoch = ConfigEpoch::from_raw(1);
        s1.origin.session_epoch = SessionEpoch::from_raw(2);
        let slot =
            SlotState::try_initial(&budget, SnapshotScope::Telemetry, &s1, 64, 1).expect("initial");

        let mut s2 = s1.clone();
        s2.value = Some(NGValue::Float64(-0.0));
        let (next, changed) = slot
            .project_sample(&budget, SnapshotScope::Telemetry, &s2, 64, 2)
            .expect("valid")
            .expect("budget");
        assert!(changed);
        assert_eq!(next.revisions.semantic, 2);

        let mut old = s1.clone();
        old.origin.session_epoch = SessionEpoch::from_raw(1);
        assert!(matches!(
            next.project_sample(&budget, SnapshotScope::Telemetry, &old, 64, 3),
            Err(SampleRejection::ObsoleteGeneration)
        ));
        assert!(SlotValue::Float64(0.0f64.to_bits()).same_as_ng(Some(&NGValue::Float64(0.0))));
        assert!(!SlotValue::Float64(0.0f64.to_bits()).same_as_ng(Some(&NGValue::Float64(-0.0))));

        let mut page = StatePage::<64>::empty();
        page.set(5, next);
        let mut seen = Vec::new();
        assert!(page
            .visit_window(0, 64, |off, _| {
                seen.push(off);
                ControlFlow::Continue(())
            })
            .is_continue());
        assert_eq!(seen, vec![5]);
    }

    #[test]
    fn detached_long_text_and_binary_samples_keep_physical_billing_until_last_holder_drops() {
        let budget = test_budget(256 * 1024);
        let baseline = budget.used_bytes();
        let now = Utc::now();

        let text_meta = PointStaticMeta {
            key: PointKey::new(0, NonZeroU32::MIN),
            local_slot: 0,
            local_device_idx: 0,
            point_id: 1,
            device_id: 1,
            channel_id: 1,
            point_key: Arc::from("long_text"),
            point_type: DataPointType::Telemetry,
            fixed_scope: SnapshotScope::Telemetry,
            logical_data_type: DataType::String,
            feedback_basis: None,
        };
        let long_str = "S".repeat(32 * 1024);
        let text_sample = PointSample::observed(
            1,
            Arc::from("long_text"),
            NGValue::String(Arc::from(long_str.as_str())),
            now,
        );
        let text_slot = SlotState::try_initial(
            &budget,
            SnapshotScope::Telemetry,
            &text_sample,
            32 * 1024,
            1,
        )
        .expect("text slot");
        let charged_text = budget.used_bytes();
        assert!(charged_text >= baseline + 32 * 1024);
        let exported_text = text_slot.to_point_sample(&text_meta);
        let cloned_text = exported_text.clone();
        drop(text_slot);
        // Dropping the slot must NOT release physical credit while detached samples remain live.
        assert_eq!(budget.used_bytes(), charged_text);
        drop(exported_text);
        assert_eq!(budget.used_bytes(), charged_text);
        drop(cloned_text);
        assert_eq!(budget.used_bytes(), baseline);

        let bin_meta = PointStaticMeta {
            point_id: 2,
            point_key: Arc::from("long_bin"),
            logical_data_type: DataType::Binary,
            feedback_basis: None,
            ..text_meta
        };
        let bin_sample = PointSample::observed(
            2,
            Arc::from("long_bin"),
            NGValue::Binary(BinaryValue::from(vec![0xCD; 32 * 1024])),
            now,
        );
        let bin_slot =
            SlotState::try_initial(&budget, SnapshotScope::Telemetry, &bin_sample, 32 * 1024, 2)
                .expect("binary slot");
        let charged_bin = budget.used_bytes();
        assert!(charged_bin >= baseline + 32 * 1024);
        let mut exported_bin = bin_slot.to_point_sample(&bin_meta);
        drop(bin_slot);
        assert_eq!(budget.used_bytes(), charged_bin);
        // Even extracting NGValue::Binary out of PointSample and dropping PointSample keeps credit!
        let extracted = exported_bin.value.take();
        drop(exported_bin);
        assert_eq!(budget.used_bytes(), charged_bin);
        drop(extracted);
        assert_eq!(budget.used_bytes(), baseline);
    }
}
