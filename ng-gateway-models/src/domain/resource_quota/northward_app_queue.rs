//! Measured admission and retention for one installed northward application.

use super::{QuotaAmount, QuotaPolicyWitness, QuotaUsage};
use crate::domain::configuration::ConfigurationState;
use chrono::{DateTime, Utc};
use ng_gateway_error::{NGError, NGResult};
use ng_gateway_sdk::northward::{model::QueuePolicy, types::DropPolicy};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

/// Current physical channel slots. The mailbox does not meter a lifetime peak.
#[derive(Debug, Clone, Copy, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AppQueueMailboxUsage {
    /// Physical slot capacity of the current sender and receiver.
    pub limit: QuotaAmount,
    /// Slots unavailable to a new sender, including concurrent send reservations.
    pub occupied: QuotaAmount,
    /// Slots currently available to new sends.
    pub available: QuotaAmount,
}

/// Refusals by the exact applicable limit, for the lifetime of the same delivery ledger.
#[derive(Debug, Clone, Copy, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AppQueueRefusals {
    /// Latest-state entries could not reserve enough point slots.
    pub latest_slots: QuotaAmount,
    /// The ordinary lane reached its accepted event count limit.
    pub ordinary_events: QuotaAmount,
    /// The shared ordinary retention limit refused a new logical byte charge.
    pub ordinary_retained_bytes: QuotaAmount,
    /// A new lifecycle device could not reserve an identity.
    pub lifecycle_devices: QuotaAmount,
    /// The independent reply lane reached its accepted reservation count limit.
    pub reply_slots: QuotaAmount,
    /// The independent reply lane refused a new logical byte charge.
    pub reply_retained_bytes: QuotaAmount,
}

/// Ordinary submissions refused after obtaining a retention reservation.
#[derive(Debug, Clone, Copy, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AppQueueAdmissionRefusals {
    /// The ordinary mailbox had no immediate slot under the discard policy.
    pub mailbox_full: QuotaAmount,
    /// The configured wait for an ordinary mailbox slot elapsed.
    pub mailbox_wait_elapsed: QuotaAmount,
    /// The disconnected ordinary FIFO was already full.
    pub disconnected_buffer_full: QuotaAmount,
}

/// Accounting from the current app's existing delivery ledger.
#[derive(Debug, Clone, Copy, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AppQueueRetention {
    /// Point slots, including retired entries still associated with an in-flight attempt.
    pub latest_slots: QuotaUsage,
    /// Retained latest-state, ordinary events, and lifecycle replay bytes.
    pub ordinary_bytes: QuotaUsage,
    /// Accepted ordinary event count before the final owner retires it.
    pub ordinary_events: QuotaUsage,
    /// Count of independent reply reservations.
    pub reply_slots: QuotaUsage,
    /// Retained logical reply bytes independent of ordinary work.
    pub reply_bytes: QuotaUsage,
    /// Portion of the ordinary byte policy held back for concurrent delivery backing.
    pub reserved_ordinary_encoding_bytes: QuotaAmount,
    /// Portion of the reply byte policy held back for concurrent delivery backing.
    pub reserved_reply_encoding_bytes: QuotaAmount,
    /// Categorical limit refusals observed at the original ledger.
    pub refusals: AppQueueRefusals,
    /// Ordinary submissions refused at the queue after ledger admission.
    pub ordinary_admission_refusals: AppQueueAdmissionRefusals,
}

/// Successful delivery attempts by their actual confirmation boundary.
#[derive(Debug, Clone, Copy, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AppQueueDeliveryCompletions {
    /// Attempts flushed to the transport without a broker acknowledgement.
    pub transport_flushed: QuotaAmount,
    /// Attempts acknowledged by the remote broker.
    pub broker_acknowledged: QuotaAmount,
    /// Attempts applied to the local OPC UA address space.
    pub applied_locally: QuotaAmount,
}

impl AppQueueDeliveryCompletions {
    /// Total successful native or local completions for this owner.
    pub fn total(self) -> QuotaAmount {
        QuotaAmount(
            self.transport_flushed
                .0
                .saturating_add(self.broker_acknowledged.0)
                .saturating_add(self.applied_locally.0),
        )
    }
}

/// Delivery progress observed by the installed queue owner.
#[derive(Debug, Clone, Copy, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AppQueueDeliveryProgress {
    /// Lifetime counts of completed attempts across the owner's delivery lanes.
    pub completions: AppQueueDeliveryCompletions,
    /// Monotonic age of the last completion, absent before the first one.
    pub last_completion_age_ms: Option<QuotaAmount>,
    /// The owner still holds uncompleted delivery work, including scheduled replay.
    pub has_pending_work: bool,
    /// Time without successful delivery during this busy period, when witnessed.
    pub no_progress_age_ms: Option<QuotaAmount>,
}

