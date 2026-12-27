//! Durable, host-owned output receipts. Transport confirmation and independent
//! downstream observations have separate discriminators and byte identities.

use super::{Destination, Inspection, RunId};
use crate::{
    domain::configuration::ConfigurationRevision,
    error::{engineering::EngineeringError, NGError, NGResult},
};
use ng_gateway_models::{
    commissioning::EvidenceKind,
    generation::{RepairGeneration, RouteGeneration, SessionGeneration},
    sample::PointSample,
};
use ng_gateway_sdk::delivery::{
    output::{Format, Transport},
    readback::{Locator, Sink},
    DeliveryConfirmation,
};
use serde::{Deserialize, Serialize};
use serde_with::{serde_as, DisplayFromStr};
use std::num::NonZeroU64;
use uuid::Uuid;

/// Fingerprint of an exact retained encoded component.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct ContentDigest([u8; 32]);

impl From<[u8; 32]> for ContentDigest {
    fn from(bytes: [u8; 32]) -> Self {
        Self(bytes)
    }
}

impl From<ContentDigest> for [u8; 32] {
    fn from(digest: ContentDigest) -> Self {
        digest.0
    }
}

impl From<ContentDigest> for String {
    fn from(digest: ContentDigest) -> Self {
        hex::encode(digest.0)
    }
}

impl TryFrom<String> for ContentDigest {
    type Error = EngineeringError;
    fn try_from(encoded: String) -> Result<Self, Self::Error> {
        let mut bytes = [0; 32];
        if encoded.bytes().any(|b| b.is_ascii_uppercase())
            || hex::decode_to_slice(encoded, &mut bytes).is_err()
        {
            return Err(EngineeringError::Integrity("invalid verification digest"));
        }
        Ok(Self(bytes))
    }
}

/// Only bytes of the stored producer record can be compared on inspection replay.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct ReceiptDigest(pub ContentDigest);

/// Digest of the bytes returned by an independent authenticated reader.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct ObservationDigest(pub ContentDigest);

/// Receipt of a single producer message, including broker coordinates when supplied.
#[serde_as]
#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MessageId {
    /// Physical ledger, independent of the logical topic.
    #[serde_as(as = "DisplayFromStr")]
    pub ledger: u64,
    /// Broker entry in that ledger.
    #[serde_as(as = "DisplayFromStr")]
    pub entry: u64,
    /// Keep a protobuf default distinguishable from an explicit zero.
    pub partition: Option<i32>,
    /// No batch is inferred when the broker did not identify one.
    pub batch: Option<i32>,
}

#[serde_as]
#[derive(Debug, Serialize, Deserialize)]
#[serde(untagged, deny_unknown_fields)]
/// Disjoint stored shapes selected by the actual producer callback.
pub enum Position {
    /// No consumer group or offset is ever created by the producer.
    Kafka {
        partition: i32,
        #[serde_as(as = "Option<DisplayFromStr>")]
        #[serde(default, skip_serializing_if = "Option::is_none")]
        offset: Option<i64>,
        #[serde_as(as = "DisplayFromStr")]
        event_ms: i64,
        properties_sha256: ContentDigest,
    },
    /// Physical destination may be a partition of the logical topic.
    Pulsar {
        physical_topic: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        message_id: Option<MessageId>,
        #[serde_as(as = "DisplayFromStr")]
        event_ms: i64,
        properties_sha256: ContentDigest,
    },
    /// A transport acknowledgement cannot establish a platform history row.
    Mqtt { qos: u8, packet_id: Option<u16> },
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
/// The canonical sample and the mapped result intentionally have distinct digests.
pub struct Message {
    /// Actual transport selected by the route.
    pub transport: Transport,
    /// Actual serializer invoked for this message.
    pub format: Format,
    /// Logical topic recorded at send.
    pub topic: String,
    /// Digest of the original key when one was sent.
    pub key_sha256: Option<ContentDigest>,
    /// Digest of the complete encoded payload.
    pub payload_sha256: ContentDigest,
    /// Mapped customer expression, independent of its canonical input.
    pub mapped_sha256: Option<ContentDigest>,
    /// Producer acknowledgement coordinates.
    pub position: Position,
    /// Original packet index in this attempt.
    pub message_index: u32,
    /// Original serialized field position.
    pub field: String,
    /// Digest of the actual encoded sample at this field.
    pub sample_sha256: ContentDigest,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
/// Specific reason for incomplete capture at an otherwise confirmed boundary.
pub enum Gap {
    /// At least one original event could not be retained.
    OutputCaptureIncomplete,
    /// No matching address-space update was recorded.
    NoNodeApplication,
    /// The selected point was missing from the encoded fields.
    SampleOmitted,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case", deny_unknown_fields)]
/// Confirmation at the actual encoding or server boundary.
pub enum Output {
    /// The active subscription intentionally excludes this event.
    Filtered,
    /// Local server application only.
    LocalNode { namespace: String, node: String },
    /// Known capture gap, retaining a positive reason.
    Unverified { reason: Gap },
    /// Full observation included as a native encoded field.
    EncodedSample(Message),
    /// Native sample and user expression coexist without a proven mapping.
    CanonicalOnlyMappingUnverified(Message),
    /// The producer field differs from the enrolled observation.
    Conflict(Message),
}

impl Output {
    /// Preserve the originally encoded field in the relational path.
    pub fn field(&self) -> &str {
        match self {
            Self::Filtered => "filtered",
            Self::LocalNode { node, .. } => node,
            Self::Unverified { .. } => "unverified",
            Self::EncodedSample(message)
            | Self::CanonicalOnlyMappingUnverified(message)
            | Self::Conflict(message) => &message.field,
        }
    }

