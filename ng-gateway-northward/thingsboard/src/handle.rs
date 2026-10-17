//! ThingsBoard admission and encoding, separated from native MQTT confirmation.

use super::{
    config::{MessageFormat, ThingsBoardPluginConfig},
    payload,
    topics::Topics,
};
use bytes::Bytes;
use ng_gateway_sdk::{
    delivery::{DeliveryCompletion, DeliveryConfirmation, DeliveryRequest, DeliveryTicket},
    error::{NorthwardError, NorthwardResult},
    northward::{supervised::NorthwardHandle, types::TargetType, NorthwardData},
    sample::PointSample,
};
use rumqttc::{AsyncClient, QoS};
use serde_json::json;
use std::{collections::VecDeque, sync::Arc, time::Instant};
use tokio::sync::mpsc;
use uuid::Uuid;

/// Encoded MQTT packet waiting for the session's sole publishing owner.
#[derive(Debug)]
pub(crate) struct MqttPublish {
    pub topic: String,
    pub payload: Bytes,
    pub retain: bool,
}

impl MqttPublish {
    fn new(topic: String, payload: Vec<u8>, retain: bool) -> Self {
        Self {
            topic,
            payload: Bytes::from(payload),
            retain,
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
}

/// ThingsBoard encoder and bounded admission handle for one MQTT session.
pub struct ThingsBoardHandle {
    pub(crate) config: Arc<ThingsBoardPluginConfig>,
    pub(crate) client: AsyncClient,
    outbound: mpsc::Sender<OutboundDelivery>,
}

impl ThingsBoardHandle {
    /// Create an attempt-scoped handle; only the session sends MQTT publishes.
    pub(crate) fn new(
        config: Arc<ThingsBoardPluginConfig>,
        client: AsyncClient,
        outbound: mpsc::Sender<OutboundDelivery>,
    ) -> Self {
        Self {
            config,
            client,
            outbound,
        }
    }

    /// Borrow the client for subscription setup, never direct data publishing.
    pub fn client(&self) -> &AsyncClient {
        &self.client
    }

    fn telemetry(
        &self,
        device: &str,
        samples: &[PointSample],
    ) -> NorthwardResult<VecDeque<MqttPublish>> {
        let mut messages = VecDeque::new();
        let mut chunker = payload::TelemetryChunker::new(
            device,
            self.config.communication.max_payload_bytes.max(256),
        )?;
        for sample in samples {
            let Some(data_time) = sample.data_time() else {
                continue;
            };
            if let Some(bytes) =
                chunker.push(&sample.point_key, sample, data_time.time.timestamp_millis())?
            {
                messages.push_back(MqttPublish::new(
                    Topics::gateway_telemetry(),
                    bytes,
                    self.config.communication.retain_messages,
                ));
            }
        }
        if let Some(bytes) = chunker.finish() {
            messages.push_back(MqttPublish::new(
                Topics::gateway_telemetry(),
                bytes,
                self.config.communication.retain_messages,
            ));
        }
        Ok(messages)
    }

    fn attributes(
        &self,
        device: &str,
        samples: &[PointSample],
    ) -> NorthwardResult<VecDeque<MqttPublish>> {
        let mut messages = VecDeque::new();
        let mut chunker = payload::AttributesChunker::new(
            device,
            self.config.communication.max_payload_bytes.max(256),
        )?;
        for sample in samples {
            if let Some(bytes) = chunker.push(&sample.point_key, sample)? {
                messages.push_back(MqttPublish::new(
                    Topics::gateway_attributes(),
                    bytes,
                    self.config.communication.retain_messages,
                ));
            }
        }
        if let Some(bytes) = chunker.finish() {
            messages.push_back(MqttPublish::new(
                Topics::gateway_attributes(),
                bytes,
                self.config.communication.retain_messages,
            ));
        }
        Ok(messages)
    }
}

#[async_trait::async_trait]
impl NorthwardHandle for ThingsBoardHandle {
    async fn submit_delivery(&self, request: DeliveryRequest) -> NorthwardResult<DeliveryTicket> {
        request.validate_json_budget()?;
        if Instant::now() >= request.deadline {
            return Err(NorthwardError::Timeout {
                timeout_ms: 0,
                operation: "ThingsBoard delivery admission".into(),
            });
        }
        if self.config.communication.qos() == QoS::AtMostOnce {
            return Err(NorthwardError::ConfigurationError {
                message: "MQTT QoS 0 cannot confirm delivery".into(),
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
        let (ticket, completion) = DeliveryTicket::pair(request.delivery_id);
        let encode = |value: &serde_json::Value| {
            serde_json::to_vec(value).map_err(|error| NorthwardError::SerializationError {
                reason: error.to_string(),
            })
        };
        let retain = self.config.communication.retain_messages;
        let messages = match request.data.as_ref() {
            NorthwardData::Telemetry(data) => self.telemetry(&data.device_name, &data.values)?,
            NorthwardData::Attributes(data) => {
                if !data.shared_attributes.is_empty() || !data.server_attributes.is_empty() {
                    return Err(NorthwardError::ConfigurationError {
                        message: "ThingsBoard Gateway attributes support client scope only".into(),
                    });
                }
                self.attributes(&data.device_name, &data.client_attributes)?
            }
            NorthwardData::DeviceConnected(data) => VecDeque::from([MqttPublish::new(
                Topics::gateway_connect(),
                encode(&json!({"device":data.device_name,"type":data.device_type}))?,
                retain,
            )]),
            NorthwardData::DeviceDisconnected(data) => VecDeque::from([MqttPublish::new(
                Topics::gateway_disconnect(),
                encode(&json!({"device":data.device_name}))?,
                retain,
            )]),
            NorthwardData::RpcResponse(response) => {
                let (topic, body) = match response.target_type {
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
                        let result = if response.is_success() {
                            json!({"accepted":true,"operation":response.result})
                        } else {
                            json!({"accepted":false,"error":response.error})
                        };
                        (
                            Topics::gateway_rpc(),
                            json!({"device":name,"id":id,"data":result}),
                        )
                    }
                    TargetType::Gateway => {
                        let body = if response.is_success() {
                            response.result.clone().unwrap_or(json!({"success":true}))
                        } else {
                            json!({"success":false,"error":response.error})
                        };
                        (
                            Topics::device_rpc_response_topic(&response.request_id),
                            body,
                        )
                    }
                };
                VecDeque::from([MqttPublish::new(topic, encode(&body)?, false)])
            }
            NorthwardData::WritePointResponse(_) | NorthwardData::Alarm(_) => {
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
                || !rumqttc::mqttbytes::valid_topic(&message.topic)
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
            return Err(NorthwardError::SerializationError {
                reason: "encoded ThingsBoard delivery exceeds reserved payload budget".into(),
            });
        }
        self.outbound
            .try_send(OutboundDelivery {
                delivery_id: request.delivery_id,
                messages,
                deadline: request.deadline,
                completion,
            })
            .map_err(|error| match error {
                mpsc::error::TrySendError::Full(_) => NorthwardError::QueueFull,
                mpsc::error::TrySendError::Closed(_) => NorthwardError::NotConnected,
            })?;
        Ok(ticket)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{CommunicationConfig, ConnectionConfig};
    use chrono::{DateTime, Duration};
    use ng_gateway_sdk::{sample::Freshness, value::NGValue};
    use rumqttc::MqttOptions;

    /// Real ThingsBoard framing derives every group timestamp from its retained sample evidence.
    #[tokio::test]
    async fn telemetry_selects_source_receipt_and_freshness_clocks_without_retimestamping(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let config = Arc::new(ThingsBoardPluginConfig {
            connection: ConnectionConfig::None {
                host: "127.0.0.1".into(),
                port: 1883,
                client_id: None,
            },
            communication: CommunicationConfig::default(),
        });
        let (client, _events) =
            AsyncClient::new(MqttOptions::new("time-contract", "127.0.0.1", 1883), 1);
        let (outbound, _receiver) = mpsc::channel(1);
        let handle = ThingsBoardHandle::new(config, client, outbound);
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
        let messages = handle.telemetry("device", &[supplied, polled, stale, initial])?;
        let bytes = &messages.front().ok_or("missing telemetry")?.payload;
        let json: serde_json::Value = serde_json::from_slice(bytes)?;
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
                    &[PointSample::uninitialized(
                        4,
                        Arc::from("initial"),
                        received
                    )]
                )?
                .len(),
            0
        );
        Ok(())
    }
}
