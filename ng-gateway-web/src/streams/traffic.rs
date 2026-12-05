//! Measure the original connection's traffic admission and ACK lifecycle.

use super::{record_peak, record_refusal};
use chrono::Utc;
use ng_gateway_domain::{
    domain::resource_quota::{
        websocket_traffic::WebSocketTrafficQuotaSnapshot, QuotaAmount, QuotaUsage,
    },
    settings::Authentication,
};
use std::sync::{
    atomic::{AtomicU64, AtomicUsize, Ordering},
    Arc,
};
use uuid::Uuid;

pub(crate) enum TrafficPeak {
    MessageRate,
    Subscriptions,
    SnapshotEntries,
    EncodedFrameBytes,
    EncodedBatchBytes,
}

pub(crate) enum TrafficRefusal {
    MessageRate,
    Subscriptions,
    SnapshotEntries,
    IncomingFrames,
    EncodedFrames,
    EncodedBatches,
    AckDeadlines,
    OutputDeadlines,
}

#[derive(Default)]
pub(crate) struct StreamTraffic {
    active_acknowledgements: AtomicUsize,
    peak_acknowledgements: AtomicUsize,
    peak_message_rate: AtomicUsize,
    peak_subscriptions: AtomicUsize,
    peak_snapshot_entries: AtomicUsize,
    peak_encoded_frame_bytes: AtomicUsize,
    peak_encoded_batch_bytes: AtomicUsize,
    refused_message_rate: AtomicU64,
    refused_subscriptions: AtomicU64,
    refused_snapshot_entries: AtomicU64,
    refused_incoming_frames: AtomicU64,
    refused_encoded_frames: AtomicU64,
    refused_encoded_batches: AtomicU64,
    refused_ack_deadlines: AtomicU64,
    refused_output_deadlines: AtomicU64,
}

impl StreamTraffic {
    pub(crate) fn observe(&self, kind: TrafficPeak, count: usize) {
        let peak = match kind {
            TrafficPeak::MessageRate => &self.peak_message_rate,
            TrafficPeak::Subscriptions => &self.peak_subscriptions,
            TrafficPeak::SnapshotEntries => &self.peak_snapshot_entries,
            TrafficPeak::EncodedFrameBytes => &self.peak_encoded_frame_bytes,
            TrafficPeak::EncodedBatchBytes => &self.peak_encoded_batch_bytes,
        };
        record_peak(peak, count);
    }

    pub(crate) fn refuse(&self, kind: TrafficRefusal) {
        let counter = match kind {
            TrafficRefusal::MessageRate => &self.refused_message_rate,
            TrafficRefusal::Subscriptions => &self.refused_subscriptions,
            TrafficRefusal::SnapshotEntries => &self.refused_snapshot_entries,
            TrafficRefusal::IncomingFrames => &self.refused_incoming_frames,
            TrafficRefusal::EncodedFrames => &self.refused_encoded_frames,
            TrafficRefusal::EncodedBatches => &self.refused_encoded_batches,
            TrafficRefusal::AckDeadlines => &self.refused_ack_deadlines,
            TrafficRefusal::OutputDeadlines => &self.refused_output_deadlines,
        };
        record_refusal(counter);
    }

    /// Add one wait only after the original connection has sent its batch.
    pub(crate) fn await_acknowledgement(self: &Arc<Self>) -> AcknowledgementSlot {
        let used = self.active_acknowledgements.fetch_add(1, Ordering::Relaxed) + 1;
        record_peak(&self.peak_acknowledgements, used);
        AcknowledgementSlot(Arc::clone(self))
    }

    pub(super) fn sample(
        &self,
        owner_id: Uuid,
        accepting: bool,
        limits: &Authentication,
    ) -> WebSocketTrafficQuotaSnapshot {
        let used = self.active_acknowledgements.load(Ordering::Relaxed);
        let capacity = limits.max_ws_connections;
        WebSocketTrafficQuotaSnapshot {
            owner_id,
            policy_revision: QuotaAmount(1),
            sampled_at: Utc::now(),
            accepting,
            active_acknowledgements: QuotaUsage {
                limit: capacity.into(),
                used: used.into(),
                peak: self
                    .peak_acknowledgements
                    .load(Ordering::Relaxed)
                    .max(used)
                    .into(),
                available: capacity.saturating_sub(used).into(),
            },
            messages_per_second: limits.max_ws_messages_per_second.into(),
            max_subscriptions: limits.max_ws_subscriptions.into(),
            max_snapshot_entries: limits.max_ws_snapshot_entries.into(),
            max_frame_bytes: limits.max_ws_frame_bytes.into(),
            max_batch_bytes: limits.max_ws_batch_bytes.into(),
            ack_timeout_ms: QuotaAmount(limits.ws_ack_timeout_ms),
            peak_messages_per_second: self.peak_message_rate.load(Ordering::Relaxed).into(),
            peak_subscriptions: self.peak_subscriptions.load(Ordering::Relaxed).into(),
            peak_snapshot_entries: self.peak_snapshot_entries.load(Ordering::Relaxed).into(),
            peak_encoded_frame_bytes: self.peak_encoded_frame_bytes.load(Ordering::Relaxed).into(),
            peak_encoded_batch_bytes: self.peak_encoded_batch_bytes.load(Ordering::Relaxed).into(),
            refused_message_rate: QuotaAmount(self.refused_message_rate.load(Ordering::Relaxed)),
            refused_subscriptions: QuotaAmount(self.refused_subscriptions.load(Ordering::Relaxed)),
            refused_snapshot_entries: QuotaAmount(
                self.refused_snapshot_entries.load(Ordering::Relaxed),
            ),
            refused_incoming_frames: QuotaAmount(
                self.refused_incoming_frames.load(Ordering::Relaxed),
            ),
            refused_encoded_frames: QuotaAmount(
                self.refused_encoded_frames.load(Ordering::Relaxed),
            ),
            refused_encoded_batches: QuotaAmount(
                self.refused_encoded_batches.load(Ordering::Relaxed),
            ),
            refused_ack_deadlines: QuotaAmount(self.refused_ack_deadlines.load(Ordering::Relaxed)),
            refused_output_deadlines: QuotaAmount(
                self.refused_output_deadlines.load(Ordering::Relaxed),
            ),
        }
    }
}

/// Held by the original connection until the right ACK or that owner is retired.
pub(crate) struct AcknowledgementSlot(Arc<StreamTraffic>);

impl Drop for AcknowledgementSlot {
    fn drop(&mut self) {
        self.0
            .active_acknowledgements
            .fetch_sub(1, Ordering::Relaxed);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn acknowledgement_waits_retire_independently_and_preserve_their_peak() {
        let traffic = Arc::new(StreamTraffic::default());
        let limits = Authentication::default();
        let owner = Uuid::new_v4();
        let first = traffic.await_acknowledgement();
        let second = traffic.await_acknowledgement();
        let both = traffic.sample(owner, true, &limits);
        assert_eq!(both.active_acknowledgements.used, QuotaAmount(2));
        drop(first);
        assert_eq!(
            traffic
                .sample(owner, true, &limits)
                .active_acknowledgements
                .used,
            QuotaAmount(1)
        );
        drop(second);
        let retired = traffic.sample(owner, true, &limits).active_acknowledgements;
        assert_eq!(retired.used, QuotaAmount(0));
        assert_eq!(retired.peak, QuotaAmount(2));
    }
}
