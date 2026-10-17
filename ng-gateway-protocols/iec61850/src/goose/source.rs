//! Retained source state and transactional delivery under an explicit local policy.
//!
//! The model owner must qualify the mapping/profile before constructing a binding.
//! Counter progress, a recovery confirmation, and a delivery commit do not establish
//! authentication or replay protection. The runtime translates a genuine, complete
//! host ingress receipt into `Admission` and publishes any expiration immediately.

use crate::{
    asn1::retention::{Budget, Limits as RetentionLimits, Pool},
    error::ProtocolError,
    goose::{
        binding::{Binding, Matched, Rejection, StateConsistency},
        supervision::{Decision, Observation, Policy as TimingPolicy, Reception, Supervisor},
        wire::Frame,
    },
};
use std::sync::Arc;

/// Local recovery/storage policy, separate from the qualified timing profile.
#[derive(Clone, Copy, Debug)]
pub struct Policy {
    /// Explicit subscriber tolerance, selected from the applicable source evidence.
    pub timing: TimingPolicy,
    /// Per-baseline depth, node and logical allocation limits.
    pub retention: RetentionLimits,
    /// Complete frames with forward state/sequence progress after a gap/loss.
    /// Equal-state frames additionally require an unchanged complete payload.
    /// This local confirmation policy is not an inferred IEC conformance rule.
    pub recovery_confirmations: u8,
}

/// Protocol delivery state; the runtime owns the authoritative PointSample store.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Status {
    /// No complete baseline has passed the runtime's delivery boundary.
    Unknown,
    /// A delivered baseline has a live monotonic supervision window.
    Active,
    /// The last delivered baseline expired; its complete values remain retained.
    Expired,
    /// A delivery loss/content conflict or a new baseline requires qualification.
    Recovering,
}

/// Source-local loss requiring a new full delivery, without an attack conclusion.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Invalidation {
    /// Capture continuity or its qualified clock domain was permanently lost.
    CaptureRetired,
    /// A pending complete delivery was dropped or its receipt was invalid.
    IncompleteDelivery,
    /// Equal stNum carried different event time or abstract values while live.
    PayloadConflict,
    /// A complete candidate could not be retained under local/shared storage limits.
    Retention,
    /// Qualified input could not be processed while a prior host delivery was unresolved.
    Overload,
}

/// Rejected observations never replace values or renew supervision.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Ignored {
    /// This physical capture generation has permanently lost admission authority.
    RetiredCapture,
    /// Identity, flags, revision, commissioning or complete type checks failed.
    Binding(Rejection),
    /// Equal stNum carried another payload before a recovery boundary.
    PayloadConflict,
    /// The exact counter pair repeated, including after an expired baseline.
    Duplicate,
    /// No unambiguous forward counter progress was established.
    LateOrAmbiguous,
    /// The explicit counter/TAL policy rejected the observation.
    InvalidObservation,
    /// The original qualified packet window expired before source processing.
    ExpiredObservation,
    /// The owner must resolve its original pending delivery before advancing this source.
    PendingDelivery,
}

/// Exact proposed source generation and deadline, never renewed by a slow waiter.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Window {
    /// Immutable owner/model/capture/source identity captured at guard creation.
    pub binding: Identity,
    /// New on each complete recovery baseline, retained across live state changes.
    pub source_epoch: u64,
    /// Unique even if a previous delivery was dropped before epoch publication.
    pub delivery_attempt: u64,
    /// Monotonic reception instant of this qualified progress.
    pub received_at_ms: u64,
    /// Exclusive host-admission deadline under the explicit subscriber policy.
    pub deadline_ms: u64,
}

/// Caller-issued source identity; all generations belong to one immutable capture attempt.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Identity {
    /// Nonzero owner scope, unique among simultaneously active capture groups.
    pub scope: u64,
    /// Nonzero engineering/model generation within this scope.
    pub model_generation: u64,
    /// Nonzero capture attempt, changed before a replacement capture is opened.
    pub capture_generation: u64,
    /// Unique source ordinal in the immutable group, including its raw flag domain.
    pub source_index: u32,
}

/// Runtime evidence of atomic acceptance of every projected point in this plan.
/// The runtime must additionally check its host generation and exact sample count.
#[derive(Clone, Copy, Debug)]
pub struct Admission {
    /// The window captured from this exact plan before host acceptance.
    pub window: Window,
    /// The host's admission point, converted into the same monotonic time domain.
    pub admitted_at_ms: u64,
}

