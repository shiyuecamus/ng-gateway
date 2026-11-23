//! Limits of the original WebSocket traffic and acknowledgement owners.

use super::{
    GlobalQuotaKey, GlobalQuotaPatch, GlobalQuotaResource, QuotaAmount, QuotaEffectMode, QuotaUnit,
    QuotaUsage,
};
use crate::settings::{Authentication, Settings, WebSocketTrafficQuotaLimits};
use chrono::{DateTime, Utc};
use ng_gateway_error::{NGError, NGResult};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

/// Original startup traffic keys.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum WebSocketTrafficQuotaKey {
    /// Maximum messages handled in one connection's original rate window.
    MaxWsMessagesPerSecond,
    /// Maximum subscriptions supported by one connection.
    MaxWsSubscriptions,
    /// Maximum rows admitted to one device metrics snapshot.
    MaxWsSnapshotEntries,
    /// Maximum accepted incoming frame or standalone encoded response.
    MaxWsFrameBytes,
    /// Maximum encoded latest-state batch length.
    MaxWsBatchBytes,
    /// Maximum output completion and acknowledgement interval.
    WsAckTimeoutMs,
}

impl WebSocketTrafficQuotaKey {
    /// Read the limit installed in the original stream owner.
    pub fn running(self, sample: &WebSocketTrafficQuotaSnapshot) -> QuotaAmount {
        match self {
            Self::MaxWsMessagesPerSecond => sample.messages_per_second,
            Self::MaxWsSubscriptions => sample.max_subscriptions,
            Self::MaxWsSnapshotEntries => sample.max_snapshot_entries,
            Self::MaxWsFrameBytes => sample.max_frame_bytes,
            Self::MaxWsBatchBytes => sample.max_batch_bytes,
            Self::WsAckTimeoutMs => sample.ack_timeout_ms,
        }
    }
}

impl GlobalQuotaKey for WebSocketTrafficQuotaKey {
    type Values = WebSocketTrafficQuotaLimits;
    const ALL: &'static [Self] = &[
        Self::MaxWsMessagesPerSecond,
        Self::MaxWsSubscriptions,
        Self::MaxWsSnapshotEntries,
        Self::MaxWsFrameBytes,
        Self::MaxWsBatchBytes,
        Self::WsAckTimeoutMs,
    ];

    fn as_str(self) -> &'static str {
        match self {
            Self::MaxWsMessagesPerSecond => "max_ws_messages_per_second",
            Self::MaxWsSubscriptions => "max_ws_subscriptions",
            Self::MaxWsSnapshotEntries => "max_ws_snapshot_entries",
            Self::MaxWsFrameBytes => "max_ws_frame_bytes",
            Self::MaxWsBatchBytes => "max_ws_batch_bytes",
            Self::WsAckTimeoutMs => "ws_ack_timeout_ms",
        }
    }

    fn effect(self) -> QuotaEffectMode {
        QuotaEffectMode::RestartProcess
    }

    fn unit(self) -> QuotaUnit {
        match self {
            Self::MaxWsFrameBytes | Self::MaxWsBatchBytes => QuotaUnit::Bytes,
            Self::WsAckTimeoutMs => QuotaUnit::Milliseconds,
            Self::MaxWsMessagesPerSecond
            | Self::MaxWsSubscriptions
            | Self::MaxWsSnapshotEntries => QuotaUnit::Count,
        }
    }

    fn bounds(self) -> (QuotaAmount, QuotaAmount) {
        let minimum = match self {
            Self::MaxWsFrameBytes | Self::MaxWsBatchBytes => {
                WebSocketTrafficQuotaLimits::MIN_FRAME_BYTES as u64
            }
            _ => 1,
        };
        let maximum = match self {
            Self::WsAckTimeoutMs => i64::MAX as u64,
            _ => (usize::MAX as u64).min(i64::MAX as u64),
        };
        (QuotaAmount(minimum), QuotaAmount(maximum))
    }

    fn configured(self, policy: &Self::Values) -> QuotaAmount {
        match self {
            Self::MaxWsMessagesPerSecond => policy.max_ws_messages_per_second.into(),
            Self::MaxWsSubscriptions => policy.max_ws_subscriptions.into(),
            Self::MaxWsSnapshotEntries => policy.max_ws_snapshot_entries.into(),
            Self::MaxWsFrameBytes => policy.max_ws_frame_bytes.into(),
            Self::MaxWsBatchBytes => policy.max_ws_batch_bytes.into(),
            Self::WsAckTimeoutMs => QuotaAmount(policy.ws_ack_timeout_ms),
        }
    }
}

/// Desired startup traffic policy in the original authentication table.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct WebSocketTrafficQuotaPatch {
    /// Maximum messages handled in one connection's original rate window.
    pub max_ws_messages_per_second: Option<QuotaAmount>,
    /// Maximum subscriptions supported by one connection.
    pub max_ws_subscriptions: Option<QuotaAmount>,
    /// Maximum rows admitted to one device metrics snapshot.
    pub max_ws_snapshot_entries: Option<QuotaAmount>,
    /// Maximum accepted incoming frame or standalone encoded response.
    pub max_ws_frame_bytes: Option<QuotaAmount>,
    /// Maximum encoded latest-state batch length.
    pub max_ws_batch_bytes: Option<QuotaAmount>,
    /// Maximum output completion and acknowledgement interval.
    pub ws_ack_timeout_ms: Option<QuotaAmount>,
}

