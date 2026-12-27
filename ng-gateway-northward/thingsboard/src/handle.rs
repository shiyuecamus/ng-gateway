//! ThingsBoard admission and encoding, separated from native MQTT confirmation.

use super::{
    config::{MessageFormat, PublishLimits, ThingsBoardPluginConfig},
    payload,
    topics::{
        ATTRIBUTES, BASE_DEVICE_API_TOPIC, BASE_GATEWAY_API_TOPIC, CONNECT, DEVICE_RPC_RESPONSE,
        DISCONNECT, RPC, TELEMETRY,
    },
};
use crate::payload::{
    wire::{Connected, Disconnected, Reply},
    AttributesChunker, TelemetryChunker,
};
use bytes::Bytes;
use mpsc::{error::TrySendError, Sender};
use ng_gateway_sdk::{
    admission::{ByteBudget, ByteLease, DataLease},
    allocation::{BackingOwner, Shared},
    delivery::{
        output::{Format, Transport},
        DeliveryCompletion, DeliveryConfirmation, DeliveryRequest, DeliveryTicket,
    },
    delivery_view::{DeliveryView, SampleSliceView},
    error::{NorthwardError, NorthwardResult},
    northward::{supervised::NorthwardHandle, types::TargetType},
};

use std::{
    collections::VecDeque,
    fmt::{self, Arguments, Result as FmtResult, Write},
    sync::Arc,
    time::Instant,
};
use tokio::sync::{mpsc, OwnedSemaphorePermit, Semaphore, TryAcquireError};
use uuid::Uuid;

/// Encoded MQTT packet waiting for the session's sole publishing owner.
#[derive(Debug)]
pub(crate) struct MqttPublish {
    pub topic: String,
    pub payload: Bytes,
    pub retain: bool,
}

/// Count and validate the complete formatted topic before creating owned topic bytes.
struct TopicLength(usize);

impl Write for TopicLength {
    fn write_str(&mut self, value: &str) -> FmtResult {
        let length = self.0.checked_add(value.len()).ok_or(fmt::Error)?;
        if length > usize::from(u16::MAX) || value.contains(['\0', '+', '#']) {
            return Err(fmt::Error);
        }
        self.0 = length;
        Ok(())
    }
}

impl MqttPublish {
    /// Admit original topic backing and one native copy before allocating either representation.
    pub(crate) fn new(
        original: &ByteBudget,
        topic: Arguments<'_>,
        payload: Bytes,
        retain: bool,
    ) -> NorthwardResult<Self> {
        let mut length = TopicLength(0);
        length
            .write_fmt(topic)
            .map_err(|_| NorthwardError::SerializationError {
                reason: "invalid MQTT publish topic or topic exceeds 65535 bytes".into(),
            })?;
        if length.0 == 0 {
            return Err(NorthwardError::SerializationError {
                reason: "empty MQTT publish topic".into(),
            });
        }
        let receiving = Shared::try_new(original, || {
            DataLease::from(ByteLease::new(original.clone()))
        })
        .map_err(|error| NorthwardError::MemoryAdmission { kind: error.kind() })?;
        // The official tracked API copies the retained &str to its native String/Bytes topic.
        // Keep this separate copy reservation through every native payload alias, including retry.
        receiving
            .grow(length.0)
            .map_err(|error| NorthwardError::MemoryAdmission { kind: error.kind() })?;
        let topic = original
            .format(topic)
            .and_then(|topic| topic.transfer(&receiving))
            .map_err(|error| NorthwardError::MemoryAdmission { kind: error.kind() })?;
        if topic.len() != length.0 || !rumqttc::valid_topic(&topic) {
            return Err(NorthwardError::SerializationError {
                reason: "MQTT topic formatting changed after validation".into(),
            });
        }
        Ok(Self {
            topic,
            payload: Bytes::from_owner(BackingOwner::new(payload, receiving)),
            retain,
        })
    }
}

