//! Match actual serialized fields by typed source identity and position. The presence
//! of a canonical sample next to a user mapping never proves that mapping's output.

use crate::northward::canonical_batch::CanonicalPointEntry;
use ng_gateway_domain::{
    domain::commissioning::verification::record::{
        ContentDigest, Gap, Message as EncodedMessage, MessageId, Output as ConfirmedOutput,
        Position,
    },
    error::{engineering::EngineeringError, NGError, NGResult},
    json_bound::value_bound_from_slice,
};
use ng_gateway_models::key::SnapshotScope;
use ng_gateway_runtime::admission::ByteLease;
use ng_gateway_sdk::delivery::{
    output::{Format, Originals, Output, Transport},
    DeliveryConfirmation,
};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, HashMap};

struct Message {
    transport: Transport,
    format: Format,
    topic: String,
    key: Option<String>,
    digest: ContentDigest,
    mapped: Option<ContentDigest>,
}

struct Located {
    packet: u32,
    path: String,
    sample: Value,
    timestamp: Option<i64>,
    device: Option<String>,
    key: Option<String>,
}

#[derive(Default)]
pub(super) struct Index {
    gap: bool,
    fields: HashMap<i32, Located>,
    messages: HashMap<u32, Message>,
    addresses: HashMap<i32, (String, String)>,
    kafka: Option<(i32, Option<i64>)>,
    pulsar: Option<MessageId>,
    physical: Option<String>,
    mqtt: HashMap<u32, (u8, Option<u16>)>,
    properties: Option<(i64, BTreeMap<String, String>)>,
}

fn invalid() -> NGError {
    EngineeringError::Integrity("ambiguous or malformed delivery evidence").into()
}

fn escape(segment: &str) -> String {
    segment.replace('~', "~0").replace('/', "~1")
}

