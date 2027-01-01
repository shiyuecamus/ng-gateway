//! Exact RCB use acquisition before any report may become current.
//!
//! The caller supplies an engineered reservation policy and an online RCB
//! description. A write rejection never selects a different policy or RCB.
//! This owner stops after enable acknowledgement: GI ownership, complete
//! coverage, stream continuity and host acceptance remain separate gates.

use super::binding::Binding;
use crate::mms::report::rcb::{Kind, State, Triggers};
use std::sync::Arc;

/// The selected policy must be supported by engineering evidence outside this
/// pure protocol module. A preconfigured policy does not infer this client's
/// identity from the diagnostic Owner value or a nonzero reservation bit.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Policy {
    UrUnreserved,
    UrPreconfigured,
    BrTimed { seconds: i16 },
    BrPreconfigured { seconds: i16 },
    BrImplicitNoReservationField,
}

/// One operation on the exact engineered RCB instance. The association owner
/// maps it to an MMS variable and correlates its confirmed response.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Action {
    WriteResv(bool),
    WriteResvTms(i16),
    WriteEntryId([u8; 8]),
    WriteTrgOps(Triggers),
    ReadRcb,
    WriteRptEna(bool),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Phase {
    NeedReservation,
    AwaitReservation,
    NeedAnchor,
    AwaitAnchor,
    NeedStateReadback,
    AwaitStateReadback,
    NeedTrigger,
    AwaitTrigger,
    NeedEnable,
    AwaitEnable,
    NeedEnabledReadback,
    AwaitEnabledReadback,
    EnabledWithoutBaseline,
    Invalid,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
pub enum Issue {
    #[error("RCB identity or buffered kind differs from the engineered binding")]
    Identity,
    #[error("RCB lacks options required for latest-state reporting")]
    UnsupportedOptions,
    #[error("RCB is already enabled; this association cannot disable another client")]
    AlreadyEnabled,
    #[error("RCB has a pending GI state before this association requested one")]
    PreexistingGi,
    #[error("RCB appears reserved by another association")]
    ReservationBusy,
    #[error("engineered reservation policy differs from the observed RCB shape/state")]
    PolicyMismatch,
    #[error("timed reservation must be a positive INT16 number of seconds")]
    ReservationDuration,
    #[error("BRCB EntryID is missing or has an invalid width")]
    EntryId,
    #[error("RCB reservation, anchor, GI trigger or enable write was rejected")]
    WriteRejected,
    #[error("the IED rejected the last host-accepted BRCB EntryID")]
    ResumeRejected,
    #[error("BRCB EntryID readback differs from the requested anchor")]
    AnchorReadback,
    #[error("RCB state readback does not confirm this client's use sequence")]
    StateReadback,
    #[error("RCB use transition was received in the wrong phase")]
    UnexpectedTransition,
    #[error("RCB association ended before a new report baseline")]
    AssociationLost,
}

/// One association's exact RCB use sequence. No method publishes samples or
/// authorizes a Current baseline merely because enable succeeded.
pub struct Activation {
    binding: Arc<Binding>,
    policy: Policy,
    anchor: Option<[u8; 8]>,
    resuming: bool,
    desired_triggers: Option<Triggers>,
    trigger_configured: bool,
    phase: Phase,
    failure: Option<Issue>,
}

impl Activation {
    pub fn new(binding: Arc<Binding>, observed: &State<'_>, policy: Policy) -> Result<Self, Issue> {
        Self::validate_identity(&binding, observed)?;
        if observed.enabled {
            return Err(Issue::AlreadyEnabled);
        }
        if observed.general_interrogation {
            return Err(Issue::PreexistingGi);
        }
        let anchor = match observed.kind {
            Kind::Unbuffered => {
                match (policy, observed.reservation) {
                    (Policy::UrUnreserved, Some(false)) | (Policy::UrPreconfigured, Some(true)) => {
                    }
                    _ => return Err(Issue::PolicyMismatch),
                }
                None
            }
            Kind::Buffered => {
                // Positive ResvTms can outlive an association. The new client
                // must request reservation; the server arbitrates ownership.
                match (policy, observed.reservation_time_seconds) {
                    (Policy::BrTimed { seconds }, Some(0..))
                    | (Policy::BrPreconfigured { seconds }, Some(-1))
                        if seconds > 0 => {}
                    (Policy::BrTimed { seconds } | Policy::BrPreconfigured { seconds }, _)
                        if seconds <= 0 =>
                    {
                        return Err(Issue::ReservationDuration);
                    }
                    (Policy::BrPreconfigured { .. }, Some(1..)) => {
                        return Err(Issue::ReservationBusy);
                    }
                    (Policy::BrImplicitNoReservationField, None) => {}
                    _ => return Err(Issue::PolicyMismatch),
                }
                let entry = observed.entry_id.ok_or(Issue::EntryId)?;
                let entry: [u8; 8] = entry.try_into().map_err(|_| Issue::EntryId)?;
                (!entry.iter().all(|byte| *byte == 0)).then_some(entry)
            }
        };
        let phase = if !matches!(policy, Policy::BrImplicitNoReservationField) {
            Phase::NeedReservation
        } else if anchor.is_some() {
            Phase::NeedAnchor
        } else {
            Phase::NeedStateReadback
        };
        Ok(Self {
            binding,
            policy,
            anchor,
            resuming: false,
            desired_triggers: None,
            trigger_configured: false,
            phase,
            failure: None,
        })
    }

    pub fn binding(&self) -> &Binding {
        &self.binding
    }

    /// Replace the station's current position with the last locally admitted
    /// position before issuing the first write. Reservation and readback still apply.
    pub fn resume_from(&mut self, entry: [u8; 8]) -> Result<(), Issue> {
        let initial = match self.policy {
            Policy::BrImplicitNoReservationField => self.after_reservation(),
            Policy::BrTimed { .. } | Policy::BrPreconfigured { .. } => Phase::NeedReservation,
            _ => return Err(self.invalidate(Issue::PolicyMismatch)),
        };
        if self.phase != initial || self.resuming || self.trigger_configured {
            return Err(self.invalidate(Issue::UnexpectedTransition));
        }
        if entry == [0; 8] {
            return Err(self.invalidate(Issue::EntryId));
        }
        self.anchor = Some(entry);
        self.resuming = true;
        if self.policy == Policy::BrImplicitNoReservationField {
            self.phase = Phase::NeedAnchor;
        }
        Ok(())
    }

    pub const fn phase(&self) -> Phase {
        self.phase
    }

    pub const fn failure(&self) -> Option<Issue> {
        self.failure
    }

    /// Issue at most one operation. Waiting phases never resend a request.
    pub fn next_action(&mut self) -> Result<Option<Action>, Issue> {
        let action = match self.phase {
            Phase::NeedReservation => {
                self.phase = Phase::AwaitReservation;
                match self.policy {
                    Policy::UrUnreserved | Policy::UrPreconfigured => Action::WriteResv(true),
                    Policy::BrTimed { seconds } | Policy::BrPreconfigured { seconds } => {
                        Action::WriteResvTms(seconds)
                    }
                    Policy::BrImplicitNoReservationField => {
                        return Err(self.invalidate(Issue::UnexpectedTransition));
                    }
                }
            }
            Phase::NeedAnchor => {
                let Some(anchor) = self.anchor else {
                    return Err(self.invalidate(Issue::UnexpectedTransition));
                };
                self.phase = Phase::AwaitAnchor;
                Action::WriteEntryId(anchor)
            }
            Phase::NeedStateReadback => {
                self.phase = Phase::AwaitStateReadback;
                Action::ReadRcb
            }
            Phase::NeedTrigger => {
                let Some(triggers) = self.desired_triggers else {
                    return Err(self.invalidate(Issue::UnexpectedTransition));
                };
                self.phase = Phase::AwaitTrigger;
                Action::WriteTrgOps(triggers)
            }
            Phase::NeedEnable => {
                self.phase = Phase::AwaitEnable;
                Action::WriteRptEna(true)
            }
            Phase::NeedEnabledReadback => {
                self.phase = Phase::AwaitEnabledReadback;
                Action::ReadRcb
            }
            Phase::Invalid => return Err(self.failure.unwrap_or(Issue::UnexpectedTransition)),
            _ => return Ok(None),
        };
        Ok(Some(action))
    }

    /// A positively correlated invalid-value result can retire a saved anchor.
    /// A generic failure (including a denied or unavailable resource) cannot.
    pub fn entry_unavailable(&mut self) -> Issue {
        let cause = match (self.phase, self.resuming) {
            (Phase::AwaitAnchor, true) => Issue::ResumeRejected,
            (Phase::AwaitAnchor, false) => Issue::WriteRejected,
            _ => Issue::UnexpectedTransition,
        };
        self.invalidate(cause)
    }

    /// Only a correlated, positive MMS write result may advance a phase.
    pub fn write_result(&mut self, accepted: bool) -> Result<(), Issue> {
        let next = match self.phase {
            Phase::AwaitReservation => self.after_reservation(),
            Phase::AwaitAnchor => Phase::NeedStateReadback,
            Phase::AwaitTrigger => Phase::NeedStateReadback,
            Phase::AwaitEnable => Phase::NeedEnabledReadback,
            _ => return Err(self.invalidate(Issue::UnexpectedTransition)),
        };
        if !accepted {
            return Err(self.invalidate(Issue::WriteRejected));
        }
        if self.phase == Phase::AwaitTrigger {
            self.trigger_configured = true;
        }
        self.phase = next;
        Ok(())
    }

    /// Verify the whole RCB after reservation/anchor and after enable. A
    /// successful write alone does not authorize a report baseline.
    pub fn readback(&mut self, observed: &State<'_>) -> Result<(), Issue> {
        if !matches!(
            self.phase,
            Phase::AwaitStateReadback | Phase::AwaitEnabledReadback
        ) {
            return Err(self.invalidate(Issue::UnexpectedTransition));
        }
        if let Err(issue) = Self::validate_identity(&self.binding, observed) {
            return Err(self.invalidate(issue));
        }
        let enabled = self.phase == Phase::AwaitEnabledReadback;
        if observed.enabled != enabled || !self.reservation_confirmed(observed) {
            return Err(self.invalidate(Issue::StateReadback));
        }
        if !enabled {
            if observed.general_interrogation {
                return Err(self.invalidate(Issue::StateReadback));
            }
            if self.binding.buffered() {
                let Some(entry) = observed.entry_id else {
                    return Err(self.invalidate(Issue::EntryId));
                };
                let Ok(entry) = <[u8; 8]>::try_from(entry) else {
                    return Err(self.invalidate(Issue::EntryId));
                };
                if self.anchor != (!entry.iter().all(|byte| *byte == 0)).then_some(entry) {
                    return Err(self.invalidate(Issue::AnchorReadback));
                }
            }
            if observed.triggers.general_interrogation {
                self.desired_triggers = Some(observed.triggers);
                self.phase = Phase::NeedEnable;
            } else if self.trigger_configured {
                return Err(self.invalidate(Issue::StateReadback));
            } else {
                let mut triggers = observed.triggers;
                triggers.general_interrogation = true;
                self.desired_triggers = Some(triggers);
                self.phase = Phase::NeedTrigger;
            }
        } else {
            if !observed.triggers.general_interrogation
                || self.desired_triggers != Some(observed.triggers)
            {
                return Err(self.invalidate(Issue::StateReadback));
            }
            self.phase = Phase::EnabledWithoutBaseline;
        }
        Ok(())
    }

    /// A successful read on the same association must still show this exact
    /// enabled RCB use. The caller closes the association on any error.
    /// Owner bytes are diagnostic, never an ownership proof.
    pub fn live_readback(&self, observed: &State<'_>) -> Result<(), Issue> {
        if self.phase != Phase::EnabledWithoutBaseline {
            return Err(Issue::UnexpectedTransition);
        }
        Self::validate_identity(&self.binding, observed)?;
        if !observed.enabled
            || !self.reservation_confirmed(observed)
            || !observed.triggers.general_interrogation
            || self.desired_triggers != Some(observed.triggers)
        {
            return Err(Issue::StateReadback);
        }
        Ok(())
    }

    pub fn association_lost(&mut self) -> Issue {
        self.invalidate(Issue::AssociationLost)
    }

    fn after_reservation(&self) -> Phase {
        if self.anchor.is_some() {
            Phase::NeedAnchor
        } else {
            Phase::NeedStateReadback
        }
    }

    fn validate_identity(binding: &Binding, observed: &State<'_>) -> Result<(), Issue> {
        if binding.buffered() != (observed.kind == Kind::Buffered)
            || binding.report_id() != observed.report_id
            || binding.data_set() != observed.data_set
            || binding.conf_rev() != u128::from(observed.conf_rev)
        {
            return Err(Issue::Identity);
        }
        observed
            .validate_reporting_options()
            .map_err(|_| Issue::UnsupportedOptions)
    }

    fn reservation_confirmed(&self, observed: &State<'_>) -> bool {
        match self.policy {
            Policy::UrUnreserved | Policy::UrPreconfigured => observed.reservation == Some(true),
            Policy::BrTimed { .. } => observed
                .reservation_time_seconds
                .is_some_and(|seconds| seconds > 0),
            Policy::BrPreconfigured { .. } => observed.reservation_time_seconds == Some(-1),
            Policy::BrImplicitNoReservationField => observed.reservation_time_seconds.is_none(),
        }
    }

    fn invalidate(&mut self, issue: Issue) -> Issue {
        let issue = self.failure.unwrap_or(issue);
        self.phase = Phase::Invalid;
        self.failure = Some(issue);
        issue
    }
}