/// Complete host admission can finish after TAL; expiration is never suppressed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Commit {
    /// Epoch of the complete delivered values, including an already expired result.
    pub source_epoch: u64,
    /// Any result other than Active requires an immediate runtime freshness transition.
    pub status: Status,
}

/// A complete source decision, separate from packet decoding and host acceptance.
pub enum Outcome<'a> {
    /// Values and the original deadline remain owned until exact host disposition.
    Plan(Plan<'a>),
    /// No complete host update is authorized by this observation.
    Ignored(Ignored),
    /// Complete recovery evidence is retained, but no host Current is authorized.
    Probing {
        /// Complete observations with verified forward state/sequence progress.
        confirmations: u8,
        /// The configured local confirmation threshold.
        required: u8,
    },
}

// Declaration order destroys the complete payload before returning its pool charge.
struct Stored {
    frame: Frame<'static>,
    budget: Budget,
}

impl Stored {
    fn new(
        frame: Frame<'_>,
        pool: &Arc<Pool>,
        limits: RetentionLimits,
    ) -> Result<Self, ProtocolError> {
        let mut budget = pool.budget(limits)?;
        let frame = frame.retain(&mut budget)?;
        Ok(Self { frame, budget })
    }
}

struct Probe {
    stored: Stored,
    timing: Supervisor,
    confirmations: u8,
}

struct Pending {
    candidate: Option<Stored>,
    next: Supervisor,
    observation: Observation,
    decision: Decision,
    window: Window,
    wire_loss: bool,
}

/// One immutable source/model and its complete retained delivery lineage.
/// Bindings in distinct raw-flag domains must use distinct guards and timers.
pub struct Guard {
    identity: Identity,
    binding: Binding,
    policy: Policy,
    pool: Arc<Pool>,
    timing: Supervisor,
    baseline: Option<Stored>,
    probe: Option<Probe>,
    pending: Option<Pending>,
    source_epoch: u64,
    allocated_epoch: u64,
    delivery_attempt: u64,
    invalidation: Option<Invalidation>,
    retired: bool,
}

impl Guard {
    /// Validate recovery policy before retaining any incoming values.
    pub fn new(
        identity: Identity,
        binding: Binding,
        policy: Policy,
        pool: Arc<Pool>,
    ) -> Result<Self, ProtocolError> {
        if identity.scope == 0 || identity.model_generation == 0 || identity.capture_generation == 0
        {
            return Err(ProtocolError::InvalidConfiguration(
                "GOOSE source binding identity",
            ));
        }
        if !(2..=16).contains(&policy.recovery_confirmations) {
            return Err(ProtocolError::InvalidConfiguration(
                "GOOSE recovery confirmations",
            ));
        }
        Budget::new(policy.retention)?;
        let timing = Supervisor::new(policy.timing)?;
        Ok(Self {
            identity,
            binding,
            policy,
            pool,
            timing,
            baseline: None,
            probe: None,
            pending: None,
            source_epoch: 0,
            allocated_epoch: 0,
            delivery_attempt: 0,
            invalidation: None,
            retired: false,
        })
    }

