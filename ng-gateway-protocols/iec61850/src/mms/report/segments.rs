//! Bounded assembly of interleaved IEC 61850 report segments.
//!
//! Completed frames remain charged until the caller drops the completion
//! guard. This module does not publish values or decide a GI baseline: a newer
//! change report may interleave an older GI and must win per member later.

use super::{Limits as ReportLimits, Report, ReportedOptions};
use crate::{
    error::ProtocolError,
    mms::{
        owner::UnconfirmedFrame,
        report::binding::{Binding, Issue},
    },
};
use bytes::Bytes;
use std::{mem::size_of, sync::Arc};

#[derive(Clone, Copy, Debug)]
pub struct Limits {
    pub max_pending_reports: usize,
    pub max_segments_per_report: usize,
    pub max_pending_bytes: usize,
    pub segment_timeout_ms: u64,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            max_pending_reports: 16,
            max_segments_per_report: 64,
            max_pending_bytes: 4 * 1024 * 1024,
            segment_timeout_ms: 5000,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Invalidation {
    WrongAssociation,
    Binding(Issue),
    Expired,
    MissingFirstSegment,
    SegmentGap,
    SegmentMetadataChanged,
    RepeatedMember,
    SequenceCollision,
    SequenceGap,
    Capacity,
    MalformedReport,
}

// EntryID is opaque and SqNum wraps. Only first-header order compares two
// interleaved BRCB reports within the same assembler.
#[derive(Clone, Copy, Debug)]
struct Position {
    ordinal: u64,
    entry: [u8; 8],
}

#[derive(Debug)]
struct Pending {
    sequence: u128,
    next_sub_sequence: u16,
    options: ReportedOptions,
    time_of_entry: Option<[u8; 6]>,
    position: Option<Position>,
    seen: Vec<bool>,
    frames: Vec<Bytes>,
    deadline_ms: u64,
    charged_bytes: usize,
}

impl Pending {
    fn matches(&self, report: &Report<'_>) -> bool {
        self.options == report.options
            && self.time_of_entry == report.time_of_entry
            && self.position.as_ref().map(|p| p.entry.as_slice()) == report.entry_id.as_deref()
            && self.seen.len() == report.member_count
    }
}

/// Borrowing the byte owner prevents another segment from being admitted while
/// this complete report is decoded and applied as one transaction.
#[must_use = "complete report frames must be consumed or explicitly dropped"]
#[derive(Debug)]
pub struct CompletedSegments<'a> {
    frames: Vec<Bytes>,
    retained_bytes: &'a mut usize,
    charged_bytes: usize,
}

impl CompletedSegments<'_> {
    pub fn len(&self) -> usize {
        self.frames.len()
    }

    pub fn is_empty(&self) -> bool {
        self.frames.is_empty()
    }

    pub fn frame(&self, index: usize) -> Option<&[u8]> {
        self.frames.get(index).map(Bytes::as_ref)
    }

    pub fn retained_bytes(&self) -> usize {
        *self.retained_bytes
    }
}

impl Drop for CompletedSegments<'_> {
    fn drop(&mut self) {
        *self.retained_bytes = self.retained_bytes.saturating_sub(self.charged_bytes);
    }
}

