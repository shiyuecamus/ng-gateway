use super::resource_quota::NorthwardEventsQuotaSnapshot;
use crate::domain::resource_quota::southward_retained_state::SouthwardRetainedStateQuotaSnapshot;
use ng_gateway_error::NGError;
use serde::{Deserialize, Serialize};
use tracing::Level as TracingLevel;
use validator::{Validate, ValidationError};

/// Log level DTO used by gateway APIs.
///
/// # Notes
/// - Serialized as upper-case strings (`"INFO"`, `"DEBUG"`...).
/// - This type is intentionally **API-facing** (DTO). Runtime filtering/FFI mapping lives in
///   `ng-gateway-common::log`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "UPPERCASE")]
pub enum LogLevel {
    Error,
    Warn,
    Info,
    Debug,
    Trace,
}

/// Stable driver/FFI mapping:
/// - 0=ERROR, 1=WARN, 2=INFO, 3=DEBUG, 4=TRACE
impl From<LogLevel> for u8 {
    #[inline]
    fn from(level: LogLevel) -> Self {
        match level {
            LogLevel::Error => 0,
            LogLevel::Warn => 1,
            LogLevel::Info => 2,
            LogLevel::Debug => 3,
            LogLevel::Trace => 4,
        }
    }
}

/// Infallible mapping from u8 to LogLevel.
///
/// Unknown values fall back to TRACE (most permissive).
impl From<u8> for LogLevel {
    #[inline]
    fn from(v: u8) -> Self {
        match v {
            0 => LogLevel::Error,
            1 => LogLevel::Warn,
            2 => LogLevel::Info,
            3 => LogLevel::Debug,
            _ => LogLevel::Trace,
        }
    }
}

impl From<TracingLevel> for LogLevel {
    #[inline]
    fn from(level: TracingLevel) -> Self {
        Self::from(&level)
    }
}

impl From<&TracingLevel> for LogLevel {
    #[inline]
    fn from(level: &TracingLevel) -> Self {
        match *level {
            TracingLevel::ERROR => LogLevel::Error,
            TracingLevel::WARN => LogLevel::Warn,
            TracingLevel::INFO => LogLevel::Info,
            TracingLevel::DEBUG => LogLevel::Debug,
            TracingLevel::TRACE => LogLevel::Trace,
        }
    }
}

impl From<LogLevel> for TracingLevel {
    #[inline]
    fn from(level: LogLevel) -> Self {
        match level {
            LogLevel::Error => TracingLevel::ERROR,
            LogLevel::Warn => TracingLevel::WARN,
            LogLevel::Info => TracingLevel::INFO,
            LogLevel::Debug => TracingLevel::DEBUG,
            LogLevel::Trace => TracingLevel::TRACE,
        }
    }
}

/// TTL range description for UI validation.
#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TtlRange {
    pub min_ms: u64,
    pub max_ms: u64,
    pub default_ms: u64,
}

