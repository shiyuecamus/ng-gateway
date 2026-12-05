//! Per-member order decisions for complete reports from one active RCB.
//!
//! An interrupted GI can finish after a newer change report. This guard only
//! proposes updates; it commits sequence ownership after the caller stages the
//! corresponding values. GI coverage is evidence, not permission to publish
//! Current: the runtime still has to prove its GI request and stream continuity.

use super::Report;
use crate::{
    error::ProtocolError,
    mms::{
        data::AccessResult,
        report::binding::{Binding, Issue},
    },
};
use std::{mem::size_of, sync::Arc};

#[derive(Clone, Copy, Debug)]
pub struct Limits {
    pub max_reports_per_event: usize,
    pub max_work_bytes: usize,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            max_reports_per_event: 64,
            max_work_bytes: 1024 * 1024,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Invalidation {
    Binding(Issue),
    BatchLayout,
    RepeatedMember,
    AmbiguousSequence,
    Capacity,
    IncompleteDelivery,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Disposition {
    Use,
    Older,
    Duplicate,
    AccessFailure,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Decision {
    pub member_index: usize,
    pub disposition: Disposition,
}

/// A plan borrows its owner, so no second report can advance the same source
/// before the caller confirms disposition of this report's values.
#[must_use = "stage accepted member values and commit, or drop to require resync"]
pub struct Plan<'a> {
    owner: &'a mut Guard,
    sequence: u16,
    gi_coverage_candidate: bool,
    committed: bool,
}

impl Plan<'_> {
    pub fn decisions(&self) -> &[Decision] {
        &self.owner.decisions
    }

    /// Complete GI reason and value coverage for this logical report. A live
    /// owner must additionally prove the requested GI epoch, ACK and no gap.
    pub fn gi_coverage_candidate(&self) -> bool {
        self.gi_coverage_candidate
    }

    pub fn commit(mut self) {
        for decision in &self.owner.decisions {
            if decision.disposition == Disposition::Use {
                self.owner.last_sequences[decision.member_index] = Some(self.sequence);
            }
        }
        self.committed = true;
    }
}

impl Drop for Plan<'_> {
    fn drop(&mut self) {
        if !self.committed {
            self.owner.invalidated = Some(Invalidation::IncompleteDelivery);
        }
    }
}

pub enum Outcome<'a> {
    Plan(Plan<'a>),
    ResyncRequired(Invalidation),
}

pub struct Guard {
    binding: Arc<Binding>,
    limits: Limits,
    last_sequences: Vec<Option<u16>>,
    seen_marks: Vec<u64>,
    generation: u64,
    decisions: Vec<Decision>,
    invalidated: Option<Invalidation>,
}

impl Guard {
    pub fn new(binding: Arc<Binding>, limits: Limits) -> Result<Self, ProtocolError> {
        if limits.max_reports_per_event == 0 || limits.max_reports_per_event > 1024 {
            return Err(ProtocolError::InvalidConfiguration(
                "invalid logical report segment limit",
            ));
        }
        let members = binding.member_count();
        let minimum = members
            .checked_mul(size_of::<Option<u16>>() + size_of::<u64>() + size_of::<Decision>())
            .ok_or(ProtocolError::InvalidConfiguration(
                "logical report work quota overflow",
            ))?;
        if minimum > limits.max_work_bytes {
            return Err(ProtocolError::InvalidConfiguration(
                "logical report work quota cannot hold its member state",
            ));
        }
        let mut last_sequences = Vec::new();
        last_sequences
            .try_reserve_exact(members)
            .map_err(|_| ProtocolError::AllocationFailed)?;
        last_sequences.resize(members, None);
        let mut seen_marks = Vec::new();
        seen_marks
            .try_reserve_exact(members)
            .map_err(|_| ProtocolError::AllocationFailed)?;
        seen_marks.resize(members, 0);
        let mut decisions = Vec::new();
        decisions
            .try_reserve_exact(members)
            .map_err(|_| ProtocolError::AllocationFailed)?;
        let allocated = last_sequences
            .capacity()
            .checked_mul(size_of::<Option<u16>>())
            .and_then(|bytes| {
                bytes.checked_add(seen_marks.capacity().checked_mul(size_of::<u64>())?)
            })
            .and_then(|bytes| {
                bytes.checked_add(decisions.capacity().checked_mul(size_of::<Decision>())?)
            });
        if allocated.is_none_or(|bytes| bytes > limits.max_work_bytes) {
            return Err(ProtocolError::InvalidConfiguration(
                "logical report state allocation exceeds its byte quota",
            ));
        }
        Ok(Self {
            binding,
            limits,
            last_sequences,
            seen_marks,
            generation: 0,
            decisions,
            invalidated: None,
        })
    }

