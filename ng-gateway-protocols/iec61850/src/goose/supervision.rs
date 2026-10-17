//! Caller-clocked TAL and counter supervision for one already qualified stream.
//!
//! The caller must validate frame identity, mapping flags, commissioning state,
//! complete member types and same-state payload consistency before observation.
//! Ordering acceptance alone never establishes a gateway Current sample.

use crate::error::ProtocolError;

/// Explicit per-publisher timing policy; no global Edition or clock is inferred.
#[derive(Debug, Clone, Copy)]
pub struct Policy {
    /// Multiplier in the verified subscriber tolerance formula.
    pub tal_multiplier: u32,
    /// Additional monotonic milliseconds in that formula.
    pub offset_ms: u32,
    /// Local upper bound on untrusted publisher TAL values.
    pub max_tal_ms: u32,
}

/// Already qualified frame counters; the publisher clock is deliberately absent.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Observation {
    /// Nonzero publisher state number.
    pub state_number: u32,
    /// Zero for an initial state transmission, otherwise a nonzero sequence.
    pub sequence_number: u32,
    /// Publisher-advertised TAL in milliseconds.
    pub time_allowed_to_live: u32,
}

/// Two qualified instants in one caller-owned monotonic clock domain.
/// Native queue delay never moves the original reception window forward.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Reception {
    /// Original reception instant, conservatively qualified by the capture owner.
    pub received_at_ms: u64,
    /// Actual processing instant; only this clock advances mutable supervision.
    pub processed_at_ms: u64,
}

impl Reception {
    /// Derive the original exclusive window, independent of later processing or admission.
    pub(crate) fn deadline(
        self,
        observation: Observation,
        policy: Policy,
    ) -> Result<u64, ProtocolError> {
        let tolerance = u64::from(observation.time_allowed_to_live)
            .checked_mul(u64::from(policy.tal_multiplier))
            .and_then(|value| value.checked_add(u64::from(policy.offset_ms)))
            .ok_or(ProtocolError::DeadlineOverflow)?;
        self.received_at_ms
            .checked_add(tolerance)
            .ok_or(ProtocolError::DeadlineOverflow)
    }
}

impl Observation {
    /// Check only the explicit counter/TAL bounds before payload or delivery decisions.
    /// This does not qualify identity, source freshness, authentication or host storage.
    pub fn fits_policy(self, policy: Policy) -> bool {
        self.state_number != 0
            && self.time_allowed_to_live != 0
            && self.time_allowed_to_live <= policy.max_tal_ms
    }
}

/// Counter and age outcome; rejection cannot renew the last valid observation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Decision {
    /// First complete qualified observation of this supervisor instance.
    Baseline,
    /// A new state, with the exact skipped nonzero-counter distance.
    StateChanged { skipped_states: u32 },
    /// Same state, later sequence, with exact missing retransmission count.
    Retransmission { skipped_sequences: u32 },
    /// A complete fresh baseline after the previous TAL supervision expired.
    /// Counter decrease is not automatically classified as an attack.
    Recovered,
    /// Exact repeated counter pair; it cannot extend the expiration timer.
    Duplicate,
    /// Older/ambiguous counters, including same-state sequence zero after progress.
    LateOrAmbiguous,
    /// A local or wire counter/TAL constraint failed without changing its baseline.
    InvalidObservation,
    /// The complete original reception window ended before processing.
    ExpiredObservation,
}

/// One state source, independent from simulated sources and other publishers.
#[derive(Clone)]
pub struct Supervisor {
    policy: Policy,
    last_time_ms: Option<u64>,
    last: Option<Observation>,
    deadline_ms: Option<u64>,
    stale: bool,
    source_epoch: u64,
}

fn distance_nonzero(previous: u32, next: u32) -> Option<u32> {
    if previous == 0 || next == 0 || previous == next {
        return None;
    }
    let distance = if next > previous {
        next - previous
    } else {
        (u32::MAX - previous) + next
    };
    (distance <= u32::MAX / 2).then_some(distance)
}