/// Encoded packets consume the original host wire bound as each chunk is produced.
struct EncodedDelivery {
    /// Only accepted bounded packets enter this finite collection.
    messages: VecDeque<MqttPublish>,
    /// Remaining aggregate wire bytes, including duplicated topic names.
    remaining: usize,
}

impl EncodedDelivery {
    /// Begin one host attempt without allocating packet data or assuming successful encoding.
    fn new(limit: usize) -> Self {
        Self {
            messages: VecDeque::new(),
            remaining: limit,
        }
    }

    /// Reject the first overflowing chunk before admitting any later chunk or native work.
    fn push(&mut self, message: MqttPublish) -> NorthwardResult<()> {
        let bytes = message
            .payload
            .len()
            .checked_add(message.topic.len())
            .ok_or(NorthwardError::UnsentPayloadTooLarge)?;
        let remaining = self
            .remaining
            .checked_sub(bytes)
            .ok_or(NorthwardError::UnsentPayloadTooLarge)?;
        self.messages.push_back(message);
        self.remaining = remaining;
        Ok(())
    }
}

/// Actual native publishing class; only RPC replies use the reserved lane.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum DeliveryLane {
    /// Telemetry, attributes and lifecycle messages.
    Data,
    /// Replies to already received platform requests.
    Reply,
}

impl DeliveryLane {
    /// Stable index into the two attempt-local queues and native notice counters.
    pub(crate) const fn index(self) -> usize {
        match self {
            Self::Data => 0,
            Self::Reply => 1,
        }
    }
}

/// All MQTT packets whose acknowledgements complete one host attempt.
#[derive(Debug)]
pub(crate) struct OutboundDelivery {
    pub delivery_id: Uuid,
    pub messages: VecDeque<MqttPublish>,
    pub deadline: Instant,
    pub completion: DeliveryCompletion,
    /// Logical class binds both admission and native notice capacity.
    pub lane: DeliveryLane,
    /// Retained until pending confirmation and every native payload alias retire.
    pub slot: Arc<OwnedSemaphorePermit>,
}

/// ThingsBoard encoder and bounded admission handle for one MQTT session.
pub struct ThingsBoardHandle {
    pub(crate) config: Arc<ThingsBoardPluginConfig>,
    /// Original host byte domain, never a numerically equivalent plugin-local replacement.
    pub(crate) allocation_budget: ByteBudget,
    outbound: Sender<OutboundDelivery>,
    /// Ordinary work cannot reserve reply capacity.
    data_slots: Arc<Semaphore>,
    /// Independent reply admission survives a full telemetry lane.
    reply_slots: Arc<Semaphore>,
}

impl ThingsBoardHandle {
    /// Create an attempt-scoped handle; only the session sends MQTT publishes.
    pub(crate) fn new(
        config: Arc<ThingsBoardPluginConfig>,
        allocation_budget: ByteBudget,
        outbound: Sender<OutboundDelivery>,
    ) -> NorthwardResult<Self> {
        config.communication.validate()?;
        let limits = PublishLimits::try_from(&config.communication)?;
        if outbound.max_capacity() != limits.host_queue {
            return Err(NorthwardError::ConfigurationError {
                message:
                    "ThingsBoard mailbox capacity differs from configured data plus reply slots"
                        .into(),
            });
        }
        Ok(Self {
            data_slots: Arc::new(Semaphore::new(config.communication.outbound_queue_capacity)),
            reply_slots: Arc::new(Semaphore::new(config.communication.reply_queue_capacity)),
            config,
            allocation_budget,
            outbound,
        })
    }

    /// Reserve a real lifetime slot before encoding; a closed attempt cannot admit new work.
    pub(crate) fn reserve_slot(
        &self,
        lane: DeliveryLane,
    ) -> NorthwardResult<Arc<OwnedSemaphorePermit>> {
        if self.outbound.is_closed() {
            return Err(NorthwardError::NotConnected);
        }
        let slots = match lane {
            DeliveryLane::Data => &self.data_slots,
            DeliveryLane::Reply => &self.reply_slots,
        };
        Arc::clone(slots)
            .try_acquire_owned()
            .map(Arc::new)
            .map_err(|error| match error {
                TryAcquireError::Closed => NorthwardError::NotConnected,
                TryAcquireError::NoPermits => NorthwardError::QueueFull,
            })
    }