    pub fn last_sequence(&self, member_index: usize) -> Option<u16> {
        self.last_sequences.get(member_index).copied().flatten()
    }

    pub fn invalidation(&self) -> Option<Invalidation> {
        self.invalidated
    }

    fn invalidate(&mut self, reason: Invalidation) -> Outcome<'_> {
        self.invalidated = Some(reason);
        Outcome::ResyncRequired(reason)
    }

    pub fn plan(&mut self, reports: &[Report<'_>]) -> Outcome<'_> {
        if let Some(reason) = self.invalidated {
            return Outcome::ResyncRequired(reason);
        }
        if reports.is_empty() || reports.len() > self.limits.max_reports_per_event {
            return self.invalidate(Invalidation::Capacity);
        }
        if let Err(issue) = self.binding.validate(&reports[0]) {
            return self.invalidate(Invalidation::Binding(issue));
        }
        let Some(sequence) = reports[0]
            .sequence_number
            .and_then(|value| u16::try_from(value).ok())
        else {
            return self.invalidate(Invalidation::BatchLayout);
        };
        let first = &reports[0];
        let members = self.binding.member_count();
        let Some(generation) = self.generation.checked_add(1) else {
            return self.invalidate(Invalidation::Capacity);
        };
        self.generation = generation;
        self.decisions.clear();
        let mut seen_count = 0usize;
        let mut gi_coverage_candidate = true;
        for (position, report) in reports.iter().enumerate() {
            if let Err(issue) = self.binding.validate(report) {
                return self.invalidate(Invalidation::Binding(issue));
            }
            if report.sequence_number != Some(u128::from(sequence))
                || report.options != first.options
                || report.time_of_entry != first.time_of_entry
                || report.entry_id != first.entry_id
                || (reports.len() > 1 && !report.options.segmentation)
                || (report.options.segmentation
                    && (report.sub_sequence_number != u16::try_from(position).ok()
                        || report.more_segments_follow != Some(position + 1 < reports.len())))
            {
                return self.invalidate(Invalidation::BatchLayout);
            }
            for member in &report.members {
                let Some(seen) = self.seen_marks.get_mut(member.index) else {
                    return self.invalidate(Invalidation::BatchLayout);
                };
                if *seen == generation {
                    return self.invalidate(Invalidation::RepeatedMember);
                }
                *seen = generation;
                seen_count += 1;
                let success = matches!(member.value, AccessResult::Success(_));
                if !success
                    || !member
                        .reason
                        .as_ref()
                        .is_some_and(|reason| reason.general_interrogation)
                {
                    gi_coverage_candidate = false;
                }
                let disposition = if !success {
                    Disposition::AccessFailure
                } else {
                    match self.last_sequences[member.index] {
                        None => Disposition::Use,
                        Some(previous) => {
                            let modulus = self.binding.sequence_modulus();
                            let distance =
                                (u32::from(sequence) + modulus - u32::from(previous)) % modulus;
                            if distance == 0 {
                                Disposition::Duplicate
                            } else if distance < modulus / 2 {
                                Disposition::Use
                            } else if distance > modulus / 2 {
                                Disposition::Older
                            } else {
                                return self.invalidate(Invalidation::AmbiguousSequence);
                            }
                        }
                    }
                };
                if disposition == Disposition::Duplicate {
                    gi_coverage_candidate = false;
                }
                self.decisions.push(Decision {
                    member_index: member.index,
                    disposition,
                });
            }
        }
        gi_coverage_candidate &= seen_count == members;
        Outcome::Plan(Plan {
            owner: self,
            sequence,
            gi_coverage_candidate,
            committed: false,
        })
    }
}