    /// Last complete delivered state; expiration retains its original event/value evidence.
    pub fn baseline(&self) -> Option<&Frame<'static>> {
        self.baseline.as_ref().map(|stored| &stored.frame)
    }

    /// Host-delivered generation, distinct from a supervisor's wire-only baseline counter.
    pub fn source_epoch(&self) -> u64 {
        self.source_epoch
    }

    /// Current delivery qualification, not an independent host storage assertion.
    pub fn status(&self) -> Status {
        if self.invalidation.is_some() || self.probe.is_some() || self.pending.is_some() {
            Status::Recovering
        } else if self.baseline.is_none() {
            Status::Unknown
        } else if self.timing.is_stale() {
            Status::Expired
        } else {
            Status::Active
        }
    }

    /// Permanently fence this capture, retaining delivered evidence for freshness publication.
    pub fn retire(&mut self) {
        self.retired = true;
        self.pending = None;
        self.probe = None;
        self.invalidation = Some(Invalidation::CaptureRetired);
    }

    /// Latest source-local loss; a successful complete recovery clears it.
    pub fn invalidation(&self) -> Option<Invalidation> {
        self.invalidation
    }

    /// Logical live storage charged by this guard, including probes/pending delivery.
    pub fn retained_bytes(&self) -> usize {
        self.baseline
            .as_ref()
            .map_or(0, |value| value.budget.used_bytes())
            + self
                .probe
                .as_ref()
                .map_or(0, |value| value.stored.budget.used_bytes())
            + self
                .pending
                .as_ref()
                .and_then(|value| value.candidate.as_ref())
                .map_or(0, |value| value.budget.used_bytes())
    }

    /// Next live source/probe boundary; an already expired deadline is not rescheduled.
    pub fn next_deadline_ms(&self) -> Option<u64> {
        if self.retired {
            return None;
        }
        let baseline = (!self.timing.is_stale())
            .then(|| self.timing.deadline_ms())
            .flatten();
        let probe = self
            .probe
            .as_ref()
            .and_then(|value| value.timing.deadline_ms());
        let pending = self.pending.as_ref().map(|value| value.window.deadline_ms);
        [baseline, probe, pending].into_iter().flatten().min()
    }

    /// Advance the one caller clock even when no frame is received or accepted.
    /// Returns true when a delivered or unresolved delivery window newly expires.
    /// The runtime must mark its owned points unavailable even if a receipt was lost.
    pub fn advance(&mut self, now_ms: u64) -> Result<bool, ProtocolError> {
        let expired = self.timing.advance(now_ms)?;
        let mut delivery_expired = false;
        if let Some(pending) = &mut self.pending {
            pending.next.advance(now_ms)?;
            delivery_expired = pending.next.is_stale();
        }
        if delivery_expired {
            self.pending = None;
            self.invalidation = Some(Invalidation::IncompleteDelivery);
        }
        if let Some(probe) = &mut self.probe {
            if probe.timing.advance(now_ms)? {
                self.probe = None;
            }
        }
        Ok(expired || delivery_expired)
    }

    /// Reclaim the original retained delivery after its waiter was lost.
    /// This returns the same attempt/epoch/deadline; it never renews authorization.
    pub fn resume_delivery(&mut self, now_ms: u64) -> Result<Option<Plan<'_>>, ProtocolError> {
        self.advance(now_ms)?;
        let Some(pending) = &self.pending else {
            return Ok(None);
        };
        let observation = pending.observation;
        let decision = pending.decision;
        let window = pending.window;
        Ok(Some(Plan {
            owner: self,
            observation,
            decision,
            window,
            disposed: false,
        }))
    }

    /// Qualify one full frame. Live equal-state retransmissions reuse retained storage.
    /// A gap/loss starts a bounded complete forward-progress recovery probe.
    pub fn plan(
        &mut self,
        frame: Frame<'_>,
        reception: Reception,
    ) -> Result<Outcome<'_>, ProtocolError> {
        self.advance(reception.processed_at_ms)?;
        if self.retired {
            return Ok(Outcome::Ignored(Ignored::RetiredCapture));
        }
        let matched = match self.binding.match_frame(&frame) {
            Ok(value) => value,
            Err(reason) => return Ok(Outcome::Ignored(Ignored::Binding(reason))),
        };
        let observation = Observation::from(&frame);
        if !observation.fits_policy(self.policy.timing) {
            return Ok(Outcome::Ignored(Ignored::InvalidObservation));
        }
        if reception.received_at_ms > reception.processed_at_ms {
            return Ok(Outcome::Ignored(Ignored::InvalidObservation));
        }
        if reception.processed_at_ms >= reception.deadline(observation, self.policy.timing)? {
            return Ok(Outcome::Ignored(Ignored::ExpiredObservation));
        }
        if let Some(pending) = &self.pending {
            let stored = pending
                .candidate
                .as_ref()
                .or(self.baseline.as_ref())
                .ok_or(ProtocolError::Poisoned)?;
            if matched.compare_state(&Matched {
                frame: &stored.frame,
            })? == StateConsistency::Consistent
                && observation.state_number == pending.observation.state_number
                && observation.sequence_number == pending.observation.sequence_number
            {
                return Ok(Outcome::Ignored(Ignored::Duplicate));
            }
            self.pending
                .as_mut()
                .ok_or(ProtocolError::Poisoned)?
                .wire_loss = true;
            self.invalidation = Some(Invalidation::Overload);
            return Ok(Outcome::Ignored(Ignored::PendingDelivery));
        }
        let relation = self
            .baseline
            .as_ref()
            .map(|old| matched.compare_state(&Matched { frame: &old.frame }))
            .transpose()?;
        let recovering = self.timing.is_stale() || self.invalidation.is_some();
        if relation == Some(StateConsistency::Conflict) && !recovering {
            self.invalidation = Some(Invalidation::PayloadConflict);
            return Ok(Outcome::Ignored(Ignored::PayloadConflict));
        }
        if recovering {
            if relation == Some(StateConsistency::Consistent)
                && self.timing.last_observation().is_some_and(|old| {
                    old.state_number == observation.state_number
                        && old.sequence_number == observation.sequence_number
                })
            {
                return Ok(Outcome::Ignored(Ignored::Duplicate));
            }
            return self.recover(frame, observation, reception);
        }
        let mut next = self.timing.clone();
        let decision = next.observe(observation, reception)?;
        let candidate = match decision {
            Decision::Baseline | Decision::StateChanged { .. } => Some(self.store(frame)?),
            Decision::Retransmission { .. } => None,
            other => return Ok(Outcome::Ignored(Ignored::try_from(other)?)),
        };
        let epoch = if decision == Decision::Baseline {
            self.next_epoch()?
        } else {
            self.source_epoch
        };
        self.delivery(
            candidate,
            next,
            observation,
            epoch,
            reception.received_at_ms,
            decision,
        )
    }

    fn next_epoch(&self) -> Result<u64, ProtocolError> {
        self.allocated_epoch
            .checked_add(1)
            .ok_or(ProtocolError::DeadlineOverflow)
    }

    fn store(&mut self, frame: Frame<'_>) -> Result<Stored, ProtocolError> {
        match Stored::new(frame, &self.pool, self.policy.retention) {
            Ok(value) => Ok(value),
            Err(error) => {
                self.invalidation = Some(Invalidation::Retention);
                Err(error)
            }
        }
    }

    fn recover(
        &mut self,
        frame: Frame<'_>,
        observation: Observation,
        reception: Reception,
    ) -> Result<Outcome<'_>, ProtocolError> {
        if let Some(probe) = &self.probe {
            let current = Matched { frame: &frame };
            let old = Matched {
                frame: &probe.stored.frame,
            };
            let relation = current.compare_state(&old)?;
            if matches!(
                relation,
                StateConsistency::Consistent | StateConsistency::DifferentState
            ) {
                let mut next = probe.timing.clone();
                match (next.observe(observation, reception)?, relation) {
                    (Decision::Retransmission { .. }, StateConsistency::Consistent)
                    | (Decision::StateChanged { .. }, StateConsistency::DifferentState) => {
                        let confirmations = probe.confirmations + 1;
                        if relation == StateConsistency::DifferentState {
                            // No host delivery is authorized for a probe. Retire its old
                            // values before copying the newer complete state: at most
                            // the delivered baseline and one candidate remain charged.
                            self.probe = None;
                            let stored = self.store(frame)?;
                            self.probe = Some(Probe {
                                stored,
                                timing: next,
                                confirmations,
                            });
                        } else {
                            let probe = self.probe.as_mut().ok_or(ProtocolError::Poisoned)?;
                            probe.timing = next;
                            probe.confirmations = confirmations;
                        }
                        if confirmations >= self.policy.recovery_confirmations {
                            let epoch = self.next_epoch()?;
                            let probe = self.probe.take().ok_or(ProtocolError::Poisoned)?;
                            return self.delivery(
                                Some(probe.stored),
                                probe.timing,
                                observation,
                                epoch,
                                reception.received_at_ms,
                                Decision::Recovered,
                            );
                        }
                        return Ok(Outcome::Probing {
                            confirmations,
                            required: self.policy.recovery_confirmations,
                        });
                    }
                    (other, _) => return Ok(Outcome::Ignored(Ignored::try_from(other)?)),
                }
            }
        }
        let mut timing = Supervisor::new(self.policy.timing)?;
        let decision = timing.observe(observation, reception)?;
        if decision != Decision::Baseline {
            return Ok(Outcome::Ignored(Ignored::try_from(decision)?));
        }
        // Replaced probe storage is destroyed before another candidate is retained.
        self.probe = None;
        let stored = self.store(frame)?;
        self.probe = Some(Probe {
            stored,
            timing,
            confirmations: 1,
        });
        Ok(Outcome::Probing {
            confirmations: 1,
            required: self.policy.recovery_confirmations,
        })
    }

    fn delivery(
        &mut self,
        candidate: Option<Stored>,
        next: Supervisor,
        observation: Observation,
        epoch: u64,
        now_ms: u64,
        decision: Decision,
    ) -> Result<Outcome<'_>, ProtocolError> {
        let attempt = self
            .delivery_attempt
            .checked_add(1)
            .ok_or(ProtocolError::DeadlineOverflow)?;
        let deadline_ms = next.deadline_ms().ok_or(ProtocolError::Poisoned)?;
        let window = Window {
            binding: self.identity,
            source_epoch: epoch,
            delivery_attempt: attempt,
            received_at_ms: now_ms,
            deadline_ms,
        };
        self.delivery_attempt = attempt;
        self.allocated_epoch = self.allocated_epoch.max(epoch);
        self.pending = Some(Pending {
            candidate,
            next,
            observation,
            decision,
            window,
            wire_loss: false,
        });
        Ok(Outcome::Plan(Plan {
            owner: self,
            observation,
            decision,
            window,
            disposed: false,
        }))
    }
}