/// Global log level view (baseline + effective).
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GlobalLogLevelView {
    /// Host baseline level (what the system is set to).
    pub baseline: LogLevel,
    /// Effective global level (baseline + any global overrides).
    pub effective: LogLevel,
    /// TTL policy for all override scopes (channel/app/...).
    pub override_ttl: TtlRange,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SetGlobalLogLevelRequest {
    pub level: LogLevel,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ChannelLogOverrideView {
    pub level: LogLevel,
    /// TTL in ms used when setting this override. Enables accurate countdown progress in UI.
    pub ttl_ms: u64,
    pub expires_at_ms: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ChannelLogLevelView {
    pub channel_id: i32,
    pub effective: LogLevel,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub r#override: Option<ChannelLogOverrideView>,
    pub ttl: TtlRange,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SetChannelLogLevelRequest {
    pub level: LogLevel,
    #[serde(default)]
    pub ttl_ms: Option<u64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AppLogOverrideView {
    pub level: LogLevel,
    /// TTL in ms used when setting this override. Enables accurate countdown progress in UI.
    pub ttl_ms: u64,
    pub expires_at_ms: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AppLogLevelView {
    pub app_id: i32,
    pub effective: LogLevel,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub r#override: Option<AppLogOverrideView>,
    pub ttl: TtlRange,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SetAppLogLevelRequest {
    pub level: LogLevel,
    #[serde(default)]
    pub ttl_ms: Option<u64>,
}

/// Log file information for listing.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LogFileInfo {
    pub name: String,
    pub size: u64,
    pub modified_at: i64,
}

/// Response for listing log files.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LogFilesListResponse {
    pub files: Vec<LogFileInfo>,
}

/// Request for downloading log files.
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DownloadLogFilesRequest {
    pub files: Vec<String>,
}

/// Request for cleaning up log files by policy.
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CleanupLogFilesRequest {
    /// If true, only returns the deletion plan without deleting anything.
    #[serde(default)]
    pub dry_run: bool,
}

/// Response for log cleanup.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CleanupLogFilesResponse {
    pub deleted: Vec<LogFileInfo>,
    pub freed_bytes: u64,
    /// Files that were kept because they look active / unsafe to delete.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub protected_active: Vec<String>,
}

/// System settings domain for runtime tuning.
///
/// # Notes
/// - Serialized as `snake_case` to match REST paths like `/system/settings/{domain}`.
/// - This is **API-facing** and should remain stable across internal refactors.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SystemSettingsDomain {
    Collector,
    Northward,
    Southward,
    LoggingControl,
    LoggingOutput,
    LoggingCleanup,
    Metrics,
}

/// Where a setting's effective value comes from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SettingValueSource {
    Default,
    File,
    Env,
}

/// A single setting field view (value + provenance).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SettingField<T> {
    pub value: T,
    pub source: SettingValueSource,
    /// Whether this field is controlled by an env var override.
    ///
    /// If true, UI should treat the field as read-only and surface the derived env key.
    pub env_overridden: bool,
    /// Derived env key for this field (e.g. `NG__GENERAL__COLLECTOR__COLLECTION_TIMEOUT_MS`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub env_key: Option<String>,
}

/// Strongly-typed key for runtime-editable settings (no magic strings).
///
/// # Scope (phase 1)
/// Only includes collector keys required by the initial rollout.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RuntimeSettingKey {
    GeneralCollectorCollectionTimeoutMs,
    GeneralCollectorMaxConcurrentCollections,
    GeneralCollectorRetryPolicyMaxAttempts,
    GeneralCollectorRetryPolicyInitialIntervalMs,
    GeneralCollectorRetryPolicyMaxIntervalMs,
    GeneralCollectorRetryPolicyRandomizationFactor,
    GeneralCollectorRetryPolicyMultiplier,
    GeneralCollectorRetryPolicyMaxElapsedTimeMs,
    GeneralNorthwardQueueCapacity,
    LoggingControlOverrideDefaultTtlMs,
    LoggingControlOverrideMinTtlMs,
    LoggingControlOverrideMaxTtlMs,
    LoggingControlOverrideCleanupIntervalMs,
    LoggingControlIngestQueueCapacity,
    LoggingOutputFormat,
    LoggingOutputIncludeSpanFields,
    LoggingOutputFileEnabled,
    LoggingOutputFileDir,
    LoggingOutputFileRotationMode,
    LoggingOutputFileRotationTime,
    LoggingOutputFileRotationSizeMb,
    LoggingOutputFileRotationMaxFiles,
    LoggingOutputFileRetentionMaxDays,
    LoggingOutputFileRetentionMaxTotalSizeMb,
    LoggingCleanupEnabled,
    LoggingCleanupIntervalMs,
    GeneralSouthwardStartTimeoutMs,
    GeneralNorthwardStartTimeoutMs,
    GeneralSouthwardSnapshotGcIntervalMs,
    GeneralSouthwardSnapshotGcWorkers,
    GeneralSouthwardMaxDevicesPerSnapshotTick,
}

/// Apply impact semantics returned to callers.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "type")]
pub enum SystemSettingsImpact {
    HotApply,
    RestartComponent { components: Vec<String> },
    RestartProcess,
}

