//! Quota projection for the original Web template import and export owner.

use super::{
    GlobalQuotaKey, GlobalQuotaPatch, GlobalQuotaResource, QuotaAmount, QuotaEffectMode, QuotaUnit,
    QuotaUsage,
};
use crate::domain::resource_quota::web_template_workbook::WebTemplateWorkbookQuotaSnapshot;
use crate::settings::{RuntimeSettings, Settings, TemplateImport};
use chrono::{DateTime, Utc};
use ng_gateway_error::NGResult;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

/// Original startup input, including the allocation ceiling already used to create the service.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct WebTemplateQuotaPolicy {
    /// Existing Web upload, parsing and export policy.
    pub template: TemplateImport,
    /// Original process allocation limit used by the Web owner.
    pub process_storage_bytes: usize,
}

impl Default for WebTemplateQuotaPolicy {
    fn default() -> Self {
        Self {
            template: TemplateImport::default(),
            process_storage_bytes: RuntimeSettings::default().storage_bytes,
        }
    }
}

impl WebTemplateQuotaPolicy {
    /// Original startup cross-field and process allocation check.
    pub fn validate(&self) -> NGResult<()> {
        self.template
            .validate_under_storage(self.process_storage_bytes)
    }
}

impl From<&Settings> for WebTemplateQuotaPolicy {
    fn from(settings: &Settings) -> Self {
        Self {
            template: settings.web.template_import,
            process_storage_bytes: settings.general.runtime.storage_bytes,
        }
    }
}

/// Sample the same original template owner used by the import and export handlers.
pub trait WebTemplateQuotaSource: Send + Sync {
    /// Observe active slots and installed numeric policy.
    fn sample_template_transport(&self) -> WebTemplateTransportQuotaSnapshot;

    /// Observe the bounds and original decode outcomes from the same owner.
    fn sample_template_workbook(&self) -> WebTemplateWorkbookQuotaSnapshot;
}

/// Installed transport bounds, real admitted jobs and original write/return outcomes.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct WebTemplateTransportQuotaSnapshot {
    /// Original service identity.
    pub owner_id: Uuid,
    /// Immutable installed startup revision.
    pub policy_revision: QuotaAmount,
    /// UTC sample time.
    pub sampled_at: DateTime<Utc>,
    /// New template work can be admitted by this process owner.
    pub accepting: bool,
    /// Real original slots, including upload and blocking work through native join.
    pub jobs: QuotaUsage,
    /// Original absolute request lifetime, including the body read.
    pub timeout_ms: QuotaAmount,
    /// Original application storage reservation requested for a single accepted job.
    pub capacity_bytes: QuotaAmount,
    /// Minimum job reservation for the configured workbook requirements.
    pub capacity_floor: QuotaAmount,
    /// Highest feasible job reservation with the configured input limit at startup.
    pub capacity_ceiling: QuotaAmount,
    /// Maximum encoded workbook bytes emitted by the existing writer.
    pub max_export_bytes: QuotaAmount,
    /// Largest successful encoded workbook output accepted by this service.
    pub peak_export_bytes: QuotaAmount,
    /// Original complete uploaded workbook byte bound, configured by the workbook policy.
    pub max_upload_bytes: QuotaAmount,
    /// Largest complete file accepted by the original upload consumer.
    pub peak_upload_bytes: QuotaAmount,
    /// Original raw upload byte limit refusals.
    pub refused_upload_bytes: QuotaAmount,
    /// Original job-slot occupancy refusals.
    pub refused_jobs: QuotaAmount,
    /// Original per-job allocation reservation refusals.
    pub refused_reservations: QuotaAmount,
    /// Original absolute upload/work timeout outcomes.
    pub refused_deadline: QuotaAmount,
    /// Original encoded workbook byte limit refusals.
    pub refused_export_bytes: QuotaAmount,
}

/// Transport fields captured by the original Web template owner.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum WebTemplateTransportQuotaKey {
    /// Upload, parse, and export job slots.
    MaxJobs,
    /// Absolute timeout from the original request arrival.
    TimeoutMs,
    /// Job storage admission under the existing process owner.
    CapacityBytes,
    /// Maximum encoded workbook output.
    MaxExportBytes,
}

impl WebTemplateTransportQuotaKey {
    /// Read the corresponding installed field from the original owner.
    pub fn running(self, sample: &WebTemplateTransportQuotaSnapshot) -> QuotaAmount {
        match self {
            Self::MaxJobs => sample.jobs.limit,
            Self::TimeoutMs => sample.timeout_ms,
            Self::CapacityBytes => sample.capacity_bytes,
            Self::MaxExportBytes => sample.max_export_bytes,
        }
    }
}