/// An exclusive delivery owner: the same source cannot advance until its disposition.
#[must_use = "commit a genuine complete receipt or explicitly discard; dropping retains unresolved ownership"]
pub struct Plan<'a> {
    owner: &'a mut Guard,
    observation: Observation,
    decision: Decision,
    window: Window,
    disposed: bool,
}

impl Plan<'_> {
    /// Immutable values for this complete atomic host update, never borrowed from capture.
    pub fn frame(&self) -> Result<&Frame<'static>, ProtocolError> {
        self.owner
            .pending
            .as_ref()
            .and_then(|pending| pending.candidate.as_ref())
            .or(self.owner.baseline.as_ref())
            .map(|value| &value.frame)
            .ok_or(ProtocolError::Poisoned)
    }

    /// Latest qualified counters/TAL, separate from the retained state-change frame.
    pub fn observation(&self) -> Observation {
        self.observation
    }

    /// Wire progress/loss evidence, separate from complete host admission.
    pub fn decision(&self) -> Decision {
        self.decision
    }

    /// Exact delivery attempt and its original exclusive deadline.
    pub fn window(&self) -> Window {
        self.window
    }

    /// Seal only the exact complete host receipt within its original window.
    /// A late completion retains admitted values but requires immediate expiration.
    pub fn commit(
        mut self,
        admission: Admission,
        completed_at_ms: u64,
    ) -> Result<Commit, ProtocolError> {
        if admission.window != self.window
            || admission.admitted_at_ms < self.window.received_at_ms
            || admission.admitted_at_ms >= self.window.deadline_ms
            || completed_at_ms < admission.admitted_at_ms
        {
            return Err(ProtocolError::InvalidValue(
                "GOOSE complete delivery receipt",
            ));
        }
        self.owner
            .pending
            .as_mut()
            .ok_or(ProtocolError::Poisoned)?
            .next
            .advance(completed_at_ms)?;
        let pending = self.owner.pending.take().ok_or(ProtocolError::Poisoned)?;
        if let Some(candidate) = pending.candidate {
            self.owner.baseline = Some(candidate);
        }
        self.owner.timing = pending.next;
        self.owner.source_epoch = self.window.source_epoch;
        self.owner.invalidation = pending.wire_loss.then_some(Invalidation::Overload);
        self.disposed = true;
        Ok(Commit {
            source_epoch: self.window.source_epoch,
            status: self.owner.status(),
        })
    }

    /// Dispose of a delivery only after the owner proves no host acceptance is unresolved.
    /// A runtime must first join/inspect any native completion that could still publish it.
    pub fn discard(mut self) {
        self.owner.pending = None;
        self.owner.invalidation = Some(Invalidation::IncompleteDelivery);
        self.disposed = true;
    }
}

impl Drop for Plan<'_> {
    fn drop(&mut self) {
        if !self.disposed {
            self.owner.invalidation = Some(Invalidation::IncompleteDelivery);
        }
    }
}

impl From<&Frame<'_>> for Observation {
    fn from(frame: &Frame<'_>) -> Self {
        Self {
            state_number: frame.pdu.state_number,
            sequence_number: frame.pdu.sequence_number,
            time_allowed_to_live: frame.pdu.time_allowed_to_live,
        }
    }
}

impl TryFrom<Decision> for Ignored {
    type Error = ProtocolError;

    fn try_from(decision: Decision) -> Result<Self, Self::Error> {
        match decision {
            Decision::Duplicate => Ok(Self::Duplicate),
            Decision::LateOrAmbiguous => Ok(Self::LateOrAmbiguous),
            Decision::InvalidObservation => Ok(Self::InvalidObservation),
            Decision::ExpiredObservation => Ok(Self::ExpiredObservation),
            _ => Err(ProtocolError::Poisoned),
        }
    }
}