    /// Close both logical admission lanes without releasing any existing native owner.
    pub(crate) fn close_admission(&self) {
        self.data_slots.close();
        self.reply_slots.close();
    }

    fn telemetry(
        &self,
        device: &str,
        samples: SampleSliceView<'_>,
        max_total_bytes: usize,
    ) -> NorthwardResult<VecDeque<MqttPublish>> {
        let mut messages = EncodedDelivery::new(max_total_bytes);
        let mut chunker = TelemetryChunker::new(
            &self.allocation_budget,
            device,
            self.config
                .communication
                .max_payload_bytes
                .min(max_total_bytes),
        )?;
        for sample in samples.iter() {
            let Some(data_time) = sample.data_time() else {
                continue;
            };
            if let Some(bytes) =
                chunker.push(sample.point_key, &sample, data_time.time.timestamp_millis())?
            {
                messages.push(MqttPublish::new(
                    &self.allocation_budget,
                    format_args!("{BASE_GATEWAY_API_TOPIC}{TELEMETRY}"),
                    bytes,
                    self.config.communication.retain_messages,
                )?)?;
            }
        }
        if let Some(bytes) = chunker.finish()? {
            messages.push(MqttPublish::new(
                &self.allocation_budget,
                format_args!("{BASE_GATEWAY_API_TOPIC}{TELEMETRY}"),
                bytes,
                self.config.communication.retain_messages,
            )?)?;
        }
        Ok(messages.messages)
    }

    fn attributes(
        &self,
        device: &str,
        samples: SampleSliceView<'_>,
        max_total_bytes: usize,
    ) -> NorthwardResult<VecDeque<MqttPublish>> {
        let mut messages = EncodedDelivery::new(max_total_bytes);
        let mut chunker = AttributesChunker::new(
            &self.allocation_budget,
            device,
            self.config
                .communication
                .max_payload_bytes
                .min(max_total_bytes),
        )?;
        for sample in samples.iter() {
            if let Some(bytes) = chunker.push(sample.point_key, &sample)? {
                messages.push(MqttPublish::new(
                    &self.allocation_budget,
                    format_args!("{BASE_GATEWAY_API_TOPIC}{ATTRIBUTES}"),
                    bytes,
                    self.config.communication.retain_messages,
                )?)?;
            }
        }
        if let Some(bytes) = chunker.finish()? {
            messages.push(MqttPublish::new(
                &self.allocation_budget,
                format_args!("{BASE_GATEWAY_API_TOPIC}{ATTRIBUTES}"),
                bytes,
                self.config.communication.retain_messages,
            )?)?;
        }
        Ok(messages.messages)
    }
}

