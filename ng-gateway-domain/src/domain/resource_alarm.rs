//! Durable quota alarms derived from measured admission owners.

use super::resource_quota::{
    northward_app_queue::NorthwardAppQueueSnapshot, ExtensionStoreQuotaSnapshot, QuotaAmount,
    QuotaUsage,
};
use crate::{
    domain::resource_quota::web_http_ingress::QuotaManagementSnapshot,
    error::{NGError, NGResult},
};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use uuid::Uuid;

/// Fixed admission-domain kind for the scoped journal and notification labels.
#[derive(Debug, Clone, Copy, Default, Eq, PartialEq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum QuotaAlarmResource {
    /// Northward ExtensionStore work and its selected configuration.
    #[default]
    ExtensionStore,
    /// The independent quota management HTTP owner and its source workspace.
    QuotaManagement,
    /// Delivery admission and retention of northward applications.
    NorthwardAppQueue,
}

impl QuotaAlarmResource {
    /// Fixed name used for the typed API selection and notification series.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::ExtensionStore => "extension_store",
            Self::QuotaManagement => "quota_management",
            Self::NorthwardAppQueue => "northward_app_queue",
        }
    }
}

/// Identity of the policy and journal selected by an alarm operation.
#[derive(Debug, Clone, Copy, Eq, PartialEq, Deserialize, Serialize)]
#[serde(tag = "resource", rename_all = "snake_case")]
pub enum QuotaAlarmScope {
    /// The original gateway-wide ExtensionStore.
    ExtensionStore,
    /// The original independent HTTP admission owner.
    QuotaManagement,
    /// One persisted application. Every installation of its actor has its own owner ID.
    NorthwardAppQueue {
        /// Positive SQLite application identity.
        #[serde(rename = "appId")]
        app_id: i32,
    },
}

impl QuotaAlarmScope {
    /// Validate the joint scope key before using any of its parts.
    pub fn new(resource: QuotaAlarmResource, app_id: Option<i32>) -> NGResult<Self> {
        match (resource, app_id) {
            (QuotaAlarmResource::ExtensionStore, None) => Ok(Self::ExtensionStore),
            (QuotaAlarmResource::QuotaManagement, None) => Ok(Self::QuotaManagement),
            (QuotaAlarmResource::NorthwardAppQueue, Some(app_id)) if app_id > 0 => {
                Ok(Self::NorthwardAppQueue { app_id })
            }
            _ => Err(NGError::ConfigurationError(
                "Invalid quota alarm scope".into(),
            )),
        }
    }

    /// Stable resource kind, without the potentially high-cardinality application identity.
    pub const fn resource(self) -> QuotaAlarmResource {
        match self {
            Self::ExtensionStore => QuotaAlarmResource::ExtensionStore,
            Self::QuotaManagement => QuotaAlarmResource::QuotaManagement,
            Self::NorthwardAppQueue { .. } => QuotaAlarmResource::NorthwardAppQueue,
        }
    }

    /// Return the installed application identity for an application scope.
    pub const fn app_id(self) -> Option<i32> {
        match self {
            Self::NorthwardAppQueue { app_id } => Some(app_id),
            _ => None,
        }
    }
}

/// The exact charged resource evaluated by this alarm.
#[derive(Debug, Clone, Copy, Eq, PartialEq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum QuotaAlarmMetric {
    /// In-flight ExtensionStore operations, including retained original receipts.
    PendingOperations,
    /// Actual request and result reservations.
    ReservedBytes,
    /// New categorical refusals per second from the original owner.
    RefusalsPerSecond,
    /// Oldest observed work without a successful reply handover.
    OwnerProgressAge,
    /// The committed desired policy differs from the actual active original owner.
    DesiredPolicyMismatch,
    /// The original file replacement is prepared or needs persistence confirmation.
    PersistenceUnsettled,
    /// The original selected TOML changed externally while the runtime remains on the old policy.
    ExternalSourceDrift,
    /// New source workspace reservations refused by the independent management owner per second.
    SourceBackingRefusalsPerSecond,
    /// Maximum utilization of the installed ordinary and reply retention limits.
    AppQueueRetentionPressure,
    /// Actual submission refusals per second at the original delivery owner.
    AppQueueRefusalsPerSecond,
    /// Maximum fill of the two installed physical mailboxes.
    AppQueueMailboxPressure,
    /// The observed actor still runs a different revision from the desired app policy.
    AppQueueConfigurationMismatch,
    /// Time without a successful delivery while the app still owns delivery work.
    AppQueueOwnerProgressAge,
}

impl QuotaAlarmMetric {
    /// Identify the original producer allowed to evaluate this signal.
    pub const fn resource(self) -> QuotaAlarmResource {
        match self {
            Self::SourceBackingRefusalsPerSecond => QuotaAlarmResource::QuotaManagement,
            Self::AppQueueRetentionPressure
            | Self::AppQueueRefusalsPerSecond
            | Self::AppQueueMailboxPressure
            | Self::AppQueueConfigurationMismatch
            | Self::AppQueueOwnerProgressAge => QuotaAlarmResource::NorthwardAppQueue,
            Self::PendingOperations
            | Self::ReservedBytes
            | Self::RefusalsPerSecond
            | Self::OwnerProgressAge
            | Self::DesiredPolicyMismatch
            | Self::PersistenceUnsettled
            | Self::ExternalSourceDrift => QuotaAlarmResource::ExtensionStore,
        }
    }

