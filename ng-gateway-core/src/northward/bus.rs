//! Northward events bus (plugins/apps -> gateway event processor).
//!
//! This module provides a swappable sender handle so we can adjust the northward events
//! queue capacity at runtime (rebuild bounded channel) without restarting the process.

use super::actor::AppActor;
use arc_swap::ArcSwap;
use ng_gateway_common::metrics::channel::InstrumentedSender;
use ng_gateway_error::{NGError, NGResult};
use ng_gateway_models::settings::Northward;
use ng_gateway_sdk::{northward::NorthwardEvent, value::NGValue};
use std::{
    io::{self, Write},
    sync::{Arc, Weak},
    time::Instant,
};
use tokio::sync::{OwnedSemaphorePermit, Semaphore};

#[cfg(test)]
#[path = "bus_tests.rs"]
mod tests;

/// An in-process event retains the exact producing instance, never just its reusable ID.
#[derive(Debug)]
pub struct NorthwardEventEnvelope {
    /// Configured app ID, paired with instance identity below.
    pub app_id: i32,
    /// Exact producer; an old event cannot target a replacement with the same ID.
    pub source: Weak<AppActor>,
    /// Protocol-independent command/RPC payload.
    pub event: NorthwardEvent,
    /// Host monotonic ingress time, retained through every queue wait.
    pub received_at: Instant,
    admission: EventAdmission,
}

impl NorthwardEventEnvelope {
    pub(crate) fn into_parts(
        self,
    ) -> (i32, Weak<AppActor>, NorthwardEvent, Instant, EventAdmission) {
        (
            self.app_id,
            self.source,
            self.event,
            self.received_at,
            self.admission,
        )
    }
}

/// Retained until gateway processing completes, including queue and lock waits.
#[derive(Debug)]
pub(crate) struct EventAdmission {
    count_permit: OwnedSemaphorePermit,
    byte_permit: OwnedSemaphorePermit,
}

impl EventAdmission {
    pub(crate) fn release(self) {
        let Self {
            count_permit,
            byte_permit,
        } = self;
        drop(count_permit);
        drop(byte_permit);
    }
}

/// An admission failure returns ownership so the source can issue an explicit rejection.
pub(crate) struct RejectedNorthwardEvent {
    pub event: NorthwardEvent,
    pub reason: NGError,
}

/// A swappable northward events sender shared by all producers.
///
/// Producers should load the sender per send (or per small batch) so a runtime swap
/// takes effect quickly and does not pin the old sender for long.
#[derive(Debug)]
pub struct NorthwardEventsBus {
    sender: ArcSwap<InstrumentedSender<NorthwardEventEnvelope>>,
    pending: Arc<Semaphore>,
    bytes: Arc<Semaphore>,
    execution: Arc<Semaphore>,
    max_event_bytes: usize,
    max_depth: usize,
}

impl NorthwardEventsBus {
    #[inline]
    pub fn new(
        sender: InstrumentedSender<NorthwardEventEnvelope>,
        settings: &Northward,
    ) -> NGResult<Self> {
        settings.validate_event_limits()?;
        Ok(Self {
            sender: ArcSwap::from_pointee(sender),
            pending: Arc::new(Semaphore::new(settings.events_max_pending())),
            bytes: Arc::new(Semaphore::new(settings.events_max_bytes())),
            execution: Arc::new(Semaphore::new(settings.events_max_in_flight())),
            max_event_bytes: settings.event_max_bytes(),
            max_depth: settings.event_max_depth(),
        })
    }

    /// Count and encoded-payload limits apply across current and draining queues.
    pub(crate) async fn submit(
        &self,
        app_id: i32,
        source: Weak<AppActor>,
        mut event: NorthwardEvent,
    ) -> Result<(), RejectedNorthwardEvent> {
        let received_at = Instant::now();
        let admission = match self.reserve(&event) {
            Ok(admission) => admission,
            Err(reason) => return Err(RejectedNorthwardEvent { event, reason }),
        };
        // Compact retained strings/JSON and detach binary slices from oversized backing buffers.
        event = event.clone();
        if let NorthwardEvent::WritePoint(request) = &mut event {
            if let NGValue::Binary(bytes) = &mut request.value {
                *bytes = bytes::Bytes::copy_from_slice(bytes);
            }
        }
        self.sender
            .load_full()
            .send(NorthwardEventEnvelope {
                app_id,
                source,
                event,
                received_at,
                admission,
            })
            .await
            .map_err(|error| RejectedNorthwardEvent {
                event: error.0.event,
                reason: NGError::InvalidStateError(
                    "Northward event processor is unavailable".into(),
                ),
            })
    }

    fn reserve(&self, event: &NorthwardEvent) -> NGResult<EventAdmission> {
        if let NorthwardEvent::WritePoint(request) = event {
            if matches!(&request.value, NGValue::Binary(bytes) if bytes.len() > self.max_event_bytes / 2)
            {
                return Err(NGError::ConfigurationError(
                    "Binary command exceeds the single-event encoding budget".into(),
                ));
            }
        }
        let json = match event {
            NorthwardEvent::CommandReceived(command) => command.params.as_ref(),
            NorthwardEvent::RpcResponseReceived(response) => response.result.as_ref(),
            NorthwardEvent::WritePoint(_) => None,
        };
        if let Some(json) = json {
            let mut remaining_nodes = self.max_event_bytes;
            validate_json_work(json, self.max_depth, &mut remaining_nodes)?;
        }
        let mut size = EventSize {
            used: 0,
            limit: self.max_event_bytes,
        };
        serde_json::to_writer(&mut size, event).map_err(|error| {
            NGError::ConfigurationError(format!(
                "Northward event exceeds its encoding budget: {error}"
            ))
        })?;
        let count = Arc::clone(&self.pending).try_acquire_owned().map_err(|_| {
            NGError::ResourceExhausted("Northward pending event capacity exhausted".into())
        })?;
        let bytes = Arc::clone(&self.bytes)
            .try_acquire_many_owned(u32::try_from(size.used)?)
            .map_err(|_| {
                NGError::ResourceExhausted("Northward event byte capacity exhausted".into())
            })?;
        Ok(EventAdmission {
            count_permit: count,
            byte_permit: bytes,
        })
    }

    /// The same execution budget is shared by all current/draining processors.
    pub(crate) async fn acquire_execution(&self) -> NGResult<OwnedSemaphorePermit> {
        Arc::clone(&self.execution)
            .acquire_owned()
            .await
            .map_err(|_| NGError::InvalidStateError("Northward event execution stopped".into()))
    }

    #[inline]
    pub fn swap_sender(&self, sender: InstrumentedSender<NorthwardEventEnvelope>) {
        self.sender.store(Arc::new(sender));
    }
}

struct EventSize {
    used: usize,
    limit: usize,
}

impl Write for EventSize {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        let next = self
            .used
            .checked_add(bytes.len())
            .filter(|next| *next <= self.limit)
            .ok_or_else(|| io::Error::other("maximum event bytes exceeded"))?;
        self.used = next;
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

fn validate_json_work(
    value: &serde_json::Value,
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
        serde_json::Value::Array(values) => {
            for value in values {
                validate_json_work(value, remaining_depth - 1, remaining_nodes)?;
            }
        }
        serde_json::Value::Object(values) => {
            for value in values.values() {
                validate_json_work(value, remaining_depth - 1, remaining_nodes)?;
            }
        }
        _ => {}
    }
    Ok(())
}
