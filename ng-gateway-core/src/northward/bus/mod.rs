//! Northward events bus (plugins/apps -> gateway event processor).
//!
//! This module provides a swappable sender handle so we can adjust the northward events
//! queue capacity at runtime (rebuild bounded channel) without restarting the process.

use self::capacity::{EventAdmission, EventCapacity, EventExecutionPermit, ValidationRefusal};
use super::actor::AppActor;
use crate::northward::bus::processor::QueueReplacement;
use arc_swap::ArcSwap;
use mpsc::{Receiver, Sender as MpscSender};
use ng_gateway_common::metrics::channel::InstrumentedSender;
use ng_gateway_domain::{
    domain::resource_quota::{
        northward_queue::NorthwardEventQueueQuotaSnapshot, NorthwardEventsQuotaSnapshot,
    },
    error::{NGError, NGResult},
    settings::{Northward, NorthwardEventQuotaLimits},
};
use ng_gateway_models::{broker::IngressReceipt, value::NGValue};
use ng_gateway_sdk::{
    admission::DataLease,
    allocation::Shared,
    northward::{IngressStorage, NorthwardEvent, NorthwardIngress, NorthwardInput},
};
use oneshot::Sender;
use serde_json::Value;

use parking_lot::Mutex;
use std::{
    io::{Error as IoError, Result as StdResult, Write},
    sync::{Arc, Weak},
    time::Instant,
};
use tokio::sync::{mpsc, oneshot};
use uuid::Uuid;

mod capacity;
pub(crate) mod processor;

#[cfg(test)]
#[path = "../../../tests/unit/northward/bus.rs"]
mod tests;

/// An in-process event retains the exact producing instance, never just its reusable ID.
#[derive(Debug)]
pub struct NorthwardEventEnvelope {
    /// Configured app ID, paired with instance identity below.
    pub app_id: i32,
    /// Exact producer; an old event cannot target a replacement with the same ID.
    pub source: Weak<AppActor>,
    /// Protocol-independent command/RPC payload.
    pub input: NorthwardInput,
    /// Passed to the control handler for acknowledgement at durable registration.
    pub(crate) control_receipt: Option<Sender<IngressReceipt>>,
    /// Host monotonic ingress time, retained through every queue wait.
    pub received_at: Instant,
    pub(crate) admission: EventAdmission,
}

/// The source owns recoverable input until an admitted send takes the payload.
pub(crate) struct NorthwardEventSubmission {
    /// None records handoff to the send, including a subsequently cancelled send.
    event: Option<NorthwardInput>,
    /// Retained with the event on refused submission.
    control_receipt: Option<Sender<IngressReceipt>>,
    transport: Option<IngressStorage>,
    /// Admission and queue waits never replace the original host ingress time.
    received_at: Instant,
}

impl From<NorthwardIngress> for NorthwardEventSubmission {
    fn from(ingress: NorthwardIngress) -> Self {
        let (event, control_receipt, transport) = ingress.into_parts();
        Self {
            event: Some(event),
            control_receipt,
            transport,
            received_at: Instant::now(),
        }
    }
}

impl NorthwardEventSubmission {
    pub(super) fn into_rejected(
        self,
    ) -> NGResult<(Option<NorthwardEvent>, Option<Shared<DataLease>>)> {
        let event = self.event.ok_or_else(|| {
            NGError::InvalidStateError("Northward event payload was already handed off".into())
        })?;
        if let Some(waiter) = self.control_receipt {
            let _observer = waiter.send(IngressReceipt::Unavailable);
        }
        Ok((
            event.event.ok(),
            self.transport.map(|storage| storage.receiving),
        ))
    }
}

/// A swappable northward events sender shared by all producers.
///
/// Producers should load the sender per send (or per small batch) so a runtime swap
/// takes effect quickly and does not pin the old sender for long.
#[derive(Debug)]
pub struct NorthwardEventsBus {
    sender: ArcSwap<InstrumentedSender<NorthwardEventEnvelope>>,
    capacity: Arc<EventCapacity>,
    queue_updates: MpscSender<QueueReplacement>,
    queue_commands: Mutex<Option<Receiver<QueueReplacement>>>,
}

impl NorthwardEventsBus {
    pub fn new(
        sender: InstrumentedSender<NorthwardEventEnvelope>,
        settings: &Northward,
    ) -> NGResult<Self> {
        settings.validate_event_limits()?;
        let (queue_updates, queue_commands) = mpsc::channel(1);
        Ok(Self {
            sender: ArcSwap::from_pointee(sender),
            capacity: Arc::new(EventCapacity::new(settings.into())),
            queue_updates,
            queue_commands: Mutex::new(Some(queue_commands)),
        })
    }

    /// Coherent sample of active and draining queues from one owner.
    pub fn quota_snapshot(&self) -> NorthwardEventsQuotaSnapshot {
        self.capacity.snapshot(!self.sender.load().is_closed())
    }

    pub(super) fn max_event_bytes(&self) -> usize {
        self.capacity.validation_budget().0
    }

    /// Read slot facts and capacity revision from the same live mailbox generation.
    pub(crate) fn queue_quota_snapshot(&self) -> NorthwardEventQueueQuotaSnapshot {
        self.capacity.queue_snapshot(|| {
            let sender = self.sender.load();
            let (limit, available) = sender.mailbox_slots();
            (limit, available, !sender.is_closed())
        })
    }

    /// Publish a policy on the original domain while retaining every accepted lease.
    pub fn publish_quota(
        &self,
        expected_owner: Uuid,
        expected_revision: u64,
        limits: NorthwardEventQuotaLimits,
    ) -> NGResult<u64> {
        limits.validate()?;
        if self.sender.load().is_closed() {
            return Err(NGError::InvalidStateError(
                "Northward event receiver is closed".into(),
            ));
        }
        self.capacity
            .publish(expected_owner, expected_revision, limits)
    }

