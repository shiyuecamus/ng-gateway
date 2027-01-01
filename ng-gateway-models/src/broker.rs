//! Receipt identities for inbound broker deliveries. Transport coordinates
//! provide audit correlation and are never substituted for a business key.

use crate::identity::{MessageDigest, OperationId};
use serde::{Deserialize, Serialize};
use std::{
    fmt::{Display, Formatter, Result as FmtResult},
    num::NonZeroU16,
};
use uuid::{Error as UuidError, NonNilUuid, Uuid};

/// A rejection exists only after the journal has stored its original proof.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RejectionId(NonNilUuid);

impl TryFrom<Uuid> for RejectionId {
    type Error = UuidError;
    fn try_from(value: Uuid) -> Result<Self, Self::Error> {
        NonNilUuid::try_from(value).map(Self)
    }
}
impl From<RejectionId> for Uuid {
    fn from(value: RejectionId) -> Self {
        value.0.get()
    }
}
impl Display for RejectionId {
    fn fmt(&self, f: &mut Formatter<'_>) -> FmtResult {
        Display::fmt(&self.0.get(), f)
    }
}

/// One observation at the control journal boundary. It never describes
/// execution, PLC state or the terminal OPC UA service response.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum IngressReceipt {
    /// The non-control event has entered its original host queue.
    Queued,
    /// The exact authenticated intent exists on disk.
    Registered(OperationId),
    /// Permanent business refusal with retained evidence.
    Rejected(RejectionId),
    /// A malformed message was durably quarantined.
    InvalidPayload(RejectionId),
    /// The transaction may have committed. Resolve by business identity.
    Unknown,
    /// Admission failed before persistence could be proved.
    Unavailable,
}

/// Only publisher-independent transport metadata belongs here. Credentials
/// and user-controlled payloads never become rejection diagnostics.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "protocol", rename_all = "snake_case", deny_unknown_fields)]
pub enum BrokerPosition {
    /// A committed offset points to the record following this one.
    Kafka {
        group: String,
        topic: String,
        partition: i32,
        offset: i64,
    },
    /// Physical partition and batch index belong to the broker's original ID.
    Pulsar {
        subscription: String,
        topic: String,
        ledger: u64,
        entry: u64,
        partition: Option<i32>,
        batch_index: Option<i32>,
    },
    /// MQTT packet IDs are reusable. Never deduplicate RPCs by this field.
    ThingsBoard {
        session: String,
        topic: String,
        packet_id: NonZeroU16,
    },
}

impl BrokerPosition {
    /// Validate external identifiers before handing their allocation to a queue.
    pub fn validate(&self) -> bool {
        let valid = |text: &str| {
            !text.is_empty() && text.len() <= 1024 && !text.chars().any(char::is_control)
        };
        match self {
            Self::Kafka {
                group,
                topic,
                partition,
                offset,
            } => valid(group) && valid(topic) && *partition >= 0 && *offset >= 0,
            Self::Pulsar {
                subscription,
                topic,
                partition,
                batch_index,
                ..
            } => {
                valid(subscription)
                    && valid(topic)
                    && partition.is_none_or(|n| n >= 0)
                    && batch_index.is_none_or(|n| n >= 0)
            }
            Self::ThingsBoard { session, topic, .. } => valid(session) && valid(topic),
        }
    }

    /// Count the original string allocations, including spare buffer capacity.
    pub fn backing(&self) -> usize {
        match self {
            Self::Kafka {
                group: owner,
                topic,
                ..
            }
            | Self::Pulsar {
                subscription: owner,
                topic,
                ..
            }
            | Self::ThingsBoard {
                session: owner,
                topic,
                ..
            } => owner.capacity().saturating_add(topic.capacity()),
        }
    }
}

/// Original message witness, separate from the canonical business intent.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BrokerRecord {
    /// Original scoped transport position.
    pub position: BrokerPosition,
    /// Digest of the exact input bytes before parsing or executing a mapping.
    pub digest: MessageDigest,
    /// Original size even when an invalid payload cannot be retained.
    pub length: u64,
}

/// Stable refusal categories recorded without retaining arbitrary broker content.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Refusal {
    /// The original bytes cannot be decoded under the selected topic schema.
    Malformed,
    /// A control without a stable business key cannot enter registration.
    MissingBusinessKey,
    /// A requested target or command value does not satisfy its contract.
    InvalidControl,
    /// A resolved control was denied by the authority at its first attempt.
    PermissionDenied,
    /// This key was already used for another intent.
    ConflictingIntent,
    /// The source supplied a command outside the admissible delivery window.
    Expired,
}

impl Refusal {
    /// SQL tokens are independent of the transport's error text.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Malformed => "malformed",
            Self::MissingBusinessKey => "missing_business_key",
            Self::InvalidControl => "invalid_control",
            Self::PermissionDenied => "permission_denied",
            Self::ConflictingIntent => "conflicting_intent",
            Self::Expired => "expired",
        }
    }
}