/// Result of a single domain `PATCH` call (apply + persist + impact).
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ApplySystemSettingsResult {
    pub applied: bool,
    pub persisted: bool,
    pub domain: SystemSettingsDomain,
    pub changed_keys: Vec<RuntimeSettingKey>,
    pub blocked_by_env: Vec<RuntimeSettingKey>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub persistence_warning: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub runtime_warning: Option<String>,
    pub impact: SystemSettingsImpact,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub restart_targets: Vec<String>,
}

/// Aggregated settings view for the System preferences page.
///
/// # Rationale
/// Domain endpoints (`/system/settings/{domain}`) remain the source of truth for
/// independent apply/persist/impact semantics. This aggregated view is only a
/// *read-optimized* endpoint to reduce initial page-load roundtrips.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SystemSettingsOverviewView {
    pub collector: CollectorSettingsView,
    pub northward: NorthwardSettingsView,
    pub southward: SouthwardSettingsView,
    pub logging_runtime: GlobalLogLevelView,
    pub logging_control: LoggingControlSettingsView,
    pub logging_output: LoggingOutputSettingsView,
    pub logging_cleanup: LoggingCleanupSettingsView,
}

/// Logging control settings view (override TTL policy).
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LoggingControlSettingsView {
    pub override_default_ttl_ms: SettingField<u64>,
    pub override_min_ttl_ms: SettingField<u64>,
    pub override_max_ttl_ms: SettingField<u64>,
    /// Cleanup tick interval in milliseconds for expiring override leases.
    pub override_cleanup_interval_ms: SettingField<u64>,
    /// Unified `cdylib -> host` ingest queue capacity (driver + plugin).
    pub ingest_queue_capacity: SettingField<u64>,
}

/// Logging control settings patch (partial update).
#[derive(Debug, Clone, Serialize, Deserialize, Validate)]
#[validate(schema(function = "validate_logging_control_patch"))]
#[serde(rename_all = "camelCase")]
pub struct PatchLoggingControlSettingsRequest {
    #[serde(default)]
    #[validate(range(min = 1))]
    pub override_default_ttl_ms: Option<u64>,
    #[serde(default)]
    #[validate(range(min = 1))]
    pub override_min_ttl_ms: Option<u64>,
    #[serde(default)]
    #[validate(range(min = 1))]
    pub override_max_ttl_ms: Option<u64>,
    /// Cleanup tick interval in milliseconds for expiring override leases.
    ///
    /// Recommended range: [200, 300_000].
    #[serde(default)]
    #[validate(range(min = 200, max = 300_000))]
    pub override_cleanup_interval_ms: Option<u64>,
    /// Unified `cdylib -> host` ingest queue capacity (driver + plugin).
    ///
    /// Recommended range: [1, 1_000_000].
    #[serde(default)]
    #[validate(range(min = 1, max = 1_000_000))]
    pub ingest_queue_capacity: Option<u64>,
}

/// Cross-field validation for logging control patch requests.
///
/// # Why schema-level validation
/// Some constraints are relational (min/max/default) and cannot be expressed as a single-field
/// `#[validate(range(...))]`. This runs automatically when used with `actix_web_validator::Json`.
///
/// # Semantics for partial updates
/// This validator only checks relations among fields that are present in the request payload.
/// It does **not** (and should not) require callers to always provide all three TTL fields.
#[inline]
fn validate_logging_control_patch(
    v: &PatchLoggingControlSettingsRequest,
) -> Result<(), ValidationError> {
    // TTL relationship checks (best-effort for partial patches).
    if let (Some(min), Some(max)) = (v.override_min_ttl_ms, v.override_max_ttl_ms) {
        if max < min {
            return Err(ValidationError::new("ttl_range_invalid"));
        }
    }
    if let (Some(default_ttl), Some(min)) = (v.override_default_ttl_ms, v.override_min_ttl_ms) {
        if default_ttl < min {
            return Err(ValidationError::new("ttl_default_below_min"));
        }
    }
    if let (Some(default_ttl), Some(max)) = (v.override_default_ttl_ms, v.override_max_ttl_ms) {
        if default_ttl > max {
            return Err(ValidationError::new("ttl_default_above_max"));
        }
    }

    Ok(())
}