impl Index {
    pub(super) fn new(originals: &Originals, credit: &mut ByteLease) -> NGResult<Self> {
        let mut index = Self {
            gap: originals.gap,
            ..Self::default()
        };
        for frame in originals.frames.iter() {
            let bound = value_bound_from_slice(frame, 0)?;
            if !credit.grow(
                bound
                    .peak
                    .saturating_add(frame.len().saturating_mul(3))
                    .saturating_add(512),
            ) {
                return Err(EngineeringError::Capacity("message evidence decoding").into());
            }
            match serde_json::from_slice::<Output<'_>>(frame)? {
                Output::AddressSpace {
                    point_id,
                    namespace,
                    node,
                } => {
                    if point_id <= 0
                        || namespace.is_empty()
                        || namespace.len() > 4096
                        || node.is_empty()
                        || node.len() > 4096
                        || index
                            .addresses
                            .insert(point_id, (namespace.into_owned(), node.into_owned()))
                            .is_some()
                    {
                        return Err(invalid());
                    }
                }
                Output::Kafka { partition, offset } => {
                    if partition < 0
                        || offset.is_some_and(|n| n < 0)
                        || index.kafka.replace((partition, offset)).is_some()
                    {
                        return Err(invalid());
                    }
                }
                Output::Pulsar {
                    ledger,
                    entry,
                    partition,
                    batch,
                } => {
                    if partition.is_some_and(|p| p < -1)
                        || batch.is_some_and(|b| b < -1)
                        || index
                            .pulsar
                            .replace(MessageId {
                                ledger,
                                entry,
                                partition,
                                batch,
                            })
                            .is_some()
                    {
                        return Err(invalid());
                    }
                }
                Output::PulsarTopic { topic } => {
                    if topic.is_empty()
                        || topic.len() > 4096
                        || index.physical.replace(topic.into_owned()).is_some()
                    {
                        return Err(invalid());
                    }
                }
                Output::Mqtt {
                    index: seq,
                    packet_id,
                    qos,
                } => {
                    if qos > 2
                        || (qos == 0) != packet_id.is_none()
                        || packet_id == Some(0)
                        || index.mqtt.insert(seq, (qos, packet_id)).is_some()
                    {
                        return Err(invalid());
                    }
                }
                Output::Properties {
                    event_ms,
                    properties,
                } => {
                    if properties.len() > 64
                        || index
                            .properties
                            .replace((event_ms, properties.into_owned().into_iter().collect()))
                            .is_some()
                    {
                        return Err(invalid());
                    }
                }
                Output::Message {
                    transport,
                    format,
                    index: seq,
                    topic,
                    key,
                    payload,
                } => {
                    if topic.is_empty()
                        || topic.len() > 4096
                        || key.as_ref().is_some_and(|v| v.len() > 4096)
                        || index.messages.contains_key(&seq)
                    {
                        return Err(invalid());
                    }
                    let mut data: Value = serde_json::from_str(payload.get())?;
                    let mapped = if format == Format::Mapped {
                        Some(ContentDigest::from(<[u8; 32]>::from(Sha256::digest(
                            serde_json::to_vec(data.get("mapped").ok_or_else(invalid)?)?,
                        ))))
                    } else {
                        None
                    };
                    index.map(seq, format, &mut data)?;
                    index.messages.insert(
                        seq,
                        Message {
                            transport,
                            format,
                            topic: topic.into_owned(),
                            key: key.map(|s| s.into_owned()),
                            digest: <[u8; 32]>::from(Sha256::digest(payload.get().as_bytes()))
                                .into(),
                            mapped,
                        },
                    );
                }
            }
        }
        Ok(index)
    }

    fn add(&mut self, location: Located) -> NGResult<()> {
        let point = location
            .sample
            .get("pointId")
            .and_then(Value::as_i64)
            .and_then(|v| i32::try_from(v).ok())
            .filter(|&v| v > 0)
            .ok_or_else(invalid)?;
        if self.fields.len() >= 16384 || self.fields.insert(point, location).is_some() {
            return Err(invalid());
        }
        Ok(())
    }

    fn keyed(
        &mut self,
        packet: u32,
        path: &str,
        values: &mut Value,
        device: Option<&str>,
        timestamp: Option<i64>,
    ) -> NGResult<()> {
        for (key, sample) in values.as_object_mut().ok_or_else(invalid)? {
            if key.len() > 1024 {
                return Err(invalid());
            }
            self.add(Located {
                packet,
                path: format!("{path}/{}", escape(key)),
                timestamp,
                key: Some(key.clone()),
                device: device.map(str::to_owned),
                sample: sample.take(),
            })?;
        }
        Ok(())
    }

    fn array(&mut self, packet: u32, path: &str, values: &mut Value) -> NGResult<()> {
        for (pos, sample) in values
            .as_array_mut()
            .ok_or_else(invalid)?
            .iter_mut()
            .enumerate()
        {
            self.add(Located {
                packet,
                path: format!("{path}/{pos}"),
                key: None,
                device: None,
                timestamp: None,
                sample: sample.take(),
            })?;
        }
        Ok(())
    }

    fn map(&mut self, packet: u32, format: Format, data: &mut Value) -> NGResult<()> {
        match format {
            Format::Gateway => {
                for (device, body) in data.as_object_mut().ok_or_else(invalid)? {
                    if device.len() > 1024 {
                        return Err(invalid());
                    }
                    let path = format!("/{}", escape(device));
                    if let Some(items) = body.as_array_mut() {
                        for (position, row) in items.iter_mut().enumerate() {
                            let ts = row.get("ts").and_then(Value::as_i64).ok_or_else(invalid)?;
                            let values = row.get_mut("values").ok_or_else(invalid)?;
                            self.keyed(
                                packet,
                                &format!("{path}/{position}/values"),
                                values,
                                Some(device),
                                Some(ts),
                            )?;
                        }
                    } else {
                        self.keyed(packet, &path, body, Some(device), None)?;
                    }
                }
                Ok(())
            }
            Format::Rows => self.array(packet, "", data),
            Format::KeyValue => self.keyed(
                packet,
                "/values",
                data.get_mut("values").ok_or_else(invalid)?,
                None,
                None,
            ),
            Format::Envelope | Format::Mapped => {
                let (prefix, groups) = if format == Format::Mapped {
                    ("/samples", ["values", "client", "shared", "server"])
                } else {
                    (
                        "/payload/data",
                        [
                            "values",
                            "client_attributes",
                            "shared_attributes",
                            "server_attributes",
                        ],
                    )
                };
                let body = data.pointer_mut(prefix).ok_or_else(invalid)?;
                for field in groups {
                    if let Some(samples) = body.get_mut(field) {
                        self.array(packet, &format!("{prefix}/{field}"), samples)?;
                    }
                }
                Ok(())
            }
        }
    }

    fn coordinate(
        &self,
        message: &Message,
        index: u32,
        boundary: DeliveryConfirmation,
    ) -> NGResult<Position> {
        match message.transport {
            Transport::ThingsBoard => {
                let (qos, packet) = *self.mqtt.get(&index).ok_or_else(invalid)?;
                if message.format != Format::Gateway
                    || (qos == 0) != (boundary == DeliveryConfirmation::TransportFlushed)
                    || boundary == DeliveryConfirmation::AppliedLocally
                {
                    return Err(invalid());
                }
                Ok(Position::Mqtt {
                    qos,
                    packet_id: packet,
                })
            }
            Transport::Kafka | Transport::Pulsar => {
                if index != 0
                    || self.messages.len() != 1
                    || boundary != DeliveryConfirmation::BrokerAcknowledged
                {
                    return Err(invalid());
                }
                let (event_ms, headers) = self.properties.as_ref().ok_or_else(invalid)?;
                let properties_sha256 =
                    <[u8; 32]>::from(Sha256::digest(serde_json::to_vec(headers)?)).into();
                let event_ms = *event_ms;
                if message.transport == Transport::Kafka {
                    let (partition, offset) = self.kafka.ok_or_else(invalid)?;
                    Ok(Position::Kafka {
                        partition,
                        offset,
                        event_ms,
                        properties_sha256,
                    })
                } else {
                    Ok(Position::Pulsar {
                        physical_topic: self.physical.as_ref().ok_or_else(invalid)?.to_owned(),
                        message_id: self.pulsar,
                        event_ms,
                        properties_sha256,
                    })
                }
            }
        }
    }

    /// Keep an explicit gap when a selected sample was absent from the actual output.
    pub(super) fn resolve(
        &mut self,
        entry: &CanonicalPointEntry,
        boundary: DeliveryConfirmation,
    ) -> NGResult<ConfirmedOutput> {
        let point = entry.sample.point_id;
        if self.gap {
            return Ok(ConfirmedOutput::Unverified {
                reason: Gap::OutputCaptureIncomplete,
            });
        }
        if boundary == DeliveryConfirmation::AppliedLocally {
            let Some((namespace, node)) = self.addresses.remove(&point) else {
                return Ok(ConfirmedOutput::Unverified {
                    reason: Gap::NoNodeApplication,
                });
            };
            return Ok(ConfirmedOutput::LocalNode { namespace, node });
        }
        let Some(located) = self.fields.remove(&point) else {
            return Ok(ConfirmedOutput::Unverified {
                reason: Gap::SampleOmitted,
            });
        };
        let message = self.messages.get(&located.packet).ok_or_else(invalid)?;
        let position = self.coordinate(message, located.packet, boundary)?;
        let expected: Value = serde_json::from_slice(&serde_json::to_vec(&entry.sample)?)?;
        let key = entry.sample.point_key.as_ref();
        let group = if message.format == Format::Mapped {
            match entry.scope {
                SnapshotScope::Telemetry => "values",
                SnapshotScope::ClientAttribute => "client",
                SnapshotScope::SharedAttribute => "shared",
                SnapshotScope::ServerAttribute => "server",
            }
        } else {
            match entry.scope {
                SnapshotScope::Telemetry => "values",
                SnapshotScope::ClientAttribute => "client_attributes",
                SnapshotScope::SharedAttribute => "shared_attributes",
                SnapshotScope::ServerAttribute => "server_attributes",
            }
        };
        let verified = expected
            .as_object()
            .is_some_and(|object| object.iter().all(|(k, v)| located.sample.get(k) == Some(v)))
            && located.key.as_ref().is_none_or(|k| k == key)
            && located
                .device
                .as_ref()
                .is_none_or(|d| d == entry.device_name.as_ref())
            && match message.format {
                Format::Gateway if entry.scope == SnapshotScope::Telemetry => {
                    located.timestamp == entry.sample.data_time().map(|d| d.time.timestamp_millis())
                }
                Format::Gateway => {
                    entry.scope == SnapshotScope::ClientAttribute && located.timestamp.is_none()
                }
                Format::Envelope | Format::Mapped => located.path.rsplit('/').nth(1) == Some(group),
                Format::Rows => {
                    located.sample["ts_ms"].as_i64()
                        == entry.sample.data_time().map(|d| d.time.timestamp_millis())
                }
                Format::KeyValue => true,
            };
        let encoded = EncodedMessage {
            transport: message.transport,
            format: message.format,
            topic: message.topic.clone(),
            key_sha256: message
                .key
                .as_ref()
                .map(|key| <[u8; 32]>::from(Sha256::digest(key.as_bytes())).into()),
            payload_sha256: message.digest,
            mapped_sha256: message.mapped,
            position,
            message_index: located.packet,
            field: located.path,
            sample_sha256: <[u8; 32]>::from(Sha256::digest(serde_json::to_vec(&located.sample)?))
                .into(),
        };
        Ok(if !verified {
            ConfirmedOutput::Conflict(encoded)
        } else if message.mapped.is_some() {
            ConfirmedOutput::CanonicalOnlyMappingUnverified(encoded)
        } else {
            ConfirmedOutput::EncodedSample(encoded)
        })
    }
}