impl AppQueueDeliveryProgress {
    /// Idle has zero pressure. A busy owner without an age witness has unknown pressure.
    pub fn no_progress_pressure(self) -> Option<QuotaAmount> {
        if self.has_pending_work {
            self.no_progress_age_ms
        } else {
            Some(QuotaAmount(0))
        }
    }
}

/// Original configured ceilings currently loaded by the delivery worker.
#[derive(Debug, Clone, Copy, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AppQueueDeliveryPolicy {
    /// Installed count of concurrent ordinary deliveries.
    pub ordinary_attempt_limit: QuotaAmount,
    /// Latest work may use these ordinary slots, preserving a slot for independent events.
    pub latest_attempt_limit: QuotaAmount,
    /// Installed independent reply delivery limit.
    pub reply_attempt_limit: QuotaAmount,
    /// Maximum encoded bytes per delivery.
    pub payload_limit_bytes: QuotaAmount,
    /// Original overall lifetime for a delivery.
    pub timeout_ms: QuotaAmount,
    /// Original interval before an unconfirmed latest revision is eligible again.
    pub retry_ms: QuotaAmount,
}

/// Observation of the application instance that holds the actual queue policy.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct NorthwardAppQueueSnapshot {
    /// Persisted app identifier selected by the operator.
    pub app_id: i32,
    /// Identity of the installed actor responsible for these charges.
    pub owner_id: Uuid,
    /// Configuration revision represented by this exact actor.
    pub configuration_revision: QuotaAmount,
    /// Time at which the original owner was observed.
    pub sampled_at: DateTime<Utc>,
    /// Monotonic age of this instance at the time of sampling.
    pub owner_uptime_ms: QuotaAmount,
    /// The actor and its original mailboxes still accept work.
    pub accepting: bool,
    /// Independently observed readiness of the plugin's external transport.
    pub connected: bool,
    /// Original ordinary submission mailbox.
    pub ordinary_mailbox: AppQueueMailboxUsage,
    /// Original separate reply submission mailbox.
    pub reply_mailbox: AppQueueMailboxUsage,
    /// Actual original retention and refusal counters.
    pub retention: AppQueueRetention,
    /// Limits applied by the actual installed delivery worker.
    pub delivery: AppQueueDeliveryPolicy,
    /// Completed handoffs observed by the original delivery worker.
    pub progress: AppQueueDeliveryProgress,
}

/// The normalized queue policy from one app revision, with lossless quantities.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AppQueueQuotaValues {
    /// Ordinary physical mailbox slots.
    pub capacity: QuotaAmount,
    /// Strategy when the ordinary mailbox fills.
    pub drop_policy: DropPolicy,
    /// Maximum wait for an ordinary send in milliseconds.
    pub block_duration: QuotaAmount,
    /// Whether the disconnected ordinary buffer is enabled.
    pub buffer_enabled: bool,
    /// Ordinary disconnected event buffer slots.
    pub buffer_capacity: QuotaAmount,
    /// Lifetime of an ordinary disconnected event.
    pub buffer_expire_ms: QuotaAmount,
    /// Maximum latest-state point identities retained by this application.
    pub latest_capacity: QuotaAmount,
    /// Total ordinary retained and in-flight byte policy.
    pub latest_max_bytes: QuotaAmount,
    /// Maximum in-flight ordinary deliveries.
    pub delivery_max_in_flight: QuotaAmount,
    /// Maximum encoded bytes in one delivery.
    pub delivery_max_payload_bytes: QuotaAmount,
    /// Overall deadline for a delivery.
    pub delivery_timeout_ms: QuotaAmount,
    /// Wait before a retryable latest delivery is eligible again.
    pub delivery_retry_ms: QuotaAmount,
    /// Maximum retained reply reservations.
    pub reply_capacity: QuotaAmount,
    /// Total reply retained and in-flight byte policy.
    pub reply_max_bytes: QuotaAmount,
    /// Maximum independently scheduled replies.
    pub reply_max_in_flight: QuotaAmount,
}