#[async_trait::async_trait]
impl NorthwardHandle for ThingsBoardHandle {
    async fn submit_delivery(&self, request: DeliveryRequest) -> NorthwardResult<DeliveryTicket> {
        if Instant::now() >= request.deadline {
            return Err(NorthwardError::Timeout {
                timeout_ms: 0,
                operation: "ThingsBoard delivery admission".into(),
            });
        }
        if !matches!(
            self.config.communication.message_format,
            MessageFormat::Json
        ) {
            return Err(NorthwardError::ConfigurationError {
                message: "ThingsBoard delivery requires implemented JSON encoding".into(),
            });
        }
        let (ticket, completion) =
            DeliveryTicket::pair(request.delivery_id, request.data.observer().cloned());
        let view = request.data.view();
        let lane = match view {
            DeliveryView::RpcResponse(_) => DeliveryLane::Reply,
            DeliveryView::WritePointResponse(_) | DeliveryView::Alarm(_) => {
                completion.complete(Ok(DeliveryConfirmation::NotApplicable));
                return Ok(ticket);
            }
            _ => DeliveryLane::Data,
        };
        let slot = self.reserve_slot(lane)?;
        let retain = self.config.communication.retain_messages;
        let messages = match view {
            DeliveryView::Telemetry(data) => {
                self.telemetry(data.device_name, data.values, request.max_payload_bytes)?
            }
            DeliveryView::Attributes(data) => {
                if !data.shared_attributes.is_empty() || !data.server_attributes.is_empty() {
                    return Err(NorthwardError::ConfigurationError {
                        message: "ThingsBoard Gateway attributes support client scope only".into(),
                    });
                }
                self.attributes(
                    data.device_name,
                    data.client_attributes,
                    request.max_payload_bytes,
                )?
            }
            DeliveryView::DeviceConnected(data) => VecDeque::from([MqttPublish::new(
                &self.allocation_budget,
                format_args!("{BASE_GATEWAY_API_TOPIC}{CONNECT}"),
                payload::encode(
                    &self.allocation_budget,
                    self.config
                        .communication
                        .max_payload_bytes
                        .min(request.max_payload_bytes),
                    &Connected {
                        device: data.device_name,
                        device_type: data.device_type,
                    },
                )?,
                retain,
            )?]),
            DeliveryView::DeviceDisconnected(data) => VecDeque::from([MqttPublish::new(
                &self.allocation_budget,
                format_args!("{BASE_GATEWAY_API_TOPIC}{DISCONNECT}"),
                payload::encode(
                    &self.allocation_budget,
                    self.config
                        .communication
                        .max_payload_bytes
                        .min(request.max_payload_bytes),
                    &Disconnected {
                        device: data.device_name,
                    },
                )?,
                retain,
            )?]),
            DeliveryView::RpcResponse(response) => {
                let body = match response.target_type {
                    TargetType::SubDevice => {
                        let name = response.device_name.as_deref().ok_or_else(|| {
                            NorthwardError::SerializationError {
                                reason: "sub-device RPC response requires device_name".into(),
                            }
                        })?;
                        let id = response.request_id.parse::<i64>().map_err(|error| {
                            NorthwardError::SerializationError {
                                reason: error.to_string(),
                            }
                        })?;
                        Reply::SubDevice {
                            device: name,
                            id,
                            response,
                        }
                    }
                    TargetType::Gateway => Reply::Gateway(response),
                };
                let encoded = payload::encode(
                    &self.allocation_budget,
                    self.config
                        .communication
                        .max_payload_bytes
                        .min(request.max_payload_bytes),
                    &body,
                )?;
                let message = match response.target_type {
                    TargetType::SubDevice => MqttPublish::new(
                        &self.allocation_budget,
                        format_args!("{BASE_GATEWAY_API_TOPIC}{RPC}"),
                        encoded,
                        false,
                    )?,
                    TargetType::Gateway => MqttPublish::new(
                        &self.allocation_budget,
                        format_args!(
                            "{BASE_DEVICE_API_TOPIC}{DEVICE_RPC_RESPONSE}{}",
                            response.request_id
                        ),
                        encoded,
                        false,
                    )?,
                };
                VecDeque::from([message])
            }
            DeliveryView::WritePointResponse(_) | DeliveryView::Alarm(_) => {
                completion.complete(Ok(DeliveryConfirmation::NotApplicable));
                return Ok(ticket);
            }
        };
        if messages.is_empty() {
            return Err(NorthwardError::SerializationError {
                reason: "empty ThingsBoard state delivery".into(),
            });
        }
        if messages.iter().any(|message| {
            message.topic.is_empty()
                || message.topic.len() > usize::from(u16::MAX)
                || message.topic.contains('\0')
                || !rumqttc::valid_topic(&message.topic)
        }) {
            return Err(NorthwardError::SerializationError {
                reason: "invalid MQTT publish topic".into(),
            });
        }
        let bytes = messages.iter().try_fold(0usize, |total, message| {
            total
                .checked_add(message.payload.len())
                .and_then(|n| n.checked_add(message.topic.len()))
        });
        if bytes.is_none_or(|bytes| bytes > request.max_payload_bytes) {
            return Err(NorthwardError::UnsentPayloadTooLarge);
        }
        if let Some(observer) = &completion.observer {
            for (index, packet) in messages.iter().enumerate() {
                observer.message(
                    Transport::ThingsBoard,
                    Format::Gateway,
                    index as u32,
                    &packet.topic,
                    None,
                    &packet.payload,
                );
            }
        }
        self.outbound
            .try_send(OutboundDelivery {
                delivery_id: request.delivery_id,
                messages,
                deadline: request.deadline,
                completion,
                lane,
                slot,
            })
            .map_err(|error| match error {
                TrySendError::Full(_) => NorthwardError::QueueFull,
                TrySendError::Closed(_) => NorthwardError::NotConnected,
            })?;
        Ok(ticket)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{CommunicationConfig, ConnectionConfig, PublishLimits};
    use ::chrono::Utc;
    use chrono::{DateTime, Duration};
    use ng_gateway_models::{
        sample::{Freshness, PointSample},
        value::NGValue,
    };
    use ng_gateway_sdk::admission::ByteBudget;
    use serde_json::Value;
    use std::{error::Error as StdError, io::ErrorKind as StdErrorKind, slice};

    /// Real ThingsBoard framing derives every group timestamp from its retained sample evidence.
    #[tokio::test]
    async fn telemetry_selects_source_receipt_and_freshness_clocks_without_retimestamping(
    ) -> Result<(), Box<dyn StdError>> {
        let config = Arc::new(ThingsBoardPluginConfig {
            connection: ConnectionConfig::None {
                host: "127.0.0.1".into(),
                port: 1883,
                client_id: None,
            },
            communication: CommunicationConfig::default(),
        });
        let (outbound, _receiver) =
            mpsc::channel(PublishLimits::try_from(&config.communication)?.host_queue);
        let handle = ThingsBoardHandle::new(config, ByteBudget::try_new(1024 * 1024)?, outbound)?;
        let received = DateTime::UNIX_EPOCH + Duration::days(20_000);
        let source = received - Duration::seconds(10);
        let supplied =
            PointSample::observed(1, Arc::from("supplied"), NGValue::Int32(51), received)
                .with_source_time(Some(source));
        let polled = PointSample::observed(2, Arc::from("polled"), NGValue::Int32(51), received);
        let mut stale = polled.with_freshness(Freshness::Stale, received + Duration::seconds(30));
        stale.point_id = 3;
        stale.point_key = Arc::from("stale");
        let initial = PointSample::uninitialized(4, Arc::from("initial"), received);
        let messages = handle.telemetry(
            "device",
            SampleSliceView::Slice(&[supplied, polled, stale, initial]),
            8192,
        )?;
        let bytes = &messages.front().ok_or("missing telemetry")?.payload;
        let json: Value = serde_json::from_slice(bytes)?;
        let entries = json["device"]
            .as_array()
            .ok_or("missing telemetry groups")?;
        assert_eq!(entries.len(), 3);
        for (entry, expected, key, role) in [
            (&entries[0], source, "supplied", "source"),
            (&entries[1], received, "polled", "gatewayReceived"),
            (
                &entries[2],
                received + Duration::seconds(30),
                "stale",
                "gatewayStateChanged",
            ),
        ] {
            assert_eq!(entry["ts"], expected.timestamp_millis());
            assert_eq!(entry["values"][key]["dataTime"]["origin"], role);
            assert_eq!(
                entry["values"][key]["receivedTime"],
                serde_json::to_value(received)?
            );
        }
        assert_eq!(
            handle
                .telemetry(
                    "device",
                    SampleSliceView::Slice(&[PointSample::uninitialized(
                        4,
                        Arc::from("initial"),
                        received
                    )]),
                    8192,
                )?
                .len(),
            0
        );
        Ok(())
    }

    /// Reject duplicated framing at the first aggregate overflow while preserving existing data.
    #[tokio::test]
    async fn telemetry_aggregate_limit_stops_the_next_chunk_and_releases_rejected_backing(
    ) -> Result<(), Box<dyn StdError>> {
        let original = ByteBudget::try_new(1024 * 1024)?;
        let baseline = original.used_bytes();
        let sample = PointSample::observed(
            1,
            Arc::from("bounded"),
            NGValue::String(Arc::from("x".repeat(128))),
            Utc::now(),
        );
        let packet_limit = serde_json::to_vec(&sample)?.len() + 100;
        let config = Arc::new(ThingsBoardPluginConfig {
            connection: ConnectionConfig::None {
                host: "127.0.0.1".into(),
                port: 1883,
                client_id: None,
            },
            communication: CommunicationConfig {
                max_payload_bytes: packet_limit,
                ..CommunicationConfig::default()
            },
        });
        let (outbound, _receiver) =
            mpsc::channel(PublishLimits::try_from(&config.communication)?.host_queue);
        let handle = ThingsBoardHandle::new(config, original.clone(), outbound)?;
        let accepted = handle.telemetry(
            "meter",
            SampleSliceView::Slice(slice::from_ref(&sample)),
            8192,
        )?;
        let aggregate = accepted
            .iter()
            .map(|message| message.payload.len() + message.topic.len())
            .sum();
        let held = original.used_bytes();
        assert!(matches!(
            handle.telemetry(
                "meter",
                SampleSliceView::Slice(&[sample.clone(), sample]),
                aggregate
            ),
            Err(NorthwardError::UnsentPayloadTooLarge)
        ));
        assert_eq!(
            original.used_bytes(),
            held,
            "rejected batch cannot retain backing or retire earlier accepted data"
        );
        assert_eq!(accepted.len(), 1);
        drop(accepted);
        assert_eq!(original.used_bytes(), baseline);
        Ok(())
    }

    /// Topic validation precedes allocation and the same original reservation survives all native aliases.
    #[test]
    fn publish_topic_reservation_rejects_invalid_input_and_follows_last_native_alias(
    ) -> Result<(), Box<dyn StdError>> {
        let original = ByteBudget::try_new(4096)?;
        let baseline = original.used_bytes();
        let oversized = "x".repeat(usize::from(u16::MAX) + 1);
        let pressure = original
            .reserve(original.limit() - baseline)
            .ok_or("topic pressure")?;
        for bad in ["", "bad/+", "bad/#", "bad\0topic", oversized.as_str()] {
            assert!(matches!(
                MqttPublish::new(&original, format_args!("{bad}"), Bytes::new(), false),
                Err(NorthwardError::SerializationError { .. })
            ));
        }
        assert!(matches!(
            MqttPublish::new(
                &original,
                format_args!("{BASE_GATEWAY_API_TOPIC}{TELEMETRY}"),
                Bytes::from_static(b"native"),
                false
            ),
            Err(NorthwardError::MemoryAdmission {
                kind: StdErrorKind::OutOfMemory
            })
        ));
        drop(pressure);
        assert_eq!(original.used_bytes(), baseline);
        let message = MqttPublish::new(
            &original,
            format_args!("{BASE_DEVICE_API_TOPIC}{DEVICE_RPC_RESPONSE}{}", 77),
            Bytes::from_static(b"native"),
            false,
        )?;
        assert_eq!(message.topic, "v1/devices/me/rpc/response/77");
        let held = original.used_bytes();
        assert!(
            held >= baseline + message.topic.len() * 2,
            "original topic and native-copy capacity are both reserved"
        );
        let alias = message.payload.slice(1..4);
        let clone = message.payload.clone();
        drop(message);
        drop(clone);
        assert_eq!(
            original.used_bytes(),
            held,
            "native alias still owns the topic-copy reservation"
        );
        assert_eq!(&alias[..], b"ati");
        drop(alias);
        assert_eq!(original.used_bytes(), baseline);
        Ok(())
    }
}
