//! Pulsar data-plane handle implementation.
//!
//! `PulsarHandle` is published by the SDK supervisor when the plugin attempt is Ready.
//! It MUST keep `submit_delivery()` CPU-only and non-blocking: all Pulsar I/O is offloaded
//! to the session publisher task via a bounded queue.

use super::{
    config::{EventUplink, PulsarPluginConfig},
    payload::EncodedPayload,
};
use async_trait::async_trait;
use bytes::Bytes;
use ng_gateway_runtime::{admission::ByteBudget, cancellation::Cancellation};
use ng_gateway_sdk::northward::mapping::control::MappingControl;
use ng_gateway_sdk::{
    delivery::{DeliveryCompletion, DeliveryConfirmation, DeliveryRequest, DeliveryTicket},
    error::{NorthwardError, NorthwardResult},
    northward::{
        payload::{build_context, encode_uplink_payload, UplinkEventKind},
        runtime_api::NorthwardRuntimeApi,
        supervised::NorthwardHandle,
        NorthwardData,
    },
};
use pulsar::{producer, SerializeMessage};
use std::{collections::HashMap, sync::Arc};
use tokio::sync::mpsc;

/// Internal outbound message representation (produced on hot path).
#[derive(Debug)]
pub(crate) struct OutboundMessage {
    pub(crate) payload: Vec<u8>,
    pub(crate) partition_key: Option<String>,
    pub(crate) properties: HashMap<String, String>,
    pub(crate) event_time: Option<u64>,
    /// Original encoded-source capacity is declared after the actual data fields.
    pub(crate) data_owner: Option<Bytes>,
}

impl SerializeMessage for OutboundMessage {
    fn serialize_message(input: Self) -> Result<producer::Message, pulsar::Error> {
        Ok(producer::Message {
            payload: input.payload,
            data_owner: input.data_owner,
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
    /// Original attempt authority; no replacement token is minted.
    cancellation: Cancellation,
    /// Original init authority for actual encoded data capacity.
    allocation_budget: ByteBudget,
}

impl PulsarHandle {
    /// Create a new handle for a single supervision attempt.
    pub fn new(
        config: Arc<PulsarPluginConfig>,
        app_id: i32,
        app_name: String,
        runtime: Arc<dyn NorthwardRuntimeApi>,
        outbound_tx: mpsc::Sender<OutboundPublish>,
        cancellation: Cancellation,
        allocation_budget: ByteBudget,
    ) -> Self {
        Self {
            config,
            app_id,
            app_name: Arc::from(app_name),
            plugin_type: Arc::<str>::from("pulsar"),
            runtime,
            outbound_tx,
            cancellation,
            allocation_budget,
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
            .render_stream_routing(mapping.topic.as_str(), max_payload_bytes)
            .map_err(NorthwardError::from)?;
        let key_rendered = ctx
            .render_stream_routing(
                mapping.key.as_str(),
                max_payload_bytes.saturating_sub(topic.len()),
            )
            .map_err(NorthwardError::from)?;
        if key_rendered.trim().is_empty() || topic.trim().is_empty() {
            return Err(NorthwardError::ConfigurationError {
                message: "Pulsar topic and stable stream key must be nonempty".into(),
            });
        }
        let key = Some(key_rendered);

        let routing_bytes = topic
            .len()
            .saturating_add(key.as_ref().map_or(0, String::len));
        let properties = ctx.message_properties(max_payload_bytes.saturating_sub(routing_bytes))?;
        let property_bytes = properties.iter().fold(0usize, |size, (key, value)| {
            size.saturating_add(key.len()).saturating_add(value.len())
        });
        let mut payload = EncodedPayload::new(
            &self.allocation_budget,
            max_payload_bytes
                .saturating_sub(routing_bytes)
                .saturating_sub(property_bytes),
        )?;
        encode_uplink_payload(
            &mapping.payload,
            &ctx,
            data.as_ref(),
            &self.runtime,
            &mut payload,
        )
        .map_err(NorthwardError::from)?;
        let (payload, data_owner): (Vec<u8>, Bytes) = payload.into();

        let ts = ctx.ts.timestamp_millis() as u64;
        let msg = OutboundMessage {
            payload,
            partition_key: key,
            properties,
            event_time: Some(ts),
            data_owner: Some(data_owner),
        };

        if self.cancellation.is_cancelled() || self.outbound_tx.is_closed() {
            return Err(NorthwardError::NotConnected);
        }
        if std::time::Instant::now() >= deadline {
            return Err(NorthwardError::Timeout {
                timeout_ms: 0,
                operation: "delivery admission".into(),
            });
        }
        permit.send(OutboundPublish {
            topic,
            msg,
            completion,
            deadline,
        });
        Ok(ticket)
    }
}

#[cfg(test)]
#[path = "../tests/unit/handle/mod.rs"]
mod tests;
