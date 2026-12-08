//! Durable alarm transition intent and recovery facts shared by future storage owners.

use crate::error::NGResult;
use async_trait::async_trait;
use ng_gateway_models::sample::PointSample;
use std::num::NonZeroU64;
use uuid::Uuid;

/// The stable identity of one occurrence across all transitions.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct OccurrenceId(pub Uuid);

/// The stable identity of an immutable event across commit retries.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct EventId(pub Uuid);

/// Both identities and the exact order within this occurrence.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct EventKey {
    /// Generated once when accepting the original intent.
    pub event: EventId,
    /// Occurrence affected by the transition.
    pub occurrence: OccurrenceId,
    /// Positive sequence reserved for this transition.
    pub sequence: NonZeroU64,
    /// Digest of the original immutable event, projection, routes and capacity reservation.
    pub intent_sha256: [u8; 32],
}

/// Rule binding frozen when an event was accepted.
pub struct RuleRevision {
    /// Stable rule identity.
    pub id: Uuid,
    /// Rule generation used to evaluate the observation.
    pub revision: NonZeroU64,
}

/// Original evidence needed to reconstruct the committed facts.
pub enum Source<'a> {
    /// Evaluator-owned point and rule revision.
    Threshold {
        /// Exact rule that evaluated the point.
        rule: RuleRevision,
        /// Original sample including quality, time and source generations.
        sample: &'a PointSample,
    },
    /// Native evidence remains tied to its source connection.
    Native {
        /// Device emitting the original event.
        device: i32,
        /// Connection generation owning the native evidence.
        session: NonZeroU64,
        /// Exact native event bytes as captured by the adapter.
        evidence: &'a [u8],
    },
    /// Platform evidence comes from one identifiable installed resource.
    Platform {
        /// Logical identity of the observed resource.
        resource: &'a str,
        /// Accepted evidence for this transition.
        evidence: &'a [u8],
    },
}

/// Condition state and acknowledgement are separate facts.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Condition {
    /// An occurrence is currently active.
    Active,
    /// The observed condition recovered.
    Cleared,
    /// The owning rule or source was explicitly retired.
    Retired,
}

/// Immutable transition fact recorded independently from the current projection.
pub enum Transition<'a> {
    /// A condition became active.
    Raised,
    /// The original condition recovered.
    Cleared,
    /// An authorized operator recorded acknowledgement of the occurrence.
    Acknowledged {
        /// Principal who authorized the original command.
        principal: i32,
        /// Original recorded explanation.
        reason: &'a str,
    },
    /// The condition's source or rule was retired.
    Retired,
}

/// Current occurrence projection to commit alongside the immutable event.
pub struct Projection {
    /// Actual condition transition, independently of operator acknowledgement.
    pub condition: Condition,
    /// Event that recorded operator acknowledgement, when present.
    pub acknowledged_by: Option<EventId>,
}

/// The destination instance selected when the event was accepted.
pub struct Destination<'a> {
    /// Stable sink identity.
    pub id: Uuid,
    /// Exact instance holding this event's delivery.
    pub generation: NonZeroU64,
    /// Frozen encoding and transport route.
    pub route: &'a str,
}

/// Capacity held for the same transaction and its required terminal work.
pub struct Capacity {
    /// Durable backing for the event and its selected deliveries.
    pub retained_bytes: usize,
    /// Capacity reserved for a later acknowledgement or retirement.
    pub completion_bytes: usize,
}

/// One transaction updates the occurrence, event, projection, deliveries and capacity.
pub struct AlarmCommit<'a> {
    /// Identity for the write and every recovery query.
    pub key: EventKey,
    /// Sequence the transaction must compare before applying the next projection.
    pub previous: Option<NonZeroU64>,
    /// Timestamp of the original accepted transition in Unix milliseconds.
    pub accepted_at_ms: i64,
    /// Original source and its applicable rule evidence.
    pub source: Source<'a>,
    /// Event fact to append at the original position.
    pub transition: Transition<'a>,
    /// Projection that follows the original transition.
    pub projection: Projection,
    /// Selections frozen before the transaction.
    pub deliveries: &'a [Destination<'a>],
    /// Retirement reservations belong to this occurrence and its pending deliveries.
    pub capacity: Capacity,
}

/// A complete receipt identifies the same committed event and all of its associated facts.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct CommitReceipt {
    /// Exact original sequence and identities certified by storage.
    pub key: EventKey,
    /// Number of delivery records committed in the same transaction.
    pub deliveries: usize,
}