    /// Stable low-cardinality name for notification routing.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::PendingOperations => "pending_operations",
            Self::ReservedBytes => "reserved_bytes",
            Self::RefusalsPerSecond => "refusals_per_second",
            Self::OwnerProgressAge => "owner_progress_age",
            Self::DesiredPolicyMismatch => "desired_policy_mismatch",
            Self::PersistenceUnsettled => "persistence_unsettled",
            Self::ExternalSourceDrift => "external_source_drift",
            Self::SourceBackingRefusalsPerSecond => "source_backing_refusals_per_second",
            Self::AppQueueRetentionPressure => "app_queue_retention_pressure",
            Self::AppQueueRefusalsPerSecond => "app_queue_refusals_per_second",
            Self::AppQueueMailboxPressure => "app_queue_mailbox_pressure",
            Self::AppQueueConfigurationMismatch => "app_queue_configuration_mismatch",
            Self::AppQueueOwnerProgressAge => "app_queue_owner_progress_age",
        }
    }

    /// Stable measurement unit for configuration and display.
    pub const fn unit(self) -> QuotaAlarmUnit {
        match self {
            Self::PendingOperations
            | Self::ReservedBytes
            | Self::AppQueueRetentionPressure
            | Self::AppQueueMailboxPressure => QuotaAlarmUnit::PerMille,
            Self::RefusalsPerSecond
            | Self::SourceBackingRefusalsPerSecond
            | Self::AppQueueRefusalsPerSecond => QuotaAlarmUnit::PerSecond,
            Self::OwnerProgressAge | Self::AppQueueOwnerProgressAge => QuotaAlarmUnit::Milliseconds,
            Self::DesiredPolicyMismatch
            | Self::PersistenceUnsettled
            | Self::ExternalSourceDrift
            | Self::AppQueueConfigurationMismatch => QuotaAlarmUnit::State,
        }
    }

    /// Largest permitted scalar for this exact signal.
    pub const fn maximum_threshold(self) -> u32 {
        match self {
            Self::PendingOperations
            | Self::ReservedBytes
            | Self::AppQueueRetentionPressure
            | Self::AppQueueMailboxPressure => 1_000,
            Self::RefusalsPerSecond
            | Self::SourceBackingRefusalsPerSecond
            | Self::AppQueueRefusalsPerSecond => 100_000,
            Self::OwnerProgressAge | Self::AppQueueOwnerProgressAge => 300_000,
            Self::DesiredPolicyMismatch
            | Self::PersistenceUnsettled
            | Self::ExternalSourceDrift
            | Self::AppQueueConfigurationMismatch => 2,
        }
    }

    fn extension_store_pressure(
        self,
        sample: &ExtensionStoreQuotaSnapshot,
        prior: Option<QuotaAlarmPriorSample>,
        journal: ExtensionStoreAlarmJournalFacts,
    ) -> Option<(u128, u128)> {
        if !sample.accepting {
            return None;
        }
        match self {
            Self::PendingOperations => proportional_use(sample.pending),
            Self::ReservedBytes => proportional_use(sample.bytes),
            Self::RefusalsPerSecond => prior?.refusal_rate(sample.into()),
            Self::OwnerProgressAge if sample.pending.used.0 == 0 => Some((0, 1)),
            Self::OwnerProgressAge => {
                let oldest = sample.oldest_owner_age_ms?.0;
                let stalled = sample
                    .last_successful_handoff_age_ms
                    .map_or(oldest, |last| oldest.min(last.0));
                Some((u128::from(stalled), 1))
            }
            Self::DesiredPolicyMismatch => Some((u128::from(journal.desired_mismatch) * 2, 1)),
            Self::PersistenceUnsettled => Some((u128::from(journal.persistence_unsettled) * 2, 1)),
            Self::ExternalSourceDrift => journal
                .external_source_drift
                .map(|present| (u128::from(present) * 2, 1)),
            _ => None,
        }
    }
}

/// Different signals have different dimensionally accurate operator thresholds.
#[derive(Debug, Clone, Copy, Eq, PartialEq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum QuotaAlarmUnit {
    /// Thousandths of the actual admission limit.
    PerMille,
    /// Events per second, calculated from two coherent original samples.
    PerSecond,
    /// Elapsed time in milliseconds.
    Milliseconds,
    /// An exact present/cleared condition. The two threshold scalars are fixed.
    State,
}

/// The actual singleton configuration journal and live owner, observed before each alarm decision.
#[derive(Clone, Copy)]
pub struct ExtensionStoreAlarmJournalFacts {
    /// An exact persisted desired policy waits for the actual original owner to accept it.
    pub desired_mismatch: bool,
    /// The file replacement is prepared or its durable result remains unconfirmed.
    pub persistence_unsettled: bool,
    /// True drift from a fresh actual input. Absent while reading failed or a coordinated edit owns the scope.
    pub external_source_drift: Option<bool>,
}