impl From<QueuePolicy> for AppQueueQuotaValues {
    fn from(policy: QueuePolicy) -> Self {
        Self {
            capacity: QuotaAmount(u64::from(policy.capacity)),
            drop_policy: policy.drop_policy,
            block_duration: QuotaAmount(policy.block_duration),
            buffer_enabled: policy.buffer_enabled,
            buffer_capacity: QuotaAmount(u64::from(policy.buffer_capacity)),
            buffer_expire_ms: QuotaAmount(policy.buffer_expire_ms),
            latest_capacity: QuotaAmount(u64::from(policy.latest_capacity)),
            latest_max_bytes: QuotaAmount(policy.latest_max_bytes),
            delivery_max_in_flight: QuotaAmount(u64::from(policy.delivery_max_in_flight)),
            delivery_max_payload_bytes: QuotaAmount(policy.delivery_max_payload_bytes),
            delivery_timeout_ms: QuotaAmount(policy.delivery_timeout_ms),
            delivery_retry_ms: QuotaAmount(policy.delivery_retry_ms),
            reply_capacity: QuotaAmount(u64::from(policy.reply_capacity)),
            reply_max_bytes: QuotaAmount(policy.reply_max_bytes),
            reply_max_in_flight: QuotaAmount(u64::from(policy.reply_max_in_flight)),
        }
    }
}

/// A partial update of the original app policy. Unspecified settings keep their stored semantics.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct AppQueueQuotaPatch {
    /// Ordinary physical mailbox slots.
    pub capacity: Option<QuotaAmount>,
    /// Strategy when the ordinary mailbox fills.
    pub drop_policy: Option<DropPolicy>,
    /// Maximum wait for an ordinary send in milliseconds.
    pub block_duration: Option<QuotaAmount>,
    /// Whether the disconnected ordinary buffer is enabled.
    pub buffer_enabled: Option<bool>,
    /// Ordinary disconnected event buffer slots.
    pub buffer_capacity: Option<QuotaAmount>,
    /// Lifetime of an ordinary disconnected event.
    pub buffer_expire_ms: Option<QuotaAmount>,
    /// Maximum latest-state point identities retained by this application.
    pub latest_capacity: Option<QuotaAmount>,
    /// Total ordinary retained and in-flight byte policy.
    pub latest_max_bytes: Option<QuotaAmount>,
    /// Maximum in-flight ordinary deliveries.
    pub delivery_max_in_flight: Option<QuotaAmount>,
    /// Maximum encoded bytes in one delivery.
    pub delivery_max_payload_bytes: Option<QuotaAmount>,
    /// Overall deadline for a delivery.
    pub delivery_timeout_ms: Option<QuotaAmount>,
    /// Wait before a retryable latest delivery is eligible again.
    pub delivery_retry_ms: Option<QuotaAmount>,
    /// Maximum retained reply reservations.
    pub reply_capacity: Option<QuotaAmount>,
    /// Total reply retained and in-flight byte policy.
    pub reply_max_bytes: Option<QuotaAmount>,
    /// Maximum independently scheduled replies.
    pub reply_max_in_flight: Option<QuotaAmount>,
}

impl AppQueueQuotaPatch {
    /// Preserve inherited old SQLite fields and validate the actual combined delivery policy.
    pub fn apply(self, mut policy: QueuePolicy) -> NGResult<QueuePolicy> {
        let count = |field: &'static str, requested: Option<QuotaAmount>, current: u32| {
            requested.map_or(Ok(current), |value| {
                u32::try_from(value.0).map_err(|_| {
                    NGError::ConfigurationError(format!("{field} exceeds the supported count"))
                })
            })
        };
        let quantity =
            |requested: Option<QuotaAmount>, current| requested.map_or(current, |value| value.0);
        policy.capacity = count("capacity", self.capacity, policy.capacity)?;
        policy.drop_policy = self.drop_policy.unwrap_or(policy.drop_policy);
        policy.block_duration = quantity(self.block_duration, policy.block_duration);
        policy.buffer_enabled = self.buffer_enabled.unwrap_or(policy.buffer_enabled);
        policy.buffer_capacity = count(
            "buffer_capacity",
            self.buffer_capacity,
            policy.buffer_capacity,
        )?;
        policy.buffer_expire_ms = quantity(self.buffer_expire_ms, policy.buffer_expire_ms);
        policy.latest_capacity = count(
            "latest_capacity",
            self.latest_capacity,
            policy.latest_capacity,
        )?;
        policy.latest_max_bytes = quantity(self.latest_max_bytes, policy.latest_max_bytes);
        policy.delivery_max_in_flight = count(
            "delivery_max_in_flight",
            self.delivery_max_in_flight,
            policy.delivery_max_in_flight,
        )?;
        policy.delivery_max_payload_bytes = quantity(
            self.delivery_max_payload_bytes,
            policy.delivery_max_payload_bytes,
        );
        policy.delivery_timeout_ms = quantity(self.delivery_timeout_ms, policy.delivery_timeout_ms);
        policy.delivery_retry_ms = quantity(self.delivery_retry_ms, policy.delivery_retry_ms);
        policy.reply_capacity =
            count("reply_capacity", self.reply_capacity, policy.reply_capacity)?;
        policy.reply_max_bytes = quantity(self.reply_max_bytes, policy.reply_max_bytes);
        policy.reply_max_in_flight = count(
            "reply_max_in_flight",
            self.reply_max_in_flight,
            policy.reply_max_in_flight,
        )?;
        policy
            .validate()
            .map_err(|error| NGError::ConfigurationError(error.to_string()))?;
        Ok(policy)
    }
}