    /// A gap and a conflict are retained even when the transport acknowledged the batch.
    pub fn kind(&self) -> EvidenceKind {
        match self {
            Self::Filtered
            | Self::LocalNode { .. }
            | Self::EncodedSample(_)
            | Self::CanonicalOnlyMappingUnverified(_) => EvidenceKind::Delivery,
            Self::Unverified { .. } => EvidenceKind::Gap,
            Self::Conflict(_) => EvidenceKind::Conflict,
        }
    }
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
/// A producer cannot attest to a customer's application processing.
pub enum Customer {
    /// No direct application result is part of the transport proof.
    Unverified,
}

#[serde_as]
#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
/// Exact installed route and original sample behind one producer confirmation.
pub struct Receipt {
    /// Application revision active at dispatch.
    pub application_revision: ConfigurationRevision,
    /// Actual confirmation boundary reported by the native plugin.
    pub boundary: DeliveryConfirmation,
    /// One application delivery attempt.
    pub delivery_id: Uuid,
    /// The owning actor incarnation.
    #[serde_as(as = "DisplayFromStr")]
    pub app_instance: NonZeroU64,
    /// Sink connection generation.
    pub session: SessionGeneration,
    /// Compiled route generation.
    pub route: RouteGeneration,
    /// Per-sink repair generation.
    pub repair: RepairGeneration,
    /// Exact source observation.
    #[serde_as(as = "DisplayFromStr")]
    pub observation: NonZeroU64,
    /// Committed store version.
    #[serde_as(as = "DisplayFromStr")]
    pub version: NonZeroU64,
    /// Revision of value, quality and freshness.
    #[serde_as(as = "DisplayFromStr")]
    pub semantic: u64,
    /// Physical sample coordinate, separate from delivery deduplication.
    pub sample_key: String,
    /// Complete original observation including source clocks and generations.
    pub sample: PointSample,
    /// Actual encoding outcome.
    pub output: Output,
    /// A private receipt never certifies customer processing.
    pub customer: Customer,
}

/// Exact delivery original or subsequent independent result, never an inferred success.
pub enum Proof {
    /// Includes explicit native conflicts and capture gaps.
    Producer(Box<Receipt>),
    /// Includes authorized unsuccessful attempts.
    Reader(Box<Inspection>),
}

fn malformed() -> NGError {
    EngineeringError::Integrity("invalid retained delivery evidence").into()
}

impl Message {
    fn valid(&self, boundary: DeliveryConfirmation) -> bool {
        if self.topic.is_empty()
            || self.topic.len() > 4096
            || self.topic.contains('\0')
            || !self.field.starts_with('/')
            || self.mapped_sha256.is_some() != (self.format == Format::Mapped)
        {
            return false;
        }
        let confirmed = boundary == DeliveryConfirmation::BrokerAcknowledged;
        let broker = confirmed && self.message_index == 0 && self.format != Format::Gateway;
        match (self.transport, &self.position) {
            (
                Transport::Kafka,
                Position::Kafka {
                    partition, offset, ..
                },
            ) => {
                broker
                    && self.topic.len() <= 249
                    && *partition >= 0
                    && offset.is_none_or(|n| n >= 0)
            }
            (
                Transport::Pulsar,
                Position::Pulsar {
                    physical_topic,
                    message_id,
                    ..
                },
            ) => {
                broker
                    && !physical_topic.is_empty()
                    && physical_topic.len() <= 4096
                    && !physical_topic.contains('\0')
                    && message_id.is_none_or(|id| {
                        id.partition.is_none_or(|p| p >= -1) && id.batch.is_none_or(|n| n >= -1)
                    })
            }
            (Transport::ThingsBoard, Position::Mqtt { qos, packet_id }) => {
                self.format == Format::Gateway
                    && match qos {
                        0 => {
                            boundary == DeliveryConfirmation::TransportFlushed
                                && packet_id.is_none()
                        }
                        1 | 2 => confirmed && packet_id.is_some_and(|id| id > 0),
                        _ => false,
                    }
            }
            _ => false,
        }
    }