/// Minimal previous witness retained only across successful durable observations.
#[derive(Clone, Copy)]
pub struct QuotaAlarmPriorSample {
    owner_id: Uuid,
    uptime_ms: QuotaAmount,
    refusals: QuotaAmount,
    /// App handoffs at a sample with a usable progress reading.
    app_progress_handoffs: Option<QuotaAmount>,
}

impl From<&ExtensionStoreQuotaSnapshot> for QuotaAlarmPriorSample {
    fn from(value: &ExtensionStoreQuotaSnapshot) -> Self {
        Self {
            owner_id: value.owner_id,
            uptime_ms: value.owner_uptime_ms,
            refusals: value.refusals_total,
            app_progress_handoffs: None,
        }
    }
}

impl From<&QuotaManagementSnapshot> for QuotaAlarmPriorSample {
    fn from(value: &QuotaManagementSnapshot) -> Self {
        Self {
            owner_id: value.ingress.owner_id,
            uptime_ms: value.owner_uptime_ms,
            refusals: value.refused_source_backing,
            app_progress_handoffs: None,
        }
    }
}

impl QuotaAlarmPriorSample {
    /// Reconstitute a checked previous witness from the same persisted app and monitor.
    pub fn new(
        owner_id: Uuid,
        uptime_ms: QuotaAmount,
        refusals: QuotaAmount,
        app_progress_handoffs: Option<QuotaAmount>,
    ) -> Self {
        Self {
            owner_id,
            uptime_ms,
            refusals,
            app_progress_handoffs,
        }
    }

    fn refusal_rate(self, current: Self) -> Option<(u128, u128)> {
        if self.owner_id != current.owner_id || current.refusals.0 == u64::MAX {
            return None;
        }
        let elapsed = current.uptime_ms.0.checked_sub(self.uptime_ms.0)?;
        let refused = current.refusals.0.checked_sub(self.refusals.0)?;
        (elapsed != 0).then_some((u128::from(refused) * 1000, u128::from(elapsed)))
    }
}

fn proportional_use(usage: QuotaUsage) -> Option<(u128, u128)> {
    (usage.limit.0 != 0).then_some((u128::from(usage.used.0) * 1000, u128::from(usage.limit.0)))
}

/// The operator-visible alarm severity.
#[derive(Debug, Clone, Copy, Eq, PartialEq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum QuotaAlarmSeverity {
    /// Sustained elevated use.
    Warning,
    /// Sustained use near the admission boundary.
    Critical,
}

/// Persisted configuration for exactly one metric and severity.
#[derive(Debug, Clone, Eq, PartialEq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct QuotaAlarmRule {
    /// Stable identity of this metric and severity.
    pub id: i32,
    /// Revision of the rule used for future observations.
    pub revision: QuotaAmount,
    /// Exact owning admission domain.
    #[serde(flatten)]
    pub scope: QuotaAlarmScope,
    /// Actual measurement being evaluated.
    pub metric: QuotaAlarmMetric,
    /// Severity of resulting alarms.
    pub severity: QuotaAlarmSeverity,
    /// Immutable threshold unit associated with the selected signal.
    pub threshold_unit: QuotaAlarmUnit,
    /// Immutable upper bound for this signal's threshold fields.
    pub maximum_threshold: u32,
    /// Whether this rule monitors new pressure. Admission limits are independent.
    pub enabled: bool,
    /// Sustained pressure must reach this value in threshold_unit.
    pub high_threshold: u32,
    /// Recovery requires pressure below this value in threshold_unit.
    pub clear_threshold: u32,
    /// Minimum duration of observed pressure in the same owner, in milliseconds.
    pub fire_after_ms: QuotaAmount,
    /// Minimum low-use duration with actual new business progress.
    pub recover_after_ms: QuotaAmount,
}

impl QuotaAlarmRule {
    /// Reject inverted thresholds and unbounded or ambiguous observation windows.
    pub fn validate(&self) -> NGResult<()> {
        if self.id <= 0
            || self.revision.0 == 0
            || self.scope.resource() != self.metric.resource()
            || self.scope.app_id().is_some_and(|id| id <= 0)
            || self.threshold_unit != self.metric.unit()
            || self.maximum_threshold != self.metric.maximum_threshold()
            || !(2..=self.maximum_threshold).contains(&self.high_threshold)
            || !(1..self.high_threshold).contains(&self.clear_threshold)
            || !(1000..=3_600_000).contains(&self.fire_after_ms.0)
            || !(1000..=3_600_000).contains(&self.recover_after_ms.0)
        {
            return Err(NGError::ConfigurationError(
                "Invalid quota alarm thresholds or observation windows".into(),
            ));
        }
        Ok(())
    }
}