/// User-reviewed version and desired changes for one selected app.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct AppQueueQuotaEdit {
    /// Compare-and-swap token from the original app configuration.
    pub expected_revision: QuotaAmount,
    /// Reviewed partial changes to the app's original policy.
    pub patch: AppQueueQuotaPatch,
}

/// App-scoped publication request with an idempotency identity.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct AppQueueQuotaChangeRequest {
    /// Reuse this ID only for this exact app and edit.
    pub request_id: Uuid,
    /// Validated target revision and partial policy change.
    pub edit: AppQueueQuotaEdit,
}

/// Durable execution state for the original application publication.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
#[repr(i32)]
pub enum AppQueueQuotaPhase {
    /// The versioned app change and its idempotency record committed in one transaction.
    DesiredCommitted = 1,
    /// The original lifecycle returned and the installed actor confirmed the revision.
    Applied = 2,
    /// The application is confirmed disabled at the saved revision.
    SavedDisabled = 3,
    /// The original activation returned a failure and its desired state remains durable.
    ApplyFailed = 4,
    /// Durable desired state exists and the original authorization ended before activation.
    AuthorityChanged = 5,
    /// Activation reported success but the exact current actor could not be confirmed.
    VerificationPending = 6,
}

/// A credential-free durable operation receipt for one app.
#[derive(Debug, Clone, Copy, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AppQueueQuotaReceipt {
    /// Stable operation identity.
    pub operation_id: Uuid,
    /// Original caller's idempotency key.
    pub request_id: Uuid,
    /// Application whose desired policy changed.
    pub app_id: i32,
    /// Original reviewed edit.
    pub edit: AppQueueQuotaEdit,
    /// Durable app configuration version committed with the journal.
    pub desired_revision: QuotaAmount,
    /// Exact observed terminal phase or the last durable commit.
    pub phase: AppQueueQuotaPhase,
    /// Runtime identity captured when the operation applied.
    pub applied_owner_id: Option<Uuid>,
    /// UTC time when the desired app revision committed.
    pub created_at_ms: QuotaAmount,
    /// UTC time of the last durable execution observation.
    pub updated_at_ms: QuotaAmount,
}

/// A durable receipt and an independent fresh observation of its exact version.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AppQueueQuotaChangeStatus {
    /// Immutable operation identity and last durable phase.
    pub receipt: AppQueueQuotaReceipt,
    /// Current actor only when it still represents this durable operation and its policy.
    pub running: Option<QuotaPolicyWitness>,
}

/// Stored queue policy without plugin configuration, keys, or credentials.
#[derive(Debug, Clone, Copy)]
pub struct StoredAppQueueQuota {
    /// Selected app.
    pub app_id: i32,
    /// Original desired revision.
    pub desired_revision: QuotaAmount,
    /// Last successfully applied revision, if any.
    pub applied_revision: Option<QuotaAmount>,
    /// Whether the existing application is configured to run.
    pub enabled: bool,
    /// Original activation state represented by the stored record.
    pub state: ConfigurationState,
    /// Decoded original queue policy with its native defaults applied.
    pub policy: QueuePolicy,
}

/// Review of a SQLite-backed queue change and its actual activation boundary.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AppQueueQuotaPreview {
    /// Selected app.
    pub app_id: i32,
    /// Version required to publish exactly this edit.
    pub expected_revision: QuotaAmount,
    /// Last applied revision from the original application record.
    pub applied_revision: Option<QuotaAmount>,
    /// Current configuration state from the original application record.
    pub configuration_state: ConfigurationState,
    /// Original desired queue settings.
    pub configured: AppQueueQuotaValues,
    /// Validated desired settings if the operator confirms this preview.
    pub desired: AppQueueQuotaValues,
    /// Activation needed for the validated new limit.
    pub effect: AppQueueQuotaEffect,
    /// Actual old owner when its current sample can be taken.
    pub runtime: Option<NorthwardAppQueueSnapshot>,
}

