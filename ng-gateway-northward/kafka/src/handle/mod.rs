//! Kafka data-plane handle implementation.
//!
//! `KafkaHandle` is published by the SDK supervisor when the plugin attempt is Ready.
//! It MUST keep `submit_delivery()` CPU-only and non-blocking: all Kafka I/O is offloaded
//! to the session publisher task via a bounded queue, and all routing templates and
//! JMESPath mappings are pre-compiled once at activation time in [`CompiledUplinkPlan`].

#[cfg(ng_measurement)]
use mapping_observer::Sample;
#[cfg(ng_measurement)]
use ng_gateway_sdk::delivery_view::DeliveryView;
#[cfg(ng_measurement)]
mod mapping_observer;

use async_trait::async_trait;
use ng_gateway_northward_codec::{
    mapping::control::MappingControl,
    payload::{build_context, compiled::CompiledUplinkPlan, PayloadBuffer},
    template::RoutingError,
};
use ng_gateway_runtime::admission::{ByteBudget, ByteLease};
use ng_gateway_sdk::{
    cancellation::Cancellation,
    delivery::{
        output::{Output, Transport},
        DeliveryCompletion, DeliveryConfirmation, DeliveryRequest, DeliveryTicket,
    },
    error::{NorthwardError, NorthwardResult},
    northward::{runtime_api::NorthwardRuntimeApi, supervised::NorthwardHandle},
};
use std::{collections::HashMap, io::ErrorKind as StdErrorKind, sync::Arc, time::Instant};
use tokio::sync::mpsc::{error::TrySendError, Sender};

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
            kind: StdErrorKind::OutOfMemory,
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
    uplink: Arc<CompiledUplinkPlan>,
    app_id: i32,
    app_name: Arc<str>,
    plugin_type: Arc<str>,
    runtime: Arc<dyn NorthwardRuntimeApi>,
    outbound_tx: Sender<OutboundPublish>,
    original: ByteBudget,
    /// Original attempt authority; no replacement token is minted.
    cancellation: Cancellation,
}

impl KafkaHandle {
    /// Create a new handle for a single supervision attempt sharing the activation-compiled uplink plan.
    pub(super) fn new(
        uplink: Arc<CompiledUplinkPlan>,
        app_id: i32,
        app_name: String,
        runtime: Arc<dyn NorthwardRuntimeApi>,
        outbound_tx: Sender<OutboundPublish>,
        cancellation: Cancellation,
        original: ByteBudget,
    ) -> Self {
        Self {
            uplink,
            app_id,
            app_name: Arc::from(app_name),
            plugin_type: Arc::<str>::from("kafka"),
            runtime,
            outbound_tx,
            original,
            cancellation,
        }
    }
}

#[async_trait]
impl NorthwardHandle for KafkaHandle {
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
            .render_topic(&ctx, 249)
            .map_err(|error| match error {
                RoutingError::Limit { .. } => NorthwardError::ConfigurationError {
                    message: "Kafka rendered topic exceeds 249 bytes".into(),
                },
                error => NorthwardError::from(error),
            })?
            .into_owned();
        let key_rendered = route
            .render_key(&ctx, max_payload_bytes.saturating_sub(topic.len()))
            .map_err(NorthwardError::from)?
            .into_owned();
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
        #[cfg(ng_measurement)]
        let observation = Sample::begin(|| {
            let first = match view {
                DeliveryView::Telemetry(data) => data.values.get(0),
                DeliveryView::Attributes(data) => data.first_sample(),
                _ => None,
            };
            route.payload.is_mapped().then(|| {
                (
                    self.app_id,
                    topic.as_str(),
                    ctx.ts.timestamp_millis(),
                    first.map_or(0, |p| p.point_id),
                )
            })
        });
        let encoded = route
            .payload
            .encode(&ctx, view, self.runtime.as_ref(), &mut payload);
        #[cfg(ng_measurement)]
        if let Some(observation) = observation {
            observation.finish(encoded.is_ok());
        }
        encoded.map_err(NorthwardError::from)?;
        let payload: Vec<u8> = payload.into_exact_vec();

        let ts_ms = ctx.ts.timestamp_millis();
        let headers = properties;
        // Do not perform any Kafka I/O on AppActor critical path.
        if self.cancellation.is_cancelled() || self.outbound_tx.is_closed() {
            return Err(NorthwardError::NotConnected);
        }
        if Instant::now() >= deadline {
            return Err(NorthwardError::Timeout {
                timeout_ms: 0,
                operation: "delivery admission".into(),
            });
        }
        if let Some(observer) = &completion.observer {
            observer.message(
                Transport::Kafka,
                route.payload.format(),
                0,
                &topic,
                Some(&key_rendered),
                &payload,
            );
            observer.retain(Output::Properties {
                event_ms: ts_ms,
                properties: std::borrow::Cow::Borrowed(&headers),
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
