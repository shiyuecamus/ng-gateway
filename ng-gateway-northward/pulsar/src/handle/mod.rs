//! Pulsar data-plane handle implementation.
//!
//! `PulsarHandle` is published by the SDK supervisor when the plugin attempt is Ready.
//! It MUST keep `submit_delivery()` CPU-only and non-blocking: all Pulsar I/O is offloaded
//! to the session publisher task via a bounded queue, and all routing templates and
//! JMESPath mappings are pre-compiled once at activation time in [`CompiledUplinkPlan`].

use super::payload::EncodedPayload;
use async_trait::async_trait;
use bytes::Bytes;
use mpsc::{error::TrySendError, Sender};
use ng_gateway_northward_codec::{
    mapping::control::MappingControl,
    payload::{build_context, compiled::CompiledUplinkPlan},
};
use ng_gateway_runtime::admission::ByteBudget;
use ng_gateway_sdk::{
    cancellation::Cancellation,
    delivery::{
        output::{Output, Transport},
        DeliveryCompletion, DeliveryConfirmation, DeliveryRequest, DeliveryTicket,
    },
    error::{NorthwardError, NorthwardResult},
    northward::{runtime_api::NorthwardRuntimeApi, supervised::NorthwardHandle},
};
use producer::Message;
use pulsar::{producer, Error as PulsarError, SerializeMessage};
use std::{collections::HashMap, sync::Arc, time::Instant};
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
    fn serialize_message(input: Self) -> Result<Message, PulsarError> {
        Ok(Message {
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
    pub(crate) deadline: Instant,
}

/// Pulsar data-plane handle (hot path).
pub struct PulsarHandle {
    uplink: Arc<CompiledUplinkPlan>,
    app_id: i32,
    app_name: Arc<str>,
    plugin_type: Arc<str>,
    runtime: Arc<dyn NorthwardRuntimeApi>,
    outbound_tx: Sender<OutboundPublish>,
    /// Original attempt authority; no replacement token is minted.
    cancellation: Cancellation,
    /// Original init authority for actual encoded data capacity.
    allocation_budget: ByteBudget,
}

impl PulsarHandle {
    /// Create a new handle for a single supervision attempt sharing the activation-compiled plan.
    pub fn new(
        uplink: Arc<CompiledUplinkPlan>,
        app_id: i32,
        app_name: String,
        runtime: Arc<dyn NorthwardRuntimeApi>,
        outbound_tx: Sender<OutboundPublish>,
        cancellation: Cancellation,
        allocation_budget: ByteBudget,
    ) -> Self {
        Self {
            uplink,
            app_id,
            app_name: Arc::from(app_name),
            plugin_type: Arc::<str>::from("pulsar"),
            runtime,
            outbound_tx,
            cancellation,
            allocation_budget,
        }
    }
}

#[async_trait]
impl NorthwardHandle for PulsarHandle {
    async fn submit_delivery(&self, request: DeliveryRequest) -> NorthwardResult<DeliveryTicket> {
        if self.cancellation.is_cancelled() {
            return Err(NorthwardError::NotConnected);
        }
        let DeliveryRequest {
            delivery_id,
            data,
            deadline,
            max_payload_bytes,
            fencing: _,
        } = request;
        if Instant::now() >= deadline {
            return Err(NorthwardError::Timeout {
                timeout_ms: 0,
                operation: "delivery admission".into(),
            });
        }
        let (ticket, completion) = DeliveryTicket::pair(delivery_id, data.observer().cloned());
        let view = data.view();
        let Some(route) = self.uplink.select(view) else {
            completion.complete(Ok(DeliveryConfirmation::NotApplicable));
            return Ok(ticket);
        };

        let permit = self
            .outbound_tx
            .try_reserve()
            .map_err(|error| match error {
                TrySendError::Full(_) => NorthwardError::QueueFull,
                TrySendError::Closed(_) => NorthwardError::NotConnected,
            })?;

        let Some(ctx) = build_context(
            self.app_id,
            &self.app_name,
            &self.plugin_type,
            route.event_kind,
            view,
            &self.runtime,
            MappingControl::for_delivery(deadline, self.cancellation.clone()),
        ) else {
            completion.complete(Ok(DeliveryConfirmation::NotApplicable));
            return Ok(ticket);
        };

        let topic = route
            .render_topic(&ctx, max_payload_bytes)
            .map_err(NorthwardError::from)?
            .into_owned();
        let key_rendered = route
            .render_key(&ctx, max_payload_bytes.saturating_sub(topic.len()))
            .map_err(NorthwardError::from)?
            .into_owned();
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
        route
            .payload
            .encode(&ctx, view, self.runtime.as_ref(), &mut payload)
            .map_err(NorthwardError::from)?;
        let (payload, data_owner): (Vec<u8>, Bytes) = payload.into();

        let ts = ctx.ts.timestamp_millis() as u64;
        if let Some(observer) = &completion.observer {
            observer.message(
                Transport::Pulsar,
                route.payload.format(),
                0,
                &topic,
                key.as_deref(),
                &payload,
            );
            observer.retain(Output::Properties {
                event_ms: ctx.ts.timestamp_millis(),
                properties: std::borrow::Cow::Borrowed(&properties),
            });
        }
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
        if Instant::now() >= deadline {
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
#[path = "../../tests/unit/handle.rs"]
mod tests;