/// Read-only source and current operator capability for editing one app queue.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AppQueueQuotaCatalog {
    /// Selected app.
    pub app_id: i32,
    /// Version used by the original SQL compare-and-swap.
    pub desired_revision: QuotaAmount,
    /// Last applied app version, when known.
    pub applied_revision: Option<QuotaAmount>,
    /// Original application activation state.
    pub configuration_state: ConfigurationState,
    /// Persisted settings with all native defaults and exact integer widths.
    pub configured: AppQueueQuotaValues,
    /// Current session may request a preview.
    pub can_preview: bool,
    /// Current session may write and activate this application queue policy.
    pub can_change: bool,
}

/// Scope effects of changing the persisted queue policy.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum AppQueueQuotaEffect {
    /// The original application worker must be replaced before new limits apply.
    RestartScope,
    /// Save the policy while its application is confirmed disabled.
    SavedDisabled,
    /// Confirm retirement while applying the new disabled configuration.
    RetireScope,
}

impl StoredAppQueueQuota {
    /// Compare the stored revision and validate the exact edited policy.
    pub fn propose(self, edit: AppQueueQuotaEdit) -> NGResult<QueuePolicy> {
        if self.desired_revision != edit.expected_revision {
            return Err(NGError::ConfigurationConflict(
                "Northward app desired revision changed".into(),
            ));
        }
        let desired = edit.patch.apply(self.policy)?;
        if desired == self.policy {
            return Err(NGError::ConfigurationError(
                "The proposed app queue policy does not change".into(),
            ));
        }
        Ok(desired)
    }

    /// Preview the same versioned policy that the original application owner can publish.
    pub fn preview(
        self,
        edit: AppQueueQuotaEdit,
        runtime: Option<NorthwardAppQueueSnapshot>,
    ) -> NGResult<AppQueueQuotaPreview> {
        let desired = self.propose(edit)?;
        Ok(AppQueueQuotaPreview {
            app_id: self.app_id,
            expected_revision: self.desired_revision,
            applied_revision: self.applied_revision,
            configuration_state: self.state,
            configured: self.policy.into(),
            desired: desired.into(),
            effect: if self.enabled {
                AppQueueQuotaEffect::RestartScope
            } else if self.state == ConfigurationState::Disabled && runtime.is_none() {
                AppQueueQuotaEffect::SavedDisabled
            } else {
                AppQueueQuotaEffect::RetireScope
            },
            runtime,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn queue_patch_preserves_exact_old_policy_and_cas() -> NGResult<()> {
        let old = QueuePolicy {
            block_duration: u64::MAX,
            ..QueuePolicy::default()
        };
        let source = StoredAppQueueQuota {
            app_id: 7,
            desired_revision: QuotaAmount(3),
            applied_revision: Some(QuotaAmount(2)),
            enabled: true,
            state: ConfigurationState::Failed,
            policy: old,
        };
        let edit = AppQueueQuotaEdit {
            expected_revision: QuotaAmount(3),
            patch: AppQueueQuotaPatch {
                latest_capacity: Some(QuotaAmount(256)),
                ..Default::default()
            },
        };
        let preview = source.preview(edit, None)?;
        assert_eq!(preview.desired.latest_capacity, QuotaAmount(256));
        assert_eq!(preview.desired.block_duration, QuotaAmount(u64::MAX));
        assert_eq!(preview.effect, AppQueueQuotaEffect::RestartScope);
        assert_eq!(preview.applied_revision, Some(QuotaAmount(2)));
        assert!(matches!(
            source.preview(
                AppQueueQuotaEdit {
                    expected_revision: QuotaAmount(2),
                    ..edit
                },
                None,
            ),
            Err(NGError::ConfigurationConflict(_))
        ));
        assert!(matches!(
            AppQueueQuotaPatch {
                reply_capacity: Some(QuotaAmount(u64::MAX)),
                ..Default::default()
            }
            .apply(old),
            Err(NGError::ConfigurationError(_))
        ));
        assert!(matches!(
            AppQueueQuotaPatch {
                reply_max_bytes: Some(QuotaAmount(1024)),
                ..Default::default()
            }
            .apply(old),
            Err(NGError::ConfigurationError(_))
        ));
        Ok(())
    }
}