    /// Count and encoded-payload limits apply across current and draining queues.
    pub(crate) async fn submit(
        &self,
        app_id: i32,
        source: Weak<AppActor>,
        submission: &mut NorthwardEventSubmission,
    ) -> NGResult<()> {
        let original = submission.event.as_ref().ok_or_else(|| {
            NGError::InvalidStateError("Northward event payload was already handed off".into())
        })?;
        let mut admission = self.reserve(
            original,
            submission.transport.as_ref().map(|owner| owner.wire_bytes),
        )?;
        let event = match original {
            _ if submission.transport.is_some()
                || matches!(&original.event, Ok(NorthwardEvent::CommandReceived(_))) =>
            {
                submission.event.take().ok_or_else(|| {
                    NGError::InvalidStateError("Northward command was already handed off".into())
                })?
            }
            _ => {
                // Binary and server-response compaction retains its existing allocation semantics.
                let event = original.clone();
                drop(submission.event.take());
                event
            }
        };
        admission.transport = submission.transport.take();
        let sent = self
            .sender
            .load_full()
            .send(NorthwardEventEnvelope {
                app_id,
                source,
                input: event,
                control_receipt: submission.control_receipt.take(),
                received_at: submission.received_at,
                admission,
            })
            .await;
        if let Err(error) = sent {
            let NorthwardEventEnvelope {
                input: event,
                control_receipt,
                mut admission,
                ..
            } = error.0;
            submission.event = Some(event);
            submission.control_receipt = control_receipt;
            submission.transport = admission.transport.take();
            drop(admission);
            return Err(NGError::InvalidStateError(
                "Northward event processor is unavailable".into(),
            ));
        }
        Ok(())
    }

    fn reserve(
        &self,
        input: &NorthwardInput,
        transferred: Option<usize>,
    ) -> NGResult<EventAdmission> {
        let (max_event_bytes, max_depth) = self.capacity.validation_budget();
        if let Ok(NorthwardEvent::WritePoint(request)) = &input.event {
            if matches!(&request.value, NGValue::Binary(bytes) if bytes.len() > max_event_bytes / 2)
            {
                self.capacity
                    .record_validation_refusal(ValidationRefusal::Encoding);
                return Err(NGError::ConfigurationError(
                    "Binary command exceeds the single-event encoding budget".into(),
                ));
            }
        }
        let json = match &input.event {
            Ok(NorthwardEvent::CommandReceived(command)) => command.params.as_ref(),
            Ok(NorthwardEvent::RpcResponseReceived(response)) => response.result.as_ref(),
            Ok(NorthwardEvent::WritePoint(_)) | Err(_) => None,
        };
        if let Some(json) = json {
            let mut remaining_nodes = max_event_bytes;
            validate_json_work(json, max_depth, &mut remaining_nodes).inspect_err(|_| {
                self.capacity
                    .record_validation_refusal(ValidationRefusal::JsonWork);
            })?;
        }
        // The native adapter retained a decoded-heap lease and measured the exact
        // serialized frame separately. Never infer one size from the other.
        if let Some(size) = transferred {
            if size > max_event_bytes {
                self.capacity
                    .record_validation_refusal(ValidationRefusal::Encoding);
                return Err(NGError::DataAdmission);
            }
            return EventCapacity::admit(&self.capacity, size);
        }
        let mut size = EventSize {
            used: 0,
            limit: max_event_bytes,
        };
        match (&input.broker, &input.event) {
            (None, Ok(event)) => serde_json::to_writer(&mut size, event),
            _ => serde_json::to_writer(&mut size, input),
        }
        .map_err(|error| {
            self.capacity
                .record_validation_refusal(ValidationRefusal::Encoding);
            NGError::ConfigurationError(format!(
                "Northward event exceeds its encoding budget: {error}"
            ))
        })?;
        EventCapacity::admit(&self.capacity, size.used)
    }

    /// The same execution budget is shared by all current/draining processors.
    pub(crate) async fn acquire_execution(&self) -> EventExecutionPermit {
        EventCapacity::execute(&self.capacity).await
    }

    pub fn swap_sender(&self, sender: InstrumentedSender<NorthwardEventEnvelope>) {
        self.sender.store(Arc::new(sender));
    }
}

struct EventSize {
    used: usize,
    limit: usize,
}

impl Write for EventSize {
    fn write(&mut self, bytes: &[u8]) -> StdResult<usize> {
        let next = self
            .used
            .checked_add(bytes.len())
            .filter(|next| *next <= self.limit)
            .ok_or_else(|| IoError::other("maximum event bytes exceeded"))?;
        self.used = next;
        Ok(bytes.len())
    }

    fn flush(&mut self) -> StdResult<()> {
        Ok(())
    }
}

fn validate_json_work(
    value: &Value,
    remaining_depth: usize,
    remaining_nodes: &mut usize,
) -> NGResult<()> {
    if remaining_depth == 0 || *remaining_nodes == 0 {
        return Err(NGError::ConfigurationError(
            "Command JSON depth or node budget exceeded".into(),
        ));
    }
    *remaining_nodes -= 1;
    match value {
        Value::Array(values) => {
            for value in values {
                validate_json_work(value, remaining_depth - 1, remaining_nodes)?;
            }
        }
        Value::Object(values) => {
            for value in values.values() {
                validate_json_work(value, remaining_depth - 1, remaining_nodes)?;
            }
        }
        _ => {}
    }
    Ok(())
}
