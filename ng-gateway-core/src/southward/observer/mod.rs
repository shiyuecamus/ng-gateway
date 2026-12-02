//! Southward supervision observers (core-owned).
//!
//! This module implements the "ObserverConsumer" design for southward channels:
//! the SDK supervision loop owns lifecycle semantics, while core attaches side effects
//! (metrics updates, index updates, and northward device events) through `Observer`.
//!
//! # Performance & safety
//! - Called on **control-plane** transitions only (low frequency).
//! - Performs bounded synchronous memory updates and no blocking I/O.
//! - Coalesced wake-ups refer consumers to authoritative state.

use super::ingress::ChannelSampleIngress;
use crate::observer::{CompositeObserver, CoreObserverFactory};
use chrono::Utc;
use ng_gateway_common::metrics::{southward::SouthwardChannelMetricHandles, NGMetricsHub};
use ng_gateway_sdk::{
    southward::transport::SouthwardTransportMeter,
    supervision::{
        observer::{Observer, ObserverFactory, SouthwardObserverLabels},
        state::{ConnectionState, Phase, RetryBudgetSnapshot},
    },
};
use std::{
    sync::{
        atomic::{AtomicU8, Ordering},
        Arc,
    },
    time::Duration,
};

#[cfg(test)]
#[path = "../../../tests/unit/southward/native_transport_meter.rs"]
mod native_transport_meter_tests;

#[cfg(test)]
#[path = "../../../tests/unit/southward/native_ethernet_admission.rs"]
mod native_ethernet_admission_tests;

/// Per-channel bound transport meter (hot-path friendly).
///
/// This avoids any map lookups or string allocations on I/O hot paths by binding the
/// meter to pre-resolved channel metric handles.
#[derive(Debug)]
pub struct ChannelBoundTransportMeter {
    prom: Arc<SouthwardChannelMetricHandles>,
}

impl ChannelBoundTransportMeter {
    pub fn new(prom: Arc<SouthwardChannelMetricHandles>) -> Self {
        Self { prom }
    }
}

impl SouthwardTransportMeter for ChannelBoundTransportMeter {
    fn add_bytes_in(&self, bytes: u64) {
        self.prom.add_bytes_received(bytes);
    }

    fn add_bytes_out(&self, bytes: u64) {
        self.prom.add_bytes_sent(bytes);
    }
}

/// Per-channel observer factory for southward drivers.
#[derive(Clone)]
pub(crate) struct SouthwardChannelObserverFactory {
    channel_id: i32,
    prom: Arc<SouthwardChannelMetricHandles>,
    metrics_hub: Arc<NGMetricsHub>,
    ingress: Arc<ChannelSampleIngress>,
}

impl SouthwardChannelObserverFactory {
    /// Create a per-channel observer factory.
    pub(crate) fn new(
        channel_id: i32,
        prom: Arc<SouthwardChannelMetricHandles>,
        metrics_hub: Arc<NGMetricsHub>,
        ingress: Arc<ChannelSampleIngress>,
    ) -> Self {
        Self {
            channel_id,
            prom,
            metrics_hub,
            ingress,
        }
    }
}

impl ObserverFactory for SouthwardChannelObserverFactory {
    fn create_southward(&self, labels: SouthwardObserverLabels) -> Arc<dyn Observer> {
        // Best-effort sanity check without panicking.
        if labels.channel_id != self.channel_id {
            tracing::warn!(
                expected_channel_id = self.channel_id,
                got_channel_id = labels.channel_id,
                "southward observer labels mismatch"
            );
        }
        let side_effects: Arc<dyn Observer> = Arc::new(SouthwardChannelObserver {
            channel_id: self.channel_id,
            prom: Arc::clone(&self.prom),
            metrics_hub: Arc::clone(&self.metrics_hub),
            ingress: Arc::clone(&self.ingress),
            last_phase: AtomicU8::new(u8::from(Phase::Disconnected)),
            last_connected: AtomicU8::new(0),
        });

        let logging: Arc<dyn Observer> = CoreObserverFactory.create_southward(labels);
        Arc::new(CompositeObserver::new(vec![logging, side_effects]))
    }
}

struct SouthwardChannelObserver {
    channel_id: i32,
    prom: Arc<SouthwardChannelMetricHandles>,
    metrics_hub: Arc<NGMetricsHub>,
    ingress: Arc<ChannelSampleIngress>,
    last_phase: AtomicU8,
    last_connected: AtomicU8,
}

impl Observer for SouthwardChannelObserver {
    fn on_state(&self, state: &ConnectionState) {
        if let Err(error) = self.ingress.on_state(state, &self.metrics_hub) {
            tracing::debug!(channel_id = self.channel_id, %error, "Ignoring state from inactive or replaced ingress binding");
            return;
        }
        let now = u8::from(state.phase);
        let prev = self.last_phase.swap(now, Ordering::AcqRel);
        if prev == now {
            return;
        }

        let is_connected = state.phase.is_connected();
        let was_connected = self
            .last_connected
            .swap(if is_connected { 1 } else { 0 }, Ordering::AcqRel)
            != 0;
        if is_connected && !was_connected {
            self.metrics_hub.inc_southward_connected_channels();
        } else if !is_connected && was_connected {
            self.metrics_hub.dec_southward_connected_channels();
        }

        // Update Prometheus gauges and reconnect counters.
        let now_ms = Utc::now().timestamp_millis().max(0) as u64;
        self.prom.set_connected(is_connected);
        self.prom.set_state_value(state.as_value());
        self.prom.record_state_change_ms(now_ms);

        if state.phase.is_reconnecting() && prev != u8::from(Phase::Reconnecting) {
            self.prom.inc_reconnect();
        }
        if state.phase.is_failed() && prev != u8::from(Phase::Failed) {
            self.prom.inc_connect_failed();
        }
        if was_connected && (state.phase.is_disconnected() || state.phase.is_failed()) {
            self.prom.inc_disconnect();
        }

        // Ingress committed the index and freshness under its generation guard.
        self.ingress.notify();
    }

    fn on_failure(&self, _: &ng_gateway_sdk::supervision::state::FailureReport) {
        // Failure counts are handled by phase transitions.
    }

    fn on_backoff(&self, _: Duration, _: &RetryBudgetSnapshot) {}
}