/// Update one existing rule from the version the operator reviewed.
#[derive(Debug, Clone, Copy, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct QuotaAlarmRuleEdit {
    /// Stable rule identity, whose metric and severity remain fixed.
    pub rule_id: i32,
    /// Required current version.
    pub expected_revision: QuotaAmount,
    /// Whether new observations enter this rule.
    pub enabled: bool,
    /// High threshold in the original metric's immutable unit.
    pub high_threshold: u32,
    /// Strict low threshold required for recovery.
    pub clear_threshold: u32,
    /// Minimum high-pressure duration.
    pub fire_after_ms: QuotaAmount,
    /// Minimum low-pressure duration with new business progress.
    pub recover_after_ms: QuotaAmount,
}

impl QuotaAlarmRuleEdit {
    /// Preserve metric identity and reject stale intent before any durable replacement.
    pub fn edit(self, current: &QuotaAlarmRule) -> NGResult<QuotaAlarmRule> {
        if self.rule_id != current.id || self.expected_revision != current.revision {
            return Err(NGError::ConfigurationConflict(
                "Quota alarm rule revision changed".into(),
            ));
        }
        let mut next = QuotaAlarmRule {
            enabled: self.enabled,
            high_threshold: self.high_threshold,
            clear_threshold: self.clear_threshold,
            fire_after_ms: self.fire_after_ms,
            recover_after_ms: self.recover_after_ms,
            ..current.clone()
        };
        if next != *current {
            next.revision = QuotaAmount(
                next.revision
                    .0
                    .checked_add(1)
                    .filter(|value| i64::try_from(*value).is_ok())
                    .ok_or_else(|| {
                        NGError::InvalidStateError("Alarm rule revision exhausted".into())
                    })?,
            );
        }
        next.validate()?;
        Ok(next)
    }
}

/// Exact alarm phase. A change of rule or owner is separate from verified recovery.
#[derive(Debug, Clone, Copy, Eq, PartialEq, Deserialize, Serialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum QuotaAlarmPhase {
    /// Pressure is present but has not persisted long enough to fire.
    Pending,
    /// The triggering window elapsed and pressure remained.
    Firing,
    /// An operator acknowledged the issue; recovery is still evaluated independently.
    Acknowledged,
    /// The same owner demonstrated a low-pressure window and new successful business work.
    Recovered,
    /// The high threshold stopped holding before the pending alarm could fire.
    Transient,
    /// The sampled owner changed before this alarm could prove recovery.
    OwnerChanged,
    /// An operator changed the rule version before this alarm could prove recovery.
    RuleChanged,
    /// An application was confirmed disabled or deleted while the alarm was active.
    ScopeRetired,
}

impl QuotaAlarmPhase {
    /// An active alarm retains its slot and cannot be aged out to make room.
    pub fn is_active(self) -> bool {
        matches!(self, Self::Pending | Self::Firing | Self::Acknowledged)
    }
}

/// Beginning of a low-use window in the same monotonic owner lifetime.
#[derive(Debug, Clone, Copy, Eq, PartialEq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct QuotaAlarmRecoveryWindow {
    /// Actual uptime of the original owner when the low observation began.
    pub started_at_uptime_ms: QuotaAmount,
    /// Successful handoffs before the low-use evidence that can establish recovery.
    pub successful_handoffs_at_start: QuotaAmount,
}

/// One durable history record, tied to the original runtime and rule.
#[derive(Debug, Clone, Eq, PartialEq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct QuotaAlarm {
    /// Stable server-assigned identity.
    pub id: Uuid,
    /// Original rule identity.
    pub rule_id: i32,
    /// Exact rule revision evaluated when the alarm opened.
    pub rule_revision: QuotaAmount,
    /// Runtime owner whose activity established the alarm.
    pub owner_id: Uuid,
    /// Current durable alarm phase.
    pub phase: QuotaAlarmPhase,
    /// Monotonic uptime at the first observed high condition.
    pub pressure_started_at_uptime_ms: QuotaAmount,
    /// Low-use recovery facts, preserved through management retries.
    pub recovery: Option<QuotaAlarmRecoveryWindow>,
    /// Actual cumulative successful handovers that witnessed recovery, if proven.
    pub recovered_with_successful_handoffs: Option<QuotaAmount>,
    /// Last persisted transition's wall clock for audit display.
    pub updated_at: DateTime<Utc>,
    /// Wall clock of the first high sample.
    pub opened_at: DateTime<Utc>,
    /// Operator who acknowledged this active alarm.
    pub acknowledged_by: Option<i32>,
    /// Optional notification silence expiration; does not affect measurement or phase.
    pub silenced_until: Option<DateTime<Utc>>,
}

/// Acknowledgement or a bounded, absolute silence for an active alarm.
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct QuotaAlarmAction {
    /// Whether to acknowledge the currently firing alarm.
    pub acknowledge: bool,
    /// An explicit UTC expiry; a retry never extends the same requested deadline.
    pub silence_until: Option<DateTime<Utc>>,
    /// Bounded operator reason kept only in authorized audit history.
    pub reason: String,
}

