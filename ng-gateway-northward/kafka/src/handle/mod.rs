//! Kafka data-plane handle implementation.
//!
//! `KafkaHandle` is published by the SDK supervisor when the plugin attempt is Ready.
//! It MUST keep `submit_delivery()` CPU-only and non-blocking: all Kafka I/O is offloaded
//! to the session publisher task via a bounded queue.

#[cfg(feature = "phase01-observation")]
mod mapping_observer;

use super::config::{EventUplink, KafkaPluginConfig};
use async_trait::async_trait;
#[cfg(feature = "phase01-observation")]
use ng_gateway_northward_codec::payload::UplinkPayloadConfig;
use ng_gateway_northward_codec::{
    mapping::control::MappingControl,
    payload::{build_context, encode_uplink_payload, PayloadBuffer, UplinkEventKind},
};
use ng_gateway_runtime::admission::{ByteBudget, ByteLease};
use ng_gateway_sdk::{
    cancellation::Cancellation,
    delivery::{DeliveryCompletion, DeliveryConfirmation, DeliveryRequest, DeliveryTicket},
    error::{NorthwardError, NorthwardResult},
    northward::{runtime_api::NorthwardRuntimeApi, supervised::NorthwardHandle, NorthwardData},
};
use std::{collections::HashMap, io, sync::Arc, time::Instant};
use tokio::sync::mpsc;

/// Internal outbound message representation (produced on hot path).
#[derive(Debug)]
pub(super) struct OutboundMessage {
    pub(super) topic: String,
    pub(super) payload: Vec<u8>,
    pub(super) key: String,
    pub(super) headers: HashMap<String, String>,
    pub(super) ts_ms: Option<i64>,
}

/// Internal outbound publish request (topic + message).
#[derive(Debug)]
pub(super) struct OutboundPublish {
    pub(super) message: OutboundMessage,
    pub(super) queued: ByteLease,
    pub(super) native: ByteLease,
    pub(super) completion: DeliveryCompletion,
    pub(super) deadline: Instant,
}

impl OutboundMessage {
    /// Reserve queued backing and overlapping native business data before publication.
    pub(super) fn admit(
        self,
        original: &ByteBudget,
        completion: DeliveryCompletion,
        deadline: Instant,
    ) -> NorthwardResult<OutboundPublish> {
        let mut queued = self
            .topic
            .capacity()
            .saturating_add(self.key.capacity())
            .saturating_add(self.payload.capacity());
        let mut business = self
            .topic
            .len()
            .saturating_add(self.key.len())
            .saturating_add(self.payload.len());
        for (name, value) in &self.headers {
            queued = queued
                .saturating_add(name.capacity())
                .saturating_add(value.capacity());
            business = business
                .saturating_add(name.len())
                .saturating_add(value.len());
        }
        // Cover the C record and both encoded and compressed batch bytes. The
        // record owns two NUL-terminated header fields. Each wire header has
        // two i32 varints (at most five bytes each).
        let record = business.saturating_add(self.headers.len().saturating_mul(2));
        let wire = business
            .saturating_add(self.headers.len().saturating_mul(10))
            .saturating_add(64);
        let native = record.saturating_add(wire.saturating_mul(2));
        let refused = || NorthwardError::MemoryAdmission {
            kind: io::ErrorKind::OutOfMemory,
        };
        let mut lease = original
            .reserve(queued.saturating_add(native))
            .ok_or_else(refused)?;
        let queued = lease.split(queued).ok_or_else(refused)?;
        Ok(OutboundPublish {
            message: self,
            queued,
            native: lease,
            completion,
            deadline,
        })
    }
}

/// Kafka data-plane handle (hot path).
pub struct KafkaHandle {
    config: Arc<KafkaPluginConfig>,
    app_id: i32,
    app_name: Arc<str>,
    plugin_type: Arc<str>,
    runtime: Arc<dyn NorthwardRuntimeApi>,
    outbound_tx: mpsc::Sender<OutboundPublish>,
    original: ByteBudget,
    /// Original attempt authority; no replacement token is minted.
    cancellation: Cancellation,
}