#[derive(Debug)]
pub enum Outcome<'owner, 'wire> {
    Pending,
    /// The caller can handle the borrowed, unsegmented report without a copy.
    Single(Report<'wire>),
    /// All segments were validated; parse these bounded frames again before
    /// staging their member values. No individual fragment is a commit.
    Segments(CompletedSegments<'owner>),
    ResyncRequired(Invalidation),
}

pub struct Assembler {
    association: u64,
    binding: Arc<Binding>,
    report_limits: ReportLimits,
    limits: Limits,
    pending: Vec<Pending>,
    retained_bytes: usize,
    base_bytes: usize,
    last_now_ms: u64,
    wire_sequence: Option<u16>,
    latest_header: Option<Position>,
    completed: Option<Position>,
    admitted: Option<Position>,
    require_continuity: bool,
    invalidated: Option<Invalidation>,
}

impl Assembler {
    pub fn new(
        association: u64,
        binding: Arc<Binding>,
        report_limits: ReportLimits,
        limits: Limits,
        now_ms: u64,
    ) -> Result<Self, ProtocolError> {
        if association == 0
            || limits.max_pending_reports == 0
            || limits.max_pending_reports > 1024
            || limits.max_segments_per_report == 0
            || limits.max_segments_per_report > usize::from(u16::MAX)
            || limits.segment_timeout_ms == 0
            || binding.member_count() > report_limits.max_members
        {
            return Err(ProtocolError::InvalidConfiguration(
                "invalid report segment ownership limits",
            ));
        }
        let mut pending = Vec::new();
        pending
            .try_reserve_exact(limits.max_pending_reports)
            .map_err(|_| ProtocolError::AllocationFailed)?;
        let base_bytes = pending.capacity().checked_mul(size_of::<Pending>()).ok_or(
            ProtocolError::InvalidConfiguration("report segment descriptor charge overflow"),
        )?;
        if base_bytes > limits.max_pending_bytes {
            return Err(ProtocolError::InvalidConfiguration(
                "report segment byte quota cannot hold its descriptors",
            ));
        }
        Ok(Self {
            association,
            binding,
            report_limits,
            limits,
            pending,
            retained_bytes: base_bytes,
            base_bytes,
            last_now_ms: now_ms,
            wire_sequence: None,
            latest_header: None,
            completed: None,
            admitted: None,
            require_continuity: false,
            invalidated: None,
        })
    }

    /// Start wire-sequence continuity with the first complete report header
    /// observed after this association's GI write begins. Historical buffered
    /// entries before that write cannot establish Current on their own.
    pub fn begin_continuity(&mut self) -> Result<(), ProtocolError> {
        if !self.pending.is_empty() {
            return Err(ProtocolError::InvalidConfiguration(
                "finish historical report segments before starting GI continuity",
            ));
        }
        if self.require_continuity || self.invalidated.is_some() {
            return Err(ProtocolError::InvalidConfiguration(
                "report continuity cannot be restarted on this RCB owner",
            ));
        }
        self.require_continuity = true;
        self.wire_sequence = None;
        Ok(())
    }

    pub fn retained_bytes(&self) -> usize {
        self.retained_bytes
    }

    pub fn pending_count(&self) -> usize {
        self.pending.len()
    }

    /// A GI receipt covers the complete staged baseline, including interleaved changes.
    pub fn baseline_entry(&self) -> Option<[u8; 8]> {
        self.latest_header
            .filter(|_| {
                self.require_continuity && self.pending.is_empty() && self.invalidated.is_none()
            })
            .map(|p| p.entry)
    }

    /// Pair the most recently completed logical report with its own disposition.
    /// Never skip an incomplete earlier report or regress to its older position.
    pub fn admitted_prefix(&mut self, accepted: bool) -> Option<[u8; 8]> {
        if self.invalidated.is_some() || !self.require_continuity {
            return None;
        }
        if let Some(position) = self.completed.take().filter(|_| accepted) {
            if self
                .admitted
                .is_none_or(|previous| position.ordinal > previous.ordinal)
            {
                self.admitted = Some(position);
            }
        }
        if !self.pending.is_empty() {
            return None;
        }
        self.admitted.take().map(|p| p.entry)
    }

    pub fn next_deadline_ms(&self) -> Option<u64> {
        if self.invalidated.is_some() {
            None
        } else {
            self.pending.iter().map(|pending| pending.deadline_ms).min()
        }
    }

    fn invalidate(&mut self, reason: Invalidation) {
        self.pending.clear();
        self.retained_bytes = self.base_bytes;
        self.invalidated = Some(reason);
    }

    /// The runtime calls this at the earliest pending deadline even if no new
    /// frame arrives. Expiry is sticky until a new, verified RCB owner is built.
    pub fn expire(&mut self, now_ms: u64) -> Result<Option<Invalidation>, ProtocolError> {
        if now_ms < self.last_now_ms {
            return Err(ProtocolError::NonMonotonicTime);
        }
        self.last_now_ms = now_ms;
        if self
            .pending
            .iter()
            .any(|pending| now_ms >= pending.deadline_ms)
        {
            self.invalidate(Invalidation::Expired);
        }
        Ok(self.invalidated)
    }

    fn charge(&self, bytes: usize) -> bool {
        self.retained_bytes
            .checked_add(bytes)
            .is_some_and(|total| total <= self.limits.max_pending_bytes)
    }

    fn tight_frame(raw: &[u8]) -> Result<(Bytes, usize), ProtocolError> {
        let mut bytes = Vec::new();
        bytes
            .try_reserve_exact(raw.len())
            .map_err(|_| ProtocolError::AllocationFailed)?;
        bytes.extend_from_slice(raw);
        let charged = bytes.capacity();
        Ok((Bytes::from(bytes), charged))
    }

    /// The paired frame comes from the association owner or the same validated
    /// offline decoder. Only segmented MMS PDUs are copied into retained bytes.
    pub fn ingest<'owner, 'wire>(
        &'owner mut self,
        association: u64,
        frame: UnconfirmedFrame<'wire>,
        now_ms: u64,
    ) -> Result<Outcome<'owner, 'wire>, ProtocolError> {
        if let Some(reason) = self.expire(now_ms)? {
            return Ok(Outcome::ResyncRequired(reason));
        }
        if association != self.association {
            self.invalidate(Invalidation::WrongAssociation);
            return Ok(Outcome::ResyncRequired(Invalidation::WrongAssociation));
        }
        let raw = frame.raw();
        let report = match super::decode(
            frame.into_report(),
            self.binding.member_count(),
            self.report_limits,
        ) {
            Ok(report) => report,
            Err(cause) => {
                self.invalidate(Invalidation::MalformedReport);
                return Err(cause);
            }
        };
        if let Err(issue) = self.binding.validate(&report) {
            let reason = Invalidation::Binding(issue);
            self.invalidate(reason);
            return Ok(Outcome::ResyncRequired(reason));
        }
        let sequence = report
            .sequence_number
            .ok_or(ProtocolError::InvalidMms("validated report omitted SqNum"))?;
        let first = !report.options.segmentation || report.sub_sequence_number == Some(0);
        self.completed = None;
        if self.require_continuity && first {
            let current = u16::try_from(sequence)
                .map_err(|_| ProtocolError::InvalidMms("report SqNum exceeds its RCB width"))?;
            if let Some(previous) = self.wire_sequence {
                let expected = (u32::from(previous) + 1) % self.binding.sequence_modulus();
                if u32::from(current) != expected {
                    self.invalidate(Invalidation::SequenceGap);
                    return Ok(Outcome::ResyncRequired(Invalidation::SequenceGap));
                }
            }
            self.wire_sequence = Some(current);
        }
        if let (true, Some(entry)) = (first, report.entry_id.as_deref()) {
            let Some(ordinal) = self.latest_header.map_or(0, |p| p.ordinal).checked_add(1) else {
                self.invalidate(Invalidation::Capacity);
                return Ok(Outcome::ResyncRequired(Invalidation::Capacity));
            };
            self.latest_header = Some(Position {
                ordinal,
                entry: entry
                    .try_into()
                    .map_err(|_| ProtocolError::InvalidMms("invalid buffered report EntryID"))?,
            });
        }
        if !report.options.segmentation {
            if self
                .pending
                .iter()
                .any(|pending| pending.sequence == sequence)
            {
                self.invalidate(Invalidation::SequenceCollision);
                return Ok(Outcome::ResyncRequired(Invalidation::SequenceCollision));
            }
            self.completed = self.latest_header;
            return Ok(Outcome::Single(report));
        }
        let sub_sequence = report.sub_sequence_number.ok_or(ProtocolError::InvalidMms(
            "segmented report omitted SubSeqNum",
        ))?;
        let more = report
            .more_segments_follow
            .ok_or(ProtocolError::InvalidMms(
                "segmented report omitted MoreSegmentsFollow",
            ))?;
        if let Some(position) = self
            .pending
            .iter()
            .position(|pending| pending.sequence == sequence)
        {
            let partial = &self.pending[position];
            if !partial.matches(&report) {
                self.invalidate(Invalidation::SegmentMetadataChanged);
                return Ok(Outcome::ResyncRequired(
                    Invalidation::SegmentMetadataChanged,
                ));
            }
            if sub_sequence != partial.next_sub_sequence {
                self.invalidate(Invalidation::SegmentGap);
                return Ok(Outcome::ResyncRequired(Invalidation::SegmentGap));
            }
            if partial.frames.len() >= self.limits.max_segments_per_report {
                self.invalidate(Invalidation::Capacity);
                return Ok(Outcome::ResyncRequired(Invalidation::Capacity));
            }
            if report
                .members
                .iter()
                .any(|member| partial.seen.get(member.index).copied().unwrap_or(true))
            {
                self.invalidate(Invalidation::RepeatedMember);
                return Ok(Outcome::ResyncRequired(Invalidation::RepeatedMember));
            }
            let Ok((frame, charged)) = Self::tight_frame(raw) else {
                self.invalidate(Invalidation::Capacity);
                return Ok(Outcome::ResyncRequired(Invalidation::Capacity));
            };
            if !self.charge(charged) {
                self.invalidate(Invalidation::Capacity);
                return Ok(Outcome::ResyncRequired(Invalidation::Capacity));
            }
            let partial = &mut self.pending[position];
            for member in &report.members {
                if let Some(seen) = partial.seen.get_mut(member.index) {
                    *seen = true;
                }
            }
            partial.frames.push(frame);
            partial.charged_bytes += charged;
            self.retained_bytes += charged;
            if more {
                let Some(next) = sub_sequence.checked_add(1) else {
                    self.invalidate(Invalidation::Capacity);
                    return Ok(Outcome::ResyncRequired(Invalidation::Capacity));
                };
                self.pending[position].next_sub_sequence = next;
                return Ok(Outcome::Pending);
            }
            let complete = self.pending.swap_remove(position);
            self.completed = complete.position;
            return Ok(Outcome::Segments(CompletedSegments {
                frames: complete.frames,
                retained_bytes: &mut self.retained_bytes,
                charged_bytes: complete.charged_bytes,
            }));
        }
        if sub_sequence != 0 {
            self.invalidate(Invalidation::MissingFirstSegment);
            return Ok(Outcome::ResyncRequired(Invalidation::MissingFirstSegment));
        }
        if more && self.pending.len() >= self.limits.max_pending_reports {
            self.invalidate(Invalidation::Capacity);
            return Ok(Outcome::ResyncRequired(Invalidation::Capacity));
        }
        let mut seen = Vec::new();
        if seen.try_reserve_exact(report.member_count).is_err() {
            self.invalidate(Invalidation::Capacity);
            return Ok(Outcome::ResyncRequired(Invalidation::Capacity));
        }
        seen.resize(report.member_count, false);
        for member in &report.members {
            let Some(value) = seen.get_mut(member.index) else {
                self.invalidate(Invalidation::RepeatedMember);
                return Ok(Outcome::ResyncRequired(Invalidation::RepeatedMember));
            };
            if *value {
                self.invalidate(Invalidation::RepeatedMember);
                return Ok(Outcome::ResyncRequired(Invalidation::RepeatedMember));
            }
            *value = true;
        }
        let mut frames = Vec::new();
        if frames
            .try_reserve_exact(self.limits.max_segments_per_report)
            .is_err()
        {
            self.invalidate(Invalidation::Capacity);
            return Ok(Outcome::ResyncRequired(Invalidation::Capacity));
        }
        let Ok((frame, frame_charge)) = Self::tight_frame(raw) else {
            self.invalidate(Invalidation::Capacity);
            return Ok(Outcome::ResyncRequired(Invalidation::Capacity));
        };
        let charged = frames
            .capacity()
            .checked_mul(size_of::<Bytes>())
            .and_then(|bytes| bytes.checked_add(seen.capacity()))
            .and_then(|bytes| bytes.checked_add(frame_charge));
        let Some(charged) = charged.filter(|charged| self.charge(*charged)) else {
            self.invalidate(Invalidation::Capacity);
            return Ok(Outcome::ResyncRequired(Invalidation::Capacity));
        };
        frames.push(frame);
        self.retained_bytes += charged;
        if !more {
            self.completed = self.latest_header;
            return Ok(Outcome::Segments(CompletedSegments {
                frames,
                retained_bytes: &mut self.retained_bytes,
                charged_bytes: charged,
            }));
        }
        let Some(deadline_ms) = now_ms.checked_add(self.limits.segment_timeout_ms) else {
            self.invalidate(Invalidation::Capacity);
            return Ok(Outcome::ResyncRequired(Invalidation::Capacity));
        };
        self.pending.push(Pending {
            sequence,
            next_sub_sequence: 1,
            options: report.options,
            time_of_entry: report.time_of_entry,
            position: self.latest_header,
            seen,
            frames,
            deadline_ms,
            charged_bytes: charged,
        });
        Ok(Outcome::Pending)
    }
}