impl QuotaAlarmAction {
    /// Enforce an actual operation, a bounded reason and a silence of at most 24 hours.
    pub fn validate(&self, now: DateTime<Utc>) -> NGResult<()> {
        let reason = self.reason.trim();
        if !(self.acknowledge || self.silence_until.is_some())
            || reason.is_empty()
            || reason.len() > 256
            || reason.chars().any(char::is_control)
            || self.silence_until.is_some_and(|deadline| {
                let duration = deadline.signed_duration_since(now).num_milliseconds();
                !(1..=86_400_000).contains(&duration)
            })
        {
            return Err(NGError::ConfigurationError(
                "Alarm action requires a bounded reason and a valid expiry within 24 hours".into(),
            ));
        }
        Ok(())
    }
}

/// Notification facts from one committed rule observation.
#[derive(Debug, Clone, Copy)]
pub struct QuotaAlarmNotification {
    /// One of the fixed original durable rules.
    pub rule_id: i32,
    /// Signal identified by this rule.
    pub metric: QuotaAlarmMetric,
    /// Original configured rule severity.
    pub severity: QuotaAlarmSeverity,
    /// The durable phase is firing or acknowledged.
    pub firing: bool,
    /// This firing rule currently has a live silence interval.
    pub silenced: bool,
}

/// Bounded process-level alert signal for one application queue metric and severity.
#[derive(Debug, Clone, Copy)]
pub struct AppQuotaAlarmNotification {
    /// The fixed signal, shared by all applications evaluated by this process.
    pub metric: QuotaAlarmMetric,
    /// Severity of the matching rules.
    pub severity: QuotaAlarmSeverity,
    /// At least one fresh durable application alarm in the group is firing.
    pub firing: bool,
    /// Every fresh firing alarm in the group has an active silence.
    pub silenced: bool,
}

impl QuotaAlarmSeverity {
    /// Stable severity label consumed by the configured external route.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Warning => "warning",
            Self::Critical => "critical",
        }
    }
}

/// Health of the independent alarm sampling path.
#[derive(Debug, Clone, Copy, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct QuotaAlarmHealth {
    /// Last sample whose corresponding journal transaction reached a terminal commit.
    pub sampled_at: Option<DateTime<Utc>>,
    /// Monotonic age of that sample within this monitoring task.
    pub sample_age_ms: Option<QuotaAmount>,
    /// Whether a current durable sample is available.
    pub current: bool,
    /// The last observation was lost because its persistence path failed.
    pub persistence_unavailable: bool,
    /// New history was refused at the actual bounded retention size.
    pub history_saturated: bool,
    /// The monitor has successfully read the selected source in its most recent sample.
    pub source_available: bool,
}

/// Authorized current alarm and recent history readback.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct QuotaAlarmView {
    /// Active rules and recent persisted alarm history, bounded by the reader.
    pub alarms: Vec<QuotaAlarm>,
    /// Current alarm sampling state, independent of the business store's occupancy.
    pub health: QuotaAlarmHealth,
    /// Live authority to update rules, acknowledge or silence an active alarm.
    pub can_manage: bool,
    /// Live authority to read individual events and operator reasons.
    pub can_audit: bool,
}

/// A deleted application with retained alarm or rule history.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ArchivedAppAlarmScope {
    /// Original application identity retained by its rules.
    pub app_id: i32,
    /// Most recent alarm opening in this scope, when the journal contains an alarm.
    pub last_alarm_opened_at: Option<DateTime<Utc>>,
}

/// One bounded selection page in descending order of original application identity.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ArchivedAppAlarmPage {
    /// Distinct archived application scopes.
    pub scopes: Vec<ArchivedAppAlarmScope>,
    /// Exclusive application ID bound for the next page.
    pub next_before_app_id: Option<i32>,
}

/// A monotonic reference for app observations made by one sampler incarnation.
#[derive(Debug, Clone, Copy)]
pub struct AppAlarmClock {
    /// Changes when the original alarm sampling process starts again.
    pub id: Uuid,
    /// Elapsed milliseconds on this sampler's monotonic clock.
    pub elapsed_ms: u64,
    /// Whether the most recent application alarm transaction failed.
    pub persistence_unavailable: bool,
}

impl AppAlarmClock {
    /// Continuity and public health use the same bound for application samples.
    pub const MAX_AGE_MS: u64 = 3_000;
}

/// Exact ordered alarm event for authorized audit readers.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct QuotaAlarmEvent {
    /// Monotonic SQLite event sequence within this journal.
    pub sequence: QuotaAmount,
    /// UTC time when the action or observation was durably recorded.
    pub recorded_at_ms: QuotaAmount,
    /// Typed observer or operator facts captured by the durable journal.
    pub event: Value,
}