impl GlobalQuotaPatch for WebSocketTrafficQuotaPatch {
    type Values = WebSocketTrafficQuotaLimits;
    type Key = WebSocketTrafficQuotaKey;
    const TABLE_PATH: &'static [&'static str] = &["web", "authentication"];
    const RESOURCE: GlobalQuotaResource = GlobalQuotaResource::WebSocketTraffic;
    const REQUIRES_PROCESS_RESTART: bool = true;

    fn values(settings: &Settings) -> Self::Values {
        (&settings.web.authentication).into()
    }

    fn defaults() -> Self::Values {
        (&Authentication::default()).into()
    }

    fn validate(policy: &Self::Values) -> NGResult<()> {
        policy
            .validate()
            .map_err(|error| NGError::ConfigurationError(error.to_string()))
    }

    fn entries(self) -> impl Iterator<Item = (Self::Key, QuotaAmount)> {
        [
            self.max_ws_messages_per_second,
            self.max_ws_subscriptions,
            self.max_ws_snapshot_entries,
            self.max_ws_frame_bytes,
            self.max_ws_batch_bytes,
            self.ws_ack_timeout_ms,
        ]
        .into_iter()
        .zip(Self::Key::ALL.iter().copied())
        .filter_map(|(value, key)| value.map(|value| (key, value)))
    }

    fn desired(self, mut policy: Self::Values) -> NGResult<Self::Values> {
        for (key, amount) in self.entries() {
            match key {
                WebSocketTrafficQuotaKey::MaxWsMessagesPerSecond => {
                    policy.max_ws_messages_per_second = usize::try_from(amount.0)?;
                }
                WebSocketTrafficQuotaKey::MaxWsSubscriptions => {
                    policy.max_ws_subscriptions = usize::try_from(amount.0)?;
                }
                WebSocketTrafficQuotaKey::MaxWsSnapshotEntries => {
                    policy.max_ws_snapshot_entries = usize::try_from(amount.0)?;
                }
                WebSocketTrafficQuotaKey::MaxWsFrameBytes => {
                    policy.max_ws_frame_bytes = usize::try_from(amount.0)?;
                }
                WebSocketTrafficQuotaKey::MaxWsBatchBytes => {
                    policy.max_ws_batch_bytes = usize::try_from(amount.0)?;
                }
                WebSocketTrafficQuotaKey::WsAckTimeoutMs => {
                    policy.ws_ack_timeout_ms = amount.0;
                }
            }
        }
        Self::validate(&policy)?;
        Ok(policy)
    }
}

/// Real original traffic decisions and accepted work observations.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct WebSocketTrafficQuotaSnapshot {
    /// Identity of the active WebSocket owner.
    pub owner_id: Uuid,
    /// Installed startup quota revision.
    pub policy_revision: QuotaAmount,
    /// UTC time of the observation.
    pub sampled_at: DateTime<Utc>,
    /// Whether the original stream owner is accepting work.
    pub accepting: bool,
    /// Sent batches with a live original acknowledgement wait.
    pub active_acknowledgements: QuotaUsage,
    /// Maximum messages handled in one connection's original rate window.
    pub messages_per_second: QuotaAmount,
    /// Maximum subscriptions supported by one connection.
    pub max_subscriptions: QuotaAmount,
    /// Maximum rows admitted to one device metrics snapshot.
    pub max_snapshot_entries: QuotaAmount,
    /// Maximum accepted incoming frame or standalone encoded response.
    pub max_frame_bytes: QuotaAmount,
    /// Maximum encoded latest-state batch length.
    pub max_batch_bytes: QuotaAmount,
    /// Maximum output completion and acknowledgement interval.
    pub ack_timeout_ms: QuotaAmount,
    /// Largest admitted message count seen in one original connection window.
    pub peak_messages_per_second: QuotaAmount,
    /// Largest accepted subscription set on one connection.
    pub peak_subscriptions: QuotaAmount,
    /// Largest admitted row set in one device metrics snapshot.
    pub peak_snapshot_entries: QuotaAmount,
    /// Largest successfully encoded standalone frame.
    pub peak_encoded_frame_bytes: QuotaAmount,
    /// Largest successfully encoded latest-state batch.
    pub peak_encoded_batch_bytes: QuotaAmount,
    /// Requests refused in the original per-connection message window.
    pub refused_message_rate: QuotaAmount,
    /// Subscription requests that exceeded the original count.
    pub refused_subscriptions: QuotaAmount,
    /// Device metrics snapshots refused by the original row limit.
    pub refused_snapshot_entries: QuotaAmount,
    /// Incoming frames refused by the typed wire-decoder size error.
    pub refused_incoming_frames: QuotaAmount,
    /// Standalone replies refused by their original serialization byte cap.
    pub refused_encoded_frames: QuotaAmount,
    /// Latest-state batches refused by their original serialization byte cap.
    pub refused_encoded_batches: QuotaAmount,
    /// Outstanding confirmations that reached their own deadline.
    pub refused_ack_deadlines: QuotaAmount,
    /// Output sends that reached their own deadline.
    pub refused_output_deadlines: QuotaAmount,
}

impl WebSocketTrafficQuotaSnapshot {
    /// Confirm the exact configuration of the active stream owner at boot.
    pub fn has_policy(&self, policy: &WebSocketTrafficQuotaLimits) -> bool {
        WebSocketTrafficQuotaKey::ALL
            .iter()
            .all(|&key| key.running(self) == key.configured(policy))
    }
}