impl GlobalQuotaKey for WebTemplateTransportQuotaKey {
    type Values = WebTemplateQuotaPolicy;
    const ALL: &'static [Self] = &[
        Self::MaxJobs,
        Self::TimeoutMs,
        Self::CapacityBytes,
        Self::MaxExportBytes,
    ];

    fn as_str(self) -> &'static str {
        match self {
            Self::MaxJobs => "max_jobs",
            Self::TimeoutMs => "timeout_ms",
            Self::CapacityBytes => "capacity_bytes",
            Self::MaxExportBytes => "max_export_bytes",
        }
    }

    fn effect(self) -> QuotaEffectMode {
        QuotaEffectMode::RestartProcess
    }

    fn unit(self) -> QuotaUnit {
        match self {
            Self::MaxJobs => QuotaUnit::Count,
            Self::TimeoutMs => QuotaUnit::Milliseconds,
            _ => QuotaUnit::Bytes,
        }
    }

    fn bounds(self) -> (QuotaAmount, QuotaAmount) {
        let maximum = match self {
            Self::MaxJobs => 64,
            Self::TimeoutMs => 300_000,
            _ => isize::MAX as u64,
        };
        (QuotaAmount(1), QuotaAmount(maximum))
    }

    fn configured(self, policy: &Self::Values) -> QuotaAmount {
        match self {
            Self::MaxJobs => policy.template.max_jobs.into(),
            Self::TimeoutMs => QuotaAmount(policy.template.timeout_ms),
            Self::CapacityBytes => policy.template.capacity_bytes.into(),
            Self::MaxExportBytes => policy.template.max_export_bytes.into(),
        }
    }
}

/// Edit original Web template transport settings in the existing root table.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct WebTemplateTransportQuotaPatch {
    /// Upload, parse, and export job slots.
    pub max_jobs: Option<QuotaAmount>,
    /// Absolute timeout from original request arrival.
    pub timeout_ms: Option<QuotaAmount>,
    /// Application reservation per accepted job.
    pub capacity_bytes: Option<QuotaAmount>,
    /// Maximum encoded workbook output.
    pub max_export_bytes: Option<QuotaAmount>,
}

impl GlobalQuotaPatch for WebTemplateTransportQuotaPatch {
    type Values = WebTemplateQuotaPolicy;
    type Key = WebTemplateTransportQuotaKey;
    const TABLE_PATH: &'static [&'static str] = &["web", "template_import"];
    const RESOURCE: GlobalQuotaResource = GlobalQuotaResource::WebTemplateTransport;
    const REQUIRES_PROCESS_RESTART: bool = true;

    fn values(settings: &Settings) -> Self::Values {
        settings.into()
    }
    fn defaults() -> Self::Values {
        WebTemplateQuotaPolicy::default()
    }
    fn validate(policy: &Self::Values) -> NGResult<()> {
        policy.validate()
    }
    fn entries(self) -> impl Iterator<Item = (Self::Key, QuotaAmount)> {
        [
            self.max_jobs,
            self.timeout_ms,
            self.capacity_bytes,
            self.max_export_bytes,
        ]
        .into_iter()
        .zip(Self::Key::ALL.iter().copied())
        .filter_map(|(value, key)| value.map(|value| (key, value)))
    }
    fn desired(self, mut policy: Self::Values) -> NGResult<Self::Values> {
        for (key, value) in self.entries() {
            match key {
                WebTemplateTransportQuotaKey::MaxJobs => {
                    policy.template.max_jobs = usize::try_from(value.0)?
                }
                WebTemplateTransportQuotaKey::TimeoutMs => policy.template.timeout_ms = value.0,
                WebTemplateTransportQuotaKey::CapacityBytes => {
                    policy.template.capacity_bytes = usize::try_from(value.0)?
                }
                WebTemplateTransportQuotaKey::MaxExportBytes => {
                    policy.template.max_export_bytes = usize::try_from(value.0)?
                }
            }
        }
        policy.validate()?;
        Ok(policy)
    }
}

impl WebTemplateTransportQuotaSnapshot {
    /// Check the actual startup state against the committed original values.
    pub fn has_policy(&self, policy: &WebTemplateQuotaPolicy) -> bool {
        WebTemplateTransportQuotaKey::ALL
            .iter()
            .all(|&key| key.running(self) == key.configured(policy))
    }
}