/// Evidence from a verified original alarm owner for one rule evaluation.
#[derive(Clone, Copy)]
pub struct QuotaAlarmEvidence {
    /// The resource whose actual work provided these facts.
    pub scope: QuotaAlarmScope,
    /// Exact original owner incarnation.
    pub owner_id: Uuid,
    /// Monotonic uptime observed in that owner.
    pub owner_uptime_ms: QuotaAmount,
    /// Wall clock attached to actual observation.
    pub sampled_at: DateTime<Utc>,
    /// Whether a usable previous observation stayed within the continuity window.
    pub continuous: bool,
    /// Measured signal numerator and positive scale, when this owner exposes it.
    pub pressure: Option<(u128, u128)>,
    /// Drain fences any claim of restored business.
    pub draining: bool,
    /// Original completed successful business handoffs.
    pub successful_handoffs: QuotaAmount,
    /// At least one original handoff was observed by this producer.
    pub has_handoff_witness: bool,
    /// A fresh prior count permits the handoff that lowered the age to qualify for recovery.
    handoffs_before_low_sample: Option<QuotaAmount>,
}

impl QuotaAlarmEvidence {
    /// Read the original ExtensionStore signal and handoff facts.
    pub fn extension_store(
        rule: &QuotaAlarmRule,
        sample: &ExtensionStoreQuotaSnapshot,
        prior: Option<QuotaAlarmPriorSample>,
        journal: ExtensionStoreAlarmJournalFacts,
    ) -> Self {
        Self {
            scope: QuotaAlarmScope::ExtensionStore,
            owner_id: sample.owner_id,
            owner_uptime_ms: sample.owner_uptime_ms,
            sampled_at: sample.sampled_at,
            continuous: prior.is_some(),
            pressure: rule.metric.extension_store_pressure(sample, prior, journal),
            draining: sample.draining,
            successful_handoffs: sample.successful_handoffs,
            has_handoff_witness: sample.last_successful_handoff_age_ms.is_some(),
            handoffs_before_low_sample: None,
        }
    }

    /// Read only paid source-workspace refusals and completed management replies from this owner.
    pub fn quota_management(
        sample: &QuotaManagementSnapshot,
        prior: Option<QuotaAlarmPriorSample>,
    ) -> Self {
        let accepting = sample.ingress.accepting;
        let pressure = if accepting {
            prior.and_then(|previous| previous.refusal_rate(sample.into()))
        } else {
            None
        };
        Self {
            scope: QuotaAlarmScope::QuotaManagement,
            owner_id: sample.ingress.owner_id,
            owner_uptime_ms: sample.owner_uptime_ms,
            sampled_at: sample.ingress.sampled_at,
            continuous: pressure.is_some(),
            pressure,
            draining: !accepting,
            successful_handoffs: sample.successful_source_handoffs,
            has_handoff_witness: sample.successful_source_handoffs.0 > 0,
            handoffs_before_low_sample: None,
        }
    }

    /// Use the same admitted counts and protocol completions as the app's running view.
    pub fn app_queue(
        rule: &QuotaAlarmRule,
        sample: &NorthwardAppQueueSnapshot,
        prior: Option<QuotaAlarmPriorSample>,
        desired_revision: QuotaAmount,
        refusals: QuotaAmount,
    ) -> Self {
        let prior = prior.filter(|previous| {
            previous.owner_id == sample.owner_id && previous.uptime_ms.0 < sample.owner_uptime_ms.0
        });
        let pressure = match rule.metric {
            QuotaAlarmMetric::AppQueueConfigurationMismatch => Some((
                u128::from(sample.configuration_revision != desired_revision) * 2,
                1,
            )),
            _ if !sample.accepting => None,
            QuotaAlarmMetric::AppQueueRetentionPressure => [
                sample.retention.latest_slots,
                sample.retention.ordinary_events,
                sample.retention.ordinary_bytes,
                sample.retention.reply_slots,
                sample.retention.reply_bytes,
            ]
            .into_iter()
            .filter_map(proportional_use)
            .map(|(used, scale)| used / scale)
            .max()
            .map(|value| (value, 1)),
            QuotaAlarmMetric::AppQueueMailboxPressure => {
                [sample.ordinary_mailbox, sample.reply_mailbox]
                    .into_iter()
                    .filter(|usage| usage.limit.0 != 0)
                    .map(|usage| u128::from(usage.occupied.0) * 1000 / u128::from(usage.limit.0))
                    .max()
                    .map(|value| (value, 1))
            }
            QuotaAlarmMetric::AppQueueRefusalsPerSecond => prior.and_then(|previous| {
                previous.refusal_rate(QuotaAlarmPriorSample::new(
                    sample.owner_id,
                    sample.owner_uptime_ms,
                    refusals,
                    None,
                ))
            }),
            QuotaAlarmMetric::AppQueueOwnerProgressAge => sample
                .progress
                .no_progress_pressure()
                .map(|age| (u128::from(age.0), 1)),
            _ => None,
        };
        let (continuous, handoffs_before_low_sample) =
            if rule.metric == QuotaAlarmMetric::AppQueueOwnerProgressAge {
                let handoffs = prior.and_then(|previous| previous.app_progress_handoffs);
                (handoffs.is_some(), handoffs)
            } else {
                (prior.is_some(), None)
            };
        Self {
            scope: QuotaAlarmScope::NorthwardAppQueue {
                app_id: sample.app_id,
            },
            owner_id: sample.owner_id,
            owner_uptime_ms: sample.owner_uptime_ms,
            sampled_at: sample.sampled_at,
            continuous,
            pressure,
            draining: !sample.accepting || !sample.connected,
            successful_handoffs: sample.progress.completions.total(),
            has_handoff_witness: sample.progress.last_completion_age_ms.is_some(),
            handoffs_before_low_sample,
        }
    }
}