/// Evidence returned by a write or by resolving its original identity.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CommitEvidence {
    /// The occurrence, event, projection, delivery and capacity facts were verified together.
    Committed(CommitReceipt),
    /// Storage proved this exact transaction retired without committing.
    RolledBack(EventKey),
    /// The original outcome is unresolved or the facts cannot yet be verified.
    Unconfirmed(EventKey),
    /// Partial or conflicting facts prevent both publication and retry.
    Inconsistent(EventKey),
}

/// Permitted action after inspecting storage evidence for the original intent.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Recovery {
    /// Publish the durable receipt for the original event.
    Publish(CommitReceipt),
    /// Retry the original immutable intent with the same event identity.
    RetryOriginal,
    /// Keep the original identity and wait for a conclusive read.
    Wait,
    /// Keep admission and delivery closed until the mismatch is reconciled.
    Quarantine,
}

impl AlarmCommit<'_> {
    /// Only evidence matching the original event and complete destination roster can authorize publication.
    pub fn recover(&self, evidence: CommitEvidence) -> Recovery {
        match evidence {
            CommitEvidence::Committed(receipt)
                if receipt.key == self.key && receipt.deliveries == self.deliveries.len() =>
            {
                Recovery::Publish(receipt)
            }
            CommitEvidence::RolledBack(key) if key == self.key => Recovery::RetryOriginal,
            CommitEvidence::Unconfirmed(key) if key == self.key => Recovery::Wait,
            _ => Recovery::Quarantine,
        }
    }
}

/// Write and resolve the original event. Implementations must prove atomic storage semantics.
#[async_trait]
pub trait AlarmCommitStore: Send + Sync {
    /// Apply all facts once under the original identity.
    async fn commit(&self, intent: &AlarmCommit<'_>) -> NGResult<CommitEvidence>;

    /// Inspect the original event. Absence alone does not prove the write retired.
    async fn resolve(&self, key: EventKey) -> NGResult<CommitEvidence>;
}

#[cfg(test)]
mod tests {
    use super::{
        AlarmCommit, Capacity, CommitEvidence, CommitReceipt, Condition, Destination, EventId,
        EventKey, OccurrenceId, Projection, Recovery, Source, Transition,
    };
    use std::{error::Error, num::NonZeroU64};
    use uuid::Uuid;

    #[test]
    fn unknown_alarm_commit_retains_identity_and_fences_partial_facts() -> Result<(), Box<dyn Error>>
    {
        let sequence = NonZeroU64::new(3).ok_or("positive sequence")?;
        let key = EventKey {
            event: EventId(Uuid::from_u128(1)),
            occurrence: OccurrenceId(Uuid::from_u128(2)),
            sequence,
            intent_sha256: [1; 32],
        };
        let deliveries = [Destination {
            id: Uuid::from_u128(4),
            generation: sequence,
            route: "primary",
        }];
        let intent = AlarmCommit {
            key,
            previous: NonZeroU64::new(2),
            accepted_at_ms: 100,
            source: Source::Platform {
                resource: "quota",
                evidence: b"over capacity",
            },
            transition: Transition::Raised,
            projection: Projection {
                condition: Condition::Active,
                acknowledged_by: None,
            },
            deliveries: &deliveries,
            capacity: Capacity {
                retained_bytes: 64,
                completion_bytes: 16,
            },
        };
        let other = EventKey {
            event: EventId(Uuid::from_u128(5)),
            ..key
        };
        let receipt = CommitReceipt { key, deliveries: 1 };
        let disputed = EventKey {
            intent_sha256: [2; 32],
            ..key
        };
        for (evidence, expected) in [
            (CommitEvidence::Unconfirmed(key), Recovery::Wait),
            (CommitEvidence::RolledBack(key), Recovery::RetryOriginal),
            (CommitEvidence::RolledBack(other), Recovery::Quarantine),
            (CommitEvidence::Inconsistent(key), Recovery::Quarantine),
            (CommitEvidence::RolledBack(disputed), Recovery::Quarantine),
            (
                CommitEvidence::Committed(CommitReceipt {
                    key: other,
                    deliveries: 1,
                }),
                Recovery::Quarantine,
            ),
            (
                CommitEvidence::Committed(CommitReceipt { key, deliveries: 0 }),
                Recovery::Quarantine,
            ),
            (
                CommitEvidence::Committed(receipt),
                Recovery::Publish(receipt),
            ),
        ] {
            assert_eq!(intent.recover(evidence), expected);
        }
        Ok(())
    }
}