    fn locator(&self, sample: &PointSample) -> Option<Locator> {
        match &self.position {
            Position::Kafka {
                partition, offset, ..
            } => Some(Locator::Kafka {
                topic: self.topic.clone(),
                partition: *partition,
                offset: (*offset)?,
            }),
            Position::Pulsar {
                message_id,
                physical_topic,
                ..
            } => {
                let id = (*message_id)?;
                Some(Locator::Pulsar {
                    topic: physical_topic.clone(),
                    ledger: id.ledger,
                    entry: id.entry,
                    partition: id.partition,
                    batch: id.batch,
                })
            }
            Position::Mqtt { .. } if self.topic == "v1/gateway/telemetry" => {
                Some(Locator::ThingsBoard {
                    key: sample.point_key.to_string(),
                    ts: sample.data_time()?.time.timestamp_millis(),
                })
            }
            Position::Mqtt { .. } => None,
        }
    }
}

impl Receipt {
    /// Derive only the recorded native coordinate, never a current or guessed location.
    pub fn locator(&self, sink: Sink) -> Option<Locator> {
        let target = match &self.output {
            Output::LocalNode { namespace, node } => Locator::Opcua {
                namespace: namespace.clone(),
                node: node.clone(),
            },
            Output::EncodedSample(message) | Output::CanonicalOnlyMappingUnverified(message) => {
                message.locator(&self.sample)?
            }
            Output::Conflict(_) | Output::Unverified { .. } | Output::Filtered => return None,
        };
        target.valid_for(sink).then_some(target)
    }

    /// Validate the host-generation tuple and transport-dependent output shape
    /// before either storing an original or deriving a readback challenge.
    pub fn validate(&self) -> NGResult<()> {
        let mut parts = self.sample_key.split('/');
        let activation = parts
            .next()
            .and_then(|v| v.parse::<NonZeroU64>().ok())
            .ok_or_else(malformed)?;
        let slot = parts
            .next()
            .and_then(|v| v.parse::<u32>().ok())
            .ok_or_else(malformed)?;
        let generation = parts
            .next()
            .and_then(|v| v.parse::<std::num::NonZeroU32>().ok())
            .ok_or_else(malformed)?;
        if self.delivery_id.is_nil()
            || self.sample.point_id <= 0
            || self.sample_key
                != format!(
                    "{activation}/{slot}/{generation}/{}/{}",
                    self.version, self.observation
                )
        {
            return Err(malformed());
        }
        let valid = match &self.output {
            Output::Filtered => self.boundary == DeliveryConfirmation::NotApplicable,
            Output::LocalNode { .. } => {
                self.boundary == DeliveryConfirmation::AppliedLocally
                    && self.locator(Sink::Opcua).is_some()
            }
            Output::Unverified {
                reason: Gap::NoNodeApplication,
            } => self.boundary == DeliveryConfirmation::AppliedLocally,
            Output::Unverified { .. } => self.boundary != DeliveryConfirmation::NotApplicable,
            Output::Conflict(message) => message.valid(self.boundary),
            Output::EncodedSample(message) => {
                message.valid(self.boundary) && message.format != Format::Mapped
            }
            Output::CanonicalOnlyMappingUnverified(message) => {
                message.valid(self.boundary) && message.format == Format::Mapped
            }
        };
        if !valid {
            return Err(malformed());
        }
        Ok(())
    }
}

impl Destination {
    /// A producer uses its five-part retained sample key. Each later inspection
    /// has a distinct UUID. Both must agree with the serialized original and path.
    pub fn proof(&self, run_id: RunId, point_id: i32, key: &str) -> NGResult<Proof> {
        if self.observed_ms <= 0 || self.app_id <= 0 || self.field.is_empty() {
            return Err(malformed());
        }
        if self.sample_key.contains('/') {
            let receipt: Box<Receipt> =
                serde_json::from_str(self.original.get()).map_err(|_| malformed())?;
            receipt.validate()?;
            if receipt.sample.point_id != point_id
                || receipt.sample.point_key.as_ref() != key
                || receipt.output.kind() != self.kind
                || receipt.output.field() != self.field
                || receipt.sample_key != self.sample_key
            {
                return Err(malformed());
            }
            Ok(Proof::Producer(receipt))
        } else {
            let inspection: Box<Inspection> =
                serde_json::from_str(self.original.get()).map_err(|_| malformed())?;
            let target = inspection.target;
            if target.delivery_id.is_nil()
                || target.run_id != run_id
                || target.point_id != point_id
                || target.app_id != self.app_id
                || self.sample_key != target.check_id.to_string()
                || EvidenceKind::from(inspection.finding) != self.kind
                || inspection.finished_ms != self.observed_ms
            {
                return Err(malformed());
            }
            Ok(Proof::Reader(inspection))
        }
    }
}