impl QuotaAlarm {
    /// Begin the original pending transition from a verified measured owner.
    pub fn open(rule: &QuotaAlarmRule, sample: QuotaAlarmEvidence) -> Option<Self> {
        let (measured, scale) = sample.pressure.filter(|(_, scale)| *scale != 0)?;
        if !rule.enabled
            || rule.scope != sample.scope
            || measured / scale < u128::from(rule.high_threshold)
        {
            return None;
        }
        Some(Self {
            id: Uuid::new_v4(),
            rule_id: rule.id,
            rule_revision: rule.revision,
            owner_id: sample.owner_id,
            phase: QuotaAlarmPhase::Pending,
            pressure_started_at_uptime_ms: sample.owner_uptime_ms,
            recovery: None,
            recovered_with_successful_handoffs: None,
            updated_at: sample.sampled_at,
            opened_at: sample.sampled_at,
            acknowledged_by: None,
            silenced_until: None,
        })
    }

    /// Advance the exact same lifecycle using the owning producer's observed facts.
    pub fn observe(&mut self, rule: &QuotaAlarmRule, sample: QuotaAlarmEvidence) -> bool {
        if !self.phase.is_active() || self.rule_id != rule.id || rule.scope != sample.scope {
            return false;
        }
        if self.rule_revision != rule.revision || !rule.enabled {
            return self.enter(QuotaAlarmPhase::RuleChanged, sample.sampled_at);
        }
        if self.owner_id != sample.owner_id {
            return self.enter(QuotaAlarmPhase::OwnerChanged, sample.sampled_at);
        }
        let Some((measured, scale)) = sample.pressure.filter(|(_, scale)| *scale != 0) else {
            if self.phase == QuotaAlarmPhase::Pending
                && self.pressure_started_at_uptime_ms != sample.owner_uptime_ms
            {
                self.pressure_started_at_uptime_ms = sample.owner_uptime_ms;
                return true;
            }
            return self.clear_recovery();
        };
        let uptime = sample.owner_uptime_ms.0;
        if uptime < self.pressure_started_at_uptime_ms.0 {
            return false;
        }
        let level = measured / scale;
        if self.phase == QuotaAlarmPhase::Pending {
            let high = u128::from(rule.high_threshold);
            if level < high {
                return self.enter(QuotaAlarmPhase::Transient, sample.sampled_at);
            }
            if !sample.continuous {
                self.pressure_started_at_uptime_ms = sample.owner_uptime_ms;
                return true;
            }
            let observed_high = u128::from(uptime - self.pressure_started_at_uptime_ms.0);
            // A real handoff between samples can reset the age even if both samples
            // exceed the threshold. Bound the high window by this uninterrupted stall.
            let sustained_high = if rule.metric == QuotaAlarmMetric::AppQueueOwnerProgressAge {
                observed_high.min(level - high)
            } else {
                observed_high
            };
            if sustained_high >= u128::from(rule.fire_after_ms.0) {
                return self.enter(QuotaAlarmPhase::Firing, sample.sampled_at);
            }
            return false;
        }
        if level >= u128::from(rule.clear_threshold) || sample.draining {
            return self.clear_recovery();
        }
        if !sample.continuous {
            self.recovery = None;
        }
        let Some(window) = self.recovery else {
            self.recovery = Some(QuotaAlarmRecoveryWindow {
                started_at_uptime_ms: sample.owner_uptime_ms,
                successful_handoffs_at_start: sample
                    .handoffs_before_low_sample
                    .unwrap_or(sample.successful_handoffs),
            });
            return true;
        };
        if uptime.saturating_sub(window.started_at_uptime_ms.0) >= rule.recover_after_ms.0
            && sample.successful_handoffs.0 > window.successful_handoffs_at_start.0
            && sample.has_handoff_witness
        {
            self.recovered_with_successful_handoffs = Some(sample.successful_handoffs);
            return self.enter(QuotaAlarmPhase::Recovered, sample.sampled_at);
        }
        false
    }

    /// Record the retirement of a confirmed disabled or deleted application.
    pub fn retire_scope(&mut self, at: DateTime<Utc>) -> bool {
        if !self.phase.is_active() {
            return false;
        }
        self.recovery = None;
        self.enter(QuotaAlarmPhase::ScopeRetired, at)
    }

    fn enter(&mut self, phase: QuotaAlarmPhase, at: DateTime<Utc>) -> bool {
        self.phase = phase;
        self.updated_at = self.updated_at.max(at);
        true
    }