/// Collector settings view.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CollectorSettingsView {
    pub collection_timeout_ms: SettingField<u64>,
    pub max_concurrent_collections: SettingField<u64>,
    pub retry_policy: RetryPolicySettingsView,
}

/// Retry policy settings view (collector).
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RetryPolicySettingsView {
    pub max_attempts: SettingField<Option<u32>>,
    pub initial_interval_ms: SettingField<u64>,
    pub max_interval_ms: SettingField<u64>,
    pub randomization_factor: SettingField<f64>,
    pub multiplier: SettingField<f64>,
    pub max_elapsed_time_ms: SettingField<Option<u64>>,
}

/// Collector settings patch (partial update).
#[derive(Debug, Clone, Serialize, Deserialize, Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct PatchCollectorSettingsRequest {
    #[serde(default)]
    #[validate(range(min = 1))]
    pub collection_timeout_ms: Option<u64>,
    #[serde(default)]
    #[validate(range(min = 1))]
    pub max_concurrent_collections: Option<u64>,
    #[serde(default)]
    #[validate(nested)]
    pub retry_policy: Option<PatchRetryPolicyRequest>,
}

/// Northward settings view.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct NorthwardSettingsView {
    pub event_limits: EventLimitsView,
    pub queue_capacity: SettingField<u64>,
    pub start_timeout_ms: SettingField<u64>,
}

/// Effective event limits shared by active and draining northward event queues.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct EventLimitsView {
    pub max_depth: usize,
    pub max_pending: usize,
    pub max_bytes: usize,
    pub max_event_bytes: usize,
    pub max_in_flight: usize,
    pub restart_required: bool,
}

impl TryFrom<&NorthwardEventsQuotaSnapshot> for EventLimitsView {
    type Error = NGError;

    fn try_from(sample: &NorthwardEventsQuotaSnapshot) -> Result<Self, Self::Error> {
        Ok(Self {
            max_depth: usize::try_from(sample.max_json_depth.0)?,
            max_pending: usize::try_from(sample.pending.limit.0)?,
            max_bytes: usize::try_from(sample.bytes.limit.0)?,
            max_event_bytes: usize::try_from(sample.max_event_bytes.0)?,
            max_in_flight: usize::try_from(sample.execution.limit.0)?,
            restart_required: false,
        })
    }
}

/// Northward settings patch (partial update).
#[derive(Debug, Clone, Serialize, Deserialize, Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct PatchNorthwardSettingsRequest {
    #[serde(default)]
    #[validate(range(min = 1, max = 300_000))]
    pub start_timeout_ms: Option<u64>,
}

/// Southward settings view.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SouthwardSettingsView {
    /// Effective ingress limits and their startup dependency.
    pub ingress_limits: IngressLimitsView,
    pub start_timeout_ms: SettingField<u64>,
    pub snapshot_gc_interval_ms: SettingField<u64>,
    pub snapshot_gc_workers: SettingField<u64>,
    pub max_devices_per_snapshot_tick: SettingField<u64>,
}

/// Read-only view of ingress allocation limits.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct IngressLimitsView {
    pub max_sample_bytes: usize,
    pub max_channel_bytes: usize,
    pub max_state_bytes: usize,
    /// At least one field in the view needs a process restart.
    pub restart_required: bool,
    /// The per-channel and gateway retained limits are both live.
    #[serde(default)]
    pub retained_limits_hot: bool,
}

impl TryFrom<&SouthwardRetainedStateQuotaSnapshot> for IngressLimitsView {
    type Error = NGError;

    fn try_from(sample: &SouthwardRetainedStateQuotaSnapshot) -> Result<Self, Self::Error> {
        Ok(Self {
            max_sample_bytes: usize::try_from(sample.max_sample_bytes.0)?,
            max_channel_bytes: usize::try_from(sample.max_channel_bytes.0)?,
            max_state_bytes: usize::try_from(sample.retained.limit.0)?,
            restart_required: true,
            retained_limits_hot: true,
        })
    }
}

