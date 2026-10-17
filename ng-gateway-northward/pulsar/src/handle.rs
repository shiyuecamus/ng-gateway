//! Pulsar data-plane handle implementation.
//!
//! `PulsarHandle` is published by the SDK supervisor when the plugin attempt is Ready.
//! It MUST keep `submit_delivery()` CPU-only and non-blocking: all Pulsar I/O is offloaded
//! to the session publisher task via a bounded queue.

use super::config::{EventUplink, PulsarPluginConfig};
use async_trait::async_trait;
use ng_gateway_sdk::{
    delivery::{DeliveryCompletion, DeliveryConfirmation, DeliveryRequest, DeliveryTicket},
    error::{NorthwardError, NorthwardResult},
    northward::{
        payload::{build_context, encode_uplink_payload, UplinkEventKind},
        runtime_api::NorthwardRuntimeApi,
        supervised::NorthwardHandle,
        template::render_template_serde,
        NorthwardData,
    },
};
use pulsar::{producer, SerializeMessage};
use std::{collections::HashMap, sync::Arc};
use tokio::sync::mpsc;

/// Internal outbound message representation (produced on hot path).
#[derive(Debug, Clone)]
pub(crate) struct OutboundMessage {
    pub(crate) payload: Vec<u8>,
    pub(crate) partition_key: Option<String>,
    pub(crate) properties: HashMap<String, String>,
    pub(crate) event_time: Option<u64>,
}

impl SerializeMessage for OutboundMessage {
    fn serialize_message(input: Self) -> Result<producer::Message, pulsar::Error> {
        Ok(producer::Message {
            payload: input.payload,
            properties: input.properties,
            partition_key: input.partition_key,
            event_time: input.event_time,
            ..Default::default()
        })
    }
}

/// Internal outbound publish request (topic + message).
#[derive(Debug)]
pub(crate) struct OutboundPublish {
    pub(crate) topic: String,
    pub(crate) msg: OutboundMessage,
    pub(crate) completion: DeliveryCompletion,
    pub(crate) deadline: std::time::Instant,
}

/// Pulsar data-plane handle (hot path).
pub struct PulsarHandle {
    config: Arc<PulsarPluginConfig>,
    app_id: i32,
    app_name: Arc<str>,
    plugin_type: Arc<str>,
    runtime: Arc<dyn NorthwardRuntimeApi>,
    outbound_tx: mpsc::Sender<OutboundPublish>,
}

impl PulsarHandle {
    /// Create a new handle for a single supervision attempt.
    pub fn new(
        config: Arc<PulsarPluginConfig>,
        app_id: i32,
        app_name: String,
        runtime: Arc<dyn NorthwardRuntimeApi>,
        outbound_tx: mpsc::Sender<OutboundPublish>,
    ) -> Self {
        Self {
            config,
            app_id,
            app_name: Arc::from(app_name),
            plugin_type: Arc::<str>::from("pulsar"),
            runtime,
            outbound_tx,
        }
    }

    #[inline]
    fn select_uplink_mapping(
        &self,
        data: &NorthwardData,
    ) -> Option<(UplinkEventKind, &EventUplink)> {
        match data {
            NorthwardData::DeviceConnected(_) => Some((
                UplinkEventKind::DeviceConnected,
                &self.config.uplink.device_connected,
            )),
            NorthwardData::DeviceDisconnected(_) => Some((
                UplinkEventKind::DeviceDisconnected,
                &self.config.uplink.device_disconnected,
            )),
            NorthwardData::Telemetry(_) => {
                Some((UplinkEventKind::Telemetry, &self.config.uplink.telemetry))
            }
            NorthwardData::Attributes(_) => {
                Some((UplinkEventKind::Attributes, &self.config.uplink.attributes))
            }
            _ => None,
        }
    }
}

#[async_trait]
impl NorthwardHandle for PulsarHandle {
    async fn submit_delivery(&self, request: DeliveryRequest) -> NorthwardResult<DeliveryTicket> {
        request.validate_json_budget()?;
        let DeliveryRequest {
            delivery_id,
            data,
            deadline,
            max_payload_bytes,
        } = request;
        if std::time::Instant::now() >= deadline {
            return Err(NorthwardError::Timeout {
                timeout_ms: 0,
                operation: "delivery admission".into(),
            });
        }
        let (ticket, completion) = DeliveryTicket::pair(delivery_id);
        if !self.config.uplink.enabled {
            return Err(NorthwardError::ConfigurationError {
                message: "uplink is disabled".into(),
            });
        }
        let Some((event_kind, mapping)) = self.select_uplink_mapping(data.as_ref()) else {
            completion.complete(Ok(DeliveryConfirmation::NotApplicable));
            return Ok(ticket);
        };
        if !mapping.enabled {
            return Err(NorthwardError::ConfigurationError {
                message: "uplink mapping is disabled".into(),
            });
        }

        let Some(ctx) = build_context(
            self.app_id,
            &self.app_name,
            &self.plugin_type,
            event_kind,
            data.as_ref(),
            &self.runtime,
        ) else {
            completion.complete(Ok(DeliveryConfirmation::NotApplicable));
            return Ok(ticket);
        };

        let topic = render_template_serde(mapping.topic.as_str(), &ctx);
        let key_rendered = render_template_serde(mapping.key.as_str(), &ctx);
        if key_rendered.trim().is_empty() || topic.trim().is_empty() {
            return Err(NorthwardError::ConfigurationError {
                message: "Pulsar topic and stable stream key must be nonempty".into(),
            });
        }
        let key = Some(key_rendered);

        let payload = encode_uplink_payload(&mapping.payload, &ctx, data.as_ref(), &self.runtime)
            .map_err(|error| NorthwardError::SerializationError {
            reason: error.to_string(),
        })?;

        if payload.len() > max_payload_bytes {
            return Err(NorthwardError::SerializationError {
                reason: format!(
                    "encoded delivery {} bytes exceeds reserved budget {max_payload_bytes}",
                    payload.len()
                ),
            });
        }
        let ts = ctx.ts.timestamp_millis() as u64;
        let msg = OutboundMessage {
            payload,
            partition_key: key,
            properties: ctx.to_properties_map(),
            event_time: Some(ts),
        };

        let encoded_bytes = msg.properties.iter().fold(
            msg.payload
                .len()
                .saturating_add(topic.len())
                .saturating_add(msg.partition_key.as_ref().map_or(0, String::len)),
            |size, (key, value)| size.saturating_add(key.len()).saturating_add(value.len()),
        );
        if encoded_bytes > max_payload_bytes {
            return Err(NorthwardError::SerializationError {
                reason: "Pulsar message including properties exceeds reserved payload budget"
                    .into(),
            });
        }

        self.outbound_tx
            .try_send(OutboundPublish {
                topic,
                msg,
                completion,
                deadline,
            })
            .map_err(|error| match error {
                mpsc::error::TrySendError::Full(_) => NorthwardError::QueueFull,
                mpsc::error::TrySendError::Closed(_) => NorthwardError::NotConnected,
            })?;
        Ok(ticket)
    }
}