    fn clear_recovery(&mut self) -> bool {
        self.recovery.take().is_some()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeDelta;

    fn progress_rule() -> QuotaAlarmRule {
        let metric = QuotaAlarmMetric::AppQueueOwnerProgressAge;
        QuotaAlarmRule {
            id: 11,
            revision: QuotaAmount(1),
            scope: QuotaAlarmScope::NorthwardAppQueue { app_id: 1 },
            metric,
            severity: QuotaAlarmSeverity::Warning,
            threshold_unit: metric.unit(),
            maximum_threshold: metric.maximum_threshold(),
            enabled: true,
            high_threshold: 2_000,
            clear_threshold: 1_000,
            fire_after_ms: QuotaAmount(1_000),
            recover_after_ms: QuotaAmount(1_000),
        }
    }

    fn observation(
        owner_id: Uuid,
        uptime_ms: u64,
        age_ms: Option<u64>,
        handoffs: u64,
        previous_handoffs: Option<u64>,
    ) -> QuotaAlarmEvidence {
        QuotaAlarmEvidence {
            scope: QuotaAlarmScope::NorthwardAppQueue { app_id: 1 },
            owner_id,
            owner_uptime_ms: QuotaAmount(uptime_ms),
            sampled_at: DateTime::UNIX_EPOCH + TimeDelta::milliseconds(uptime_ms as i64),
            continuous: previous_handoffs.is_some(),
            pressure: age_ms.map(|age| (u128::from(age), 1)),
            draining: false,
            successful_handoffs: QuotaAmount(handoffs),
            has_handoff_witness: handoffs > 0,
            handoffs_before_low_sample: previous_handoffs.map(QuotaAmount),
        }
    }

    #[test]
    fn app_progress_alarm_waits_for_observed_and_actual_sustained_age() {
        let rule = progress_rule();
        let owner = Uuid::new_v4();
        let sample =
            |uptime, age, handoffs, previous| observation(owner, uptime, age, handoffs, previous);
        assert!(QuotaAlarm::open(&rule, sample(100, Some(0), 0, None)).is_none());
        assert!(QuotaAlarm::open(&rule, sample(4_999, None, 0, None)).is_none());
        assert!(QuotaAlarm::open(&rule, sample(4_999, Some(1_999), 0, None)).is_none());
        let mut alarm = QuotaAlarm::open(&rule, sample(5_000, Some(2_000), 0, Some(0)))
            .expect("exact high threshold");
        assert!(!alarm.observe(&rule, sample(6_050, Some(2_050), 1, Some(0))));
        assert_eq!(alarm.phase, QuotaAlarmPhase::Pending);
        assert!(alarm.observe(&rule, sample(6_100, None, 1, Some(1))));
        assert!(alarm.observe(&rule, sample(7_200, Some(3_200), 1, None)));
        assert!(!alarm.observe(&rule, sample(8_199, Some(4_199), 1, Some(1))));
        assert!(alarm.observe(&rule, sample(8_200, Some(4_200), 1, Some(1))));
        assert_eq!(alarm.phase, QuotaAlarmPhase::Firing);
    }

    #[test]
    fn app_progress_alarm_requires_fresh_same_owner_handoff_for_recovery() {
        let rule = progress_rule();
        let owner = Uuid::new_v4();
        let sample =
            |uptime, age, handoffs, previous| observation(owner, uptime, age, handoffs, previous);
        let mut alarm = QuotaAlarm::open(&rule, sample(2_000, Some(2_000), 5, Some(5)))
            .expect("pending app stall");
        assert!(alarm.observe(&rule, sample(3_000, Some(3_000), 5, Some(5))));
        assert!(alarm.observe(&rule, sample(4_000, Some(0), 5, Some(5))));
        assert!(!alarm.observe(&rule, sample(5_000, Some(0), 5, Some(5))));
        assert_eq!(alarm.phase, QuotaAlarmPhase::Firing);
        assert!(alarm.observe(&rule, sample(6_000, None, 5, Some(5))));
        assert!(alarm.recovery.is_none());
        assert!(alarm.observe(&rule, sample(7_000, Some(0), 6, None)));
        assert!(!alarm.observe(&rule, sample(8_000, Some(0), 6, Some(6))));
        assert_eq!(alarm.phase, QuotaAlarmPhase::Firing);
        assert!(alarm.observe(&rule, sample(9_000, Some(2_000), 6, Some(6))));

        let mut replaced = alarm.clone();
        assert!(replaced.observe(&rule, observation(Uuid::new_v4(), 100, Some(0), 20, None)));
        assert_eq!(replaced.phase, QuotaAlarmPhase::OwnerChanged);
        assert_eq!(replaced.recovered_with_successful_handoffs, None);

        assert!(alarm.observe(&rule, sample(10_000, Some(0), 7, Some(6))));
        assert!(!alarm.observe(&rule, sample(10_999, Some(0), 7, Some(7))));
        assert!(alarm.observe(&rule, sample(11_000, Some(0), 7, Some(7))));
        assert_eq!(alarm.phase, QuotaAlarmPhase::Recovered);
        assert_eq!(
            alarm.recovered_with_successful_handoffs,
            Some(QuotaAmount(7))
        );
    }
}