impl KafkaHandle {
    /// Create a new handle for a single supervision attempt.
    pub(super) fn new(
        config: Arc<KafkaPluginConfig>,
        app_id: i32,
        app_name: String,
        runtime: Arc<dyn NorthwardRuntimeApi>,
        outbound_tx: mpsc::Sender<OutboundPublish>,
        cancellation: Cancellation,
        original: ByteBudget,
    ) -> Self {
        Self {
            config,
            app_id,
            app_name: Arc::from(app_name),
            plugin_type: Arc::<str>::from("kafka"),
            runtime,
            outbound_tx,
            original,
            cancellation,
        }
    }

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
impl NorthwardHandle for KafkaHandle {
    async fn submit_delivery(&self, request: DeliveryRequest) -> NorthwardResult<DeliveryTicket> {
        if self.cancellation.is_cancelled() {
            return Err(NorthwardError::NotConnected);
        }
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
        let Some((event_kind, mapping)) = self
            .select_uplink_mapping(data.as_ref())
            .filter(|(_, mapping)| self.config.uplink.enabled && mapping.enabled)
        else {
            completion.complete(Ok(DeliveryConfirmation::NotApplicable));
            return Ok(ticket);
        };

        let permit = self
            .outbound_tx
            .try_reserve()
            .map_err(|error| match error {
                mpsc::error::TrySendError::Full(_) => NorthwardError::QueueFull,
                mpsc::error::TrySendError::Closed(_) => NorthwardError::NotConnected,
            })?;

        let Some(ctx) = build_context(
            self.app_id,
            &self.app_name,
            &self.plugin_type,
            event_kind,
            data.as_ref(),
            &self.runtime,
            MappingControl::for_delivery(deadline, self.cancellation.clone()),
        ) else {
            completion.complete(Ok(DeliveryConfirmation::NotApplicable));
            return Ok(ticket);
        };

        let topic = ctx
            .render_stream_routing(mapping.topic.as_str(), 249)
            .map_err(|error| match error {
                ng_gateway_northward_codec::template::RoutingError::Limit { .. } => {
                    NorthwardError::ConfigurationError {
                        message: "Kafka rendered topic exceeds 249 bytes".into(),
                    }
                }
                error => NorthwardError::from(error),
            })?;
        let key_rendered = ctx
            .render_stream_routing(
                mapping.key.as_str(),
                max_payload_bytes.saturating_sub(topic.len()),
            )
            .map_err(NorthwardError::from)?;
        if key_rendered.trim().is_empty()
            || topic.is_empty()
            || topic.len() > 249
            || matches!(topic.as_str(), "." | "..")
            || !topic
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'-'))
        {
            return Err(NorthwardError::ConfigurationError {
                message:
                    "Kafka rendered topic must be valid and the stable record key must be nonempty"
                        .into(),
            });
        }
        let routing_bytes = topic.len().saturating_add(key_rendered.len());
        let properties = ctx.message_properties(max_payload_bytes.saturating_sub(routing_bytes))?;
        let property_bytes = properties.iter().fold(0usize, |size, (key, value)| {
            size.saturating_add(key.len()).saturating_add(value.len())
        });
        let mut payload = PayloadBuffer::new(
            max_payload_bytes
                .saturating_sub(routing_bytes)
                .saturating_sub(property_bytes),
        );
        #[cfg(feature = "phase01-observation")]
        let observation = matches!(&mapping.payload, UplinkPayloadConfig::MappedJson { .. })
            .then(|| {
                mapping_observer::Sample::begin(self.app_id, &topic, ctx.ts.timestamp_millis())
            })
            .transpose()
            .map_err(|error| NorthwardError::RuntimeError {
                reason: format!("Unable to begin mapping observation: {error}"),
            })?;
        let encoded = encode_uplink_payload(
            &mapping.payload,
            &ctx,
            data.as_ref(),
            &self.runtime,
            &mut payload,
        );
        #[cfg(feature = "phase01-observation")]
        if let Some(observation) = observation {
            observation
                .finish(encoded.is_ok())
                .map_err(|error| NorthwardError::RuntimeError {
                    reason: format!("Unable to finish mapping observation: {error}"),
                })?;
        }
        encoded.map_err(NorthwardError::from)?;
        let payload: Vec<u8> = payload.into();

        let ts_ms = ctx.ts.timestamp_millis();
        let headers = properties;
        // Do not perform any Kafka I/O on AppActor critical path.
        if self.cancellation.is_cancelled() || self.outbound_tx.is_closed() {
            return Err(NorthwardError::NotConnected);
        }
        if std::time::Instant::now() >= deadline {
            return Err(NorthwardError::Timeout {
                timeout_ms: 0,
                operation: "delivery admission".into(),
            });
        }
        let publish = OutboundMessage {
            topic,
            payload,
            key: key_rendered,
            headers,
            ts_ms: Some(ts_ms),
        }
        .admit(&self.original, completion, deadline)?;
        permit.send(publish);
        Ok(ticket)
    }
}

#[cfg(test)]
#[path = "../../tests/unit/handle.rs"]
mod tests;
