//! Shared wire values for management connection health and policies.

use serde::{
    de::{Error, Visitor},
    Deserialize, Deserializer, Serialize,
};
use std::{
    fmt::{Formatter, Result as FmtResult},
    sync::Arc,
};

/// A lossless unsigned 64-bit integer on the management wire.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
#[serde(transparent)]
pub struct DecimalU64(
    #[serde(serialize_with = "super::query::serialize_count")]
    #[cfg_attr(test, schemars(schema_with = "super::schema::count_schema"))]
    pub u64,
);

impl<'de> Deserialize<'de> for DecimalU64 {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct Decimal;

        impl<'value> Visitor<'value> for Decimal {
            type Value = DecimalU64;

            fn expecting(&self, formatter: &mut Formatter<'_>) -> FmtResult {
                formatter.write_str("an unsigned 64-bit decimal string")
            }

            fn visit_str<E: Error>(self, text: &str) -> Result<Self::Value, E> {
                if text.is_empty()
                    || (text.len() > 1 && text.starts_with('0'))
                    || !text.bytes().all(|byte| byte.is_ascii_digit())
                {
                    return Err(E::custom("expected a canonical unsigned decimal"));
                }
                text.parse().map(DecimalU64).map_err(E::custom)
            }
        }

        deserializer.deserialize_str(Decimal)
    }
}

/// Lifecycle state reported by a supervised connection.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
pub enum ConnectionPhase {
    /// No current connection or admitted connect attempt.
    Disconnected,
    /// The supervisor is establishing a connection.
    Connecting,
    /// Protocol initialization is still in progress.
    Initializing,
    /// The supervised connection is ready for use.
    Connected,
    /// The supervisor is waiting for another attempt.
    Reconnecting,
    /// An operator must resolve the terminal failure.
    Failed,
}

/// Stage in which the last connection failure was observed.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
pub enum ConnectionFailurePhase {
    /// Transport or protocol connection.
    Connect,
    /// Post-connect initialization.
    Init,
    /// An established session was running.
    Run,
}

/// How the connection supervisor handled the failure.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
pub enum ConnectionFailureKind {
    /// Retry is permitted by failure classification.
    Retryable,
    /// The failure cannot be retried.
    Fatal,
    /// An operator or the host requested a graceful stop.
    Stop,
    /// Cleanup could not be confirmed.
    ShutdownIncomplete,
}

/// Operator-facing diagnostic from the actual connection owner.
#[derive(Debug, Serialize)]
#[cfg_attr(test, derive(schemars::JsonSchema), schemars(deny_unknown_fields))]
pub struct ConnectionFailureView {
    /// Phase reported by the connection owner.
    pub phase: ConnectionFailurePhase,
    /// Stable supervisor classification.
    pub kind: ConnectionFailureKind,
    /// Original admitted diagnostic text.
    pub summary: Arc<str>,
    /// Optional diagnostic identifier.
    pub code: Option<Arc<str>>,
}

/// Remaining retry budget at the time of the observation.
#[derive(Debug, Serialize)]
#[cfg_attr(test, derive(schemars::JsonSchema), schemars(deny_unknown_fields))]
pub struct RetryBudgetView {
    /// Whether the supervisor has exhausted its budget.
    pub exhausted: bool,
    /// Estimated remaining attempt count when known.
    pub remaining_hint: Option<u32>,
}

/// Nonnegative duration with lossless seconds and a fractional nanosecond component.
#[derive(Debug, Serialize)]
#[cfg_attr(test, derive(schemars::JsonSchema), schemars(deny_unknown_fields))]
pub struct BackoffView {
    /// Whole seconds encoded as decimal text.
    pub secs: DecimalU64,
    /// Fractional nanoseconds in addition to whole seconds.
    #[cfg_attr(test, schemars(range(max = 999_999_999)))]
    pub nanos: u32,
}

/// One observed connection snapshot in a numbered management page.
#[derive(Debug, Serialize)]
#[cfg_attr(test, derive(schemars::JsonSchema), schemars(deny_unknown_fields))]
pub struct ConnectionStateView {
    /// Phase reported by the connection owner.
    pub phase: ConnectionPhase,
    /// Total attempts in the observed supervision loop.
    pub attempt: DecimalU64,
    /// Unix milliseconds when the snapshot was emitted.
    pub emitted_at_unix_ms: DecimalU64,
    /// Unix milliseconds when the observed phase began.
    pub phase_entered_at_unix_ms: DecimalU64,
    /// Current retry delay when available.
    pub backoff: Option<BackoffView>,
    /// Last structured failure when available.
    pub last_failure: Option<ConnectionFailureView>,
    /// Retry decision state for the observed snapshot.
    pub budget: RetryBudgetView,
}

/// Persisted retry policy after native policy decoding.
#[derive(Debug, Serialize)]
#[cfg_attr(test, derive(schemars::JsonSchema), schemars(deny_unknown_fields))]
pub struct RetryPolicyView {
    /// Configured retry limit when one exists.
    pub max_attempts: Option<u32>,
    /// Initial retry interval in milliseconds.
    pub initial_interval_ms: DecimalU64,
    /// Maximum retry interval in milliseconds.
    pub max_interval_ms: DecimalU64,
    /// Configured fractional retry jitter.
    pub randomization_factor: f64,
    /// Rate of interval growth after a retry.
    pub multiplier: f64,
    /// Optional duration cap for the retry loop.
    pub max_elapsed_time_ms: Option<DecimalU64>,
}

/// Activation state of a persisted configuration revision.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum ConfigurationStateView {
    /// The desired revision awaits application.
    Pending,
    /// An application attempt is in progress.
    Activating,
    /// The enabled revision was successfully applied.
    Active,
    /// The disabled revision was successfully applied.
    Disabled,
    /// Applying the desired revision failed.
    Failed,
}

#[cfg(test)]
pub(super) mod fixtures {
    use super::{
        BackoffView, ConnectionFailureKind, ConnectionFailurePhase, ConnectionFailureView,
        ConnectionPhase, ConnectionStateView, DecimalU64, RetryBudgetView, RetryPolicyView,
    };

    pub(in crate::management) fn state() -> ConnectionStateView {
        ConnectionStateView {
            phase: ConnectionPhase::Reconnecting,
            attempt: DecimalU64(u64::MAX),
            emitted_at_unix_ms: DecimalU64(9_007_199_254_740_993),
            phase_entered_at_unix_ms: DecimalU64(9_007_199_254_740_992),
            backoff: Some(BackoffView {
                secs: DecimalU64(u64::MAX),
                nanos: 999_999_999,
            }),
            last_failure: Some(ConnectionFailureView {
                phase: ConnectionFailurePhase::Run,
                kind: ConnectionFailureKind::Retryable,
                summary: "link interrupted".into(),
                code: Some("link_interrupted".into()),
            }),
            budget: RetryBudgetView {
                exhausted: false,
                remaining_hint: Some(9),
            },
        }
    }

    pub(in crate::management) fn retry() -> RetryPolicyView {
        RetryPolicyView {
            max_attempts: None,
            initial_interval_ms: DecimalU64(10),
            max_interval_ms: DecimalU64(9_007_199_254_740_993),
            randomization_factor: 0.125,
            multiplier: 2.0,
            max_elapsed_time_ms: Some(DecimalU64(u64::MAX)),
        }
    }
}