/// Southward settings patch (partial update).
#[derive(Debug, Clone, Serialize, Deserialize, Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct PatchSouthwardSettingsRequest {
    #[serde(default)]
    #[validate(range(min = 1, max = 300_000))]
    pub start_timeout_ms: Option<u64>,
    /// Recommended range: [200, 300_000]
    #[serde(default)]
    #[validate(range(min = 200, max = 300_000))]
    pub snapshot_gc_interval_ms: Option<u64>,
    /// Recommended range: [1, 16]
    #[serde(default)]
    #[validate(range(min = 1, max = 16))]
    pub snapshot_gc_workers: Option<u64>,
    /// Recommended range: [1, 10_000]
    #[serde(default)]
    #[validate(range(min = 1, max = 10_000))]
    pub max_devices_per_snapshot_tick: Option<u64>,
}

/// Patch request for retry policy (partial update).
#[derive(Debug, Clone, Serialize, Deserialize, Validate)]
#[validate(schema(function = "validate_retry_policy_patch_request"))]
#[serde(rename_all = "camelCase")]
pub struct PatchRetryPolicyRequest {
    /// Set to `null` to mean unlimited retries.
    #[serde(default, with = "serde_with::rust::double_option")]
    pub max_attempts: Option<Option<u32>>,
    #[serde(default)]
    #[validate(range(min = 1))]
    pub initial_interval_ms: Option<u64>,
    #[serde(default)]
    #[validate(range(min = 1))]
    pub max_interval_ms: Option<u64>,
    #[serde(default)]
    #[validate(range(min = 0.0, max = 1.0))]
    pub randomization_factor: Option<f64>,
    #[serde(default)]
    #[validate(range(min = 1.0))]
    pub multiplier: Option<f64>,
    /// Set to `null` to remove policy elapsed-time limit (collector still enforces its own budget).
    #[serde(default, with = "serde_with::rust::double_option")]
    pub max_elapsed_time_ms: Option<Option<u64>>,
}

impl PatchRetryPolicyRequest {
    /// Merge and validate the complete runtime policy before changing any setting.
    pub fn apply_to(
        &self,
        mut current: ng_gateway_sdk::retry::RetryPolicy,
    ) -> Result<ng_gateway_sdk::retry::RetryPolicy, ng_gateway_sdk::error::DriverError> {
        if let Some(value) = self.max_attempts {
            current.max_attempts = value;
        }
        if let Some(value) = self.initial_interval_ms {
            current.initial_interval_ms = value;
        }
        if let Some(value) = self.max_interval_ms {
            current.max_interval_ms = value;
        }
        if let Some(value) = self.randomization_factor {
            current.randomization_factor = value;
        }
        if let Some(value) = self.multiplier {
            current.multiplier = value;
        }
        if let Some(value) = self.max_elapsed_time_ms {
            current.max_elapsed_time_ms = value;
        }
        current.validate()?;
        if [
            Some(current.initial_interval_ms),
            Some(current.max_interval_ms),
            current.max_elapsed_time_ms,
        ]
        .into_iter()
        .flatten()
        .any(|value| i64::try_from(value).is_err())
        {
            return Err(ng_gateway_sdk::error::DriverError::ConfigurationError(
                "Collector retry durations must fit the persisted TOML integer range".into(),
            ));
        }
        Ok(current)
    }
}