impl Supervisor {
    /// Validate the declared timing formula before accepting any observation.
    pub fn new(policy: Policy) -> Result<Self, ProtocolError> {
        if policy.tal_multiplier == 0
            || policy.tal_multiplier > 16
            || policy.offset_ms > 60_000
            || policy.max_tal_ms == 0
            || policy.max_tal_ms > 3_600_000
        {
            return Err(ProtocolError::InvalidConfiguration(
                "GOOSE TAL supervision policy",
            ));
        }
        Ok(Self {
            policy,
            last_time_ms: None,
            last: None,
            deadline_ms: None,
            stale: false,
            source_epoch: 0,
        })
    }

    /// The absolute monotonic deadline of the last accepted observation.
    pub fn deadline_ms(&self) -> Option<u64> {
        self.deadline_ms
    }

    /// Publisher-baseline generation for rejecting work from a retired baseline.
    pub fn source_epoch(&self) -> u64 {
        self.source_epoch
    }

    /// Whether the previously accepted source has expired without a new baseline.
    pub fn is_stale(&self) -> bool {
        self.stale
    }

    /// Counters of the last qualified progress; this grants no host admission.
    pub fn last_observation(&self) -> Option<Observation> {
        self.last
    }

    /// Advance caller time. True is emitted exactly once for a new Stale transition.
    /// A receiver must poll this timer even during malformed or mismatching traffic.
    pub fn advance(&mut self, now_ms: u64) -> Result<bool, ProtocolError> {
        if self.last_time_ms.is_some_and(|old| now_ms < old) {
            return Err(ProtocolError::NonMonotonicTime);
        }
        self.last_time_ms = Some(now_ms);
        if !self.stale && self.deadline_ms.is_some_and(|deadline| now_ms >= deadline) {
            self.stale = true;
            return Ok(true);
        }
        Ok(false)
    }

    /// Inspect a qualified packet after advancing time. No duplicate, invalid or
    /// older packet can renew TAL, replace its counter baseline or increment epoch.
    pub fn observe(
        &mut self,
        observation: Observation,
        reception: Reception,
    ) -> Result<Decision, ProtocolError> {
        self.advance(reception.processed_at_ms)?;
        if reception.received_at_ms > reception.processed_at_ms {
            return Ok(Decision::InvalidObservation);
        }
        if !observation.fits_policy(self.policy) {
            return Ok(Decision::InvalidObservation);
        }
        let deadline = reception.deadline(observation, self.policy)?;
        if reception.processed_at_ms >= deadline {
            return Ok(Decision::ExpiredObservation);
        }
        let decision = match self.last {
            None => Decision::Baseline,
            Some(old)
                if old.state_number == observation.state_number
                    && old.sequence_number == observation.sequence_number =>
            {
                Decision::Duplicate
            }
            Some(old) if old.state_number == observation.state_number => {
                let distance = if old.sequence_number == 0
                    && observation.sequence_number != 0
                    && observation.sequence_number <= u32::MAX / 2
                {
                    Some(observation.sequence_number)
                } else {
                    distance_nonzero(old.sequence_number, observation.sequence_number)
                };
                match distance {
                    Some(_) if self.stale => Decision::Recovered,
                    Some(distance) => Decision::Retransmission {
                        skipped_sequences: distance - 1,
                    },
                    None => Decision::LateOrAmbiguous,
                }
            }
            Some(_) if self.stale => Decision::Recovered,
            Some(old) => match distance_nonzero(old.state_number, observation.state_number) {
                Some(distance) => Decision::StateChanged {
                    skipped_states: distance - 1,
                },
                None => Decision::LateOrAmbiguous,
            },
        };
        if matches!(decision, Decision::Duplicate | Decision::LateOrAmbiguous) {
            return Ok(decision);
        }
        let epoch = if matches!(decision, Decision::Baseline | Decision::Recovered) {
            self.source_epoch
                .checked_add(1)
                .ok_or(ProtocolError::DeadlineOverflow)?
        } else {
            self.source_epoch
        };
        self.last = Some(observation);
        self.deadline_ms = Some(deadline);
        self.source_epoch = epoch;
        self.stale = false;
        Ok(decision)
    }
}