/// Cross-field validation for retry policy patch request.
///
/// # Semantics for partial updates
/// Only validates relations among fields that are present in this request payload.
#[inline]
fn validate_retry_policy_patch_request(v: &PatchRetryPolicyRequest) -> Result<(), ValidationError> {
    if let (Some(initial), Some(max)) = (v.initial_interval_ms, v.max_interval_ms) {
        if max < initial {
            return Err(ValidationError::new("max_interval_lt_initial_interval"));
        }
    }
    Ok(())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LoggingOutputFormat {
    Text,
    Json,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LoggingRotationMode {
    Time,
    Size,
    Both,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LoggingTimeRotation {
    Hourly,
    Daily,
}

/// Logging output settings view.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LoggingOutputSettingsView {
    pub format: SettingField<LoggingOutputFormat>,
    pub include_span_fields: SettingField<bool>,
    pub file: LoggingFileOutputSettingsView,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LoggingFileOutputSettingsView {
    pub enabled: SettingField<bool>,
    pub dir: SettingField<String>,
    pub rotation: LoggingFileRotationSettingsView,
    pub retention: LoggingFileRetentionSettingsView,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LoggingFileRotationSettingsView {
    pub mode: SettingField<LoggingRotationMode>,
    pub time: SettingField<LoggingTimeRotation>,
    pub size_mb: SettingField<u64>,
    pub max_files: SettingField<u64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LoggingFileRetentionSettingsView {
    pub max_days: SettingField<u64>,
    pub max_total_size_mb: SettingField<u64>,
}

/// Logging output settings patch (partial update).
#[derive(Debug, Clone, Serialize, Deserialize, Validate)]
#[serde(rename_all = "camelCase")]
pub struct PatchLoggingOutputSettingsRequest {
    #[serde(default)]
    pub format: Option<LoggingOutputFormat>,
    #[serde(default)]
    pub include_span_fields: Option<bool>,
    #[serde(default)]
    #[validate(nested)]
    pub file: Option<PatchLoggingFileOutputRequest>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Validate)]
#[serde(rename_all = "camelCase")]
pub struct PatchLoggingFileOutputRequest {
    #[serde(default)]
    pub enabled: Option<bool>,
    #[serde(default)]
    #[validate(custom(function = "validate_non_empty_trimmed"))]
    pub dir: Option<String>,
    #[serde(default)]
    #[validate(nested)]
    pub rotation: Option<PatchLoggingFileRotationRequest>,
    #[serde(default)]
    #[validate(nested)]
    pub retention: Option<PatchLoggingFileRetentionRequest>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Validate)]
#[serde(rename_all = "camelCase")]
pub struct PatchLoggingFileRotationRequest {
    #[serde(default)]
    pub mode: Option<LoggingRotationMode>,
    #[serde(default)]
    pub time: Option<LoggingTimeRotation>,
    #[serde(default)]
    #[validate(range(min = 1))]
    pub size_mb: Option<u64>,
    #[serde(default)]
    #[validate(range(min = 1))]
    pub max_files: Option<u64>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Validate)]
#[serde(rename_all = "camelCase")]
pub struct PatchLoggingFileRetentionRequest {
    #[serde(default)]
    #[validate(custom(function = "validate_u64_le_u32_max_or_zero"))]
    pub max_days: Option<u64>,
    #[serde(default)]
    #[validate(custom(function = "validate_u64_le_i64_max_or_zero"))]
    pub max_total_size_mb: Option<u64>,
}

/// Logging cleanup policy view.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LoggingCleanupSettingsView {
    pub enabled: SettingField<bool>,
    pub interval_ms: SettingField<u64>,
}

/// Logging cleanup policy patch (partial update).
#[derive(Debug, Clone, Serialize, Deserialize, Validate)]
#[serde(rename_all = "camelCase")]
pub struct PatchLoggingCleanupSettingsRequest {
    #[serde(default)]
    pub enabled: Option<bool>,
    #[serde(default)]
    #[validate(range(min = 1))]
    pub interval_ms: Option<u64>,
}

#[inline]
fn validate_non_empty_trimmed(v: &str) -> Result<(), ValidationError> {
    if v.trim().is_empty() {
        return Err(ValidationError::new("empty"));
    }
    Ok(())
}

#[inline]
fn validate_u64_le_u32_max_or_zero(v: u64) -> Result<(), ValidationError> {
    if v == 0 {
        return Ok(());
    }
    if v > (u32::MAX as u64) {
        return Err(ValidationError::new("too_large"));
    }
    Ok(())
}

#[inline]
fn validate_u64_le_i64_max_or_zero(v: u64) -> Result<(), ValidationError> {
    if v == 0 {
        return Ok(());
    }
    if v > (i64::MAX as u64) {
        return Err(ValidationError::new("too_large"));
    }
    Ok(())
}
