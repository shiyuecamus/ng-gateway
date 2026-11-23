//! Restart-bound policy of the original engineering job and model service.

use super::{
    GlobalQuotaKey, GlobalQuotaPatch, GlobalQuotaResource, QuotaAmount, QuotaEffectMode, QuotaUnit,
    QuotaUsage,
};
use crate::settings::{EngineeringAdmissionQuotaLimits, EngineeringSettings, Settings};
use chrono::{DateTime, Utc};
use ng_gateway_error::NGResult;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

/// Actual engineering admission and cache fields.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum EngineeringAdmissionQuotaKey {
    /// Active original jobs, including retained native work.
    MaxJobs,
    /// Independently held cache entries.
    MaxCachedModels,
    /// Original logical compiled-model budget.
    ModelPoolBytes,
    /// Complete per-model reservation upper bound.
    MaxModelBytes,
}

impl EngineeringAdmissionQuotaKey {
    /// Read the runtime owner capacity for this key.
    pub fn running(self, sample: &EngineeringAdmissionQuotaSnapshot) -> QuotaAmount {
        match self {
            Self::MaxJobs => sample.jobs.limit,
            Self::MaxCachedModels => sample.cached_models.limit,
            Self::ModelPoolBytes => sample.model_bytes.limit,
            Self::MaxModelBytes => sample.max_model_bytes,
        }
    }
}

impl GlobalQuotaKey for EngineeringAdmissionQuotaKey {
    type Values = EngineeringAdmissionQuotaLimits;
    const ALL: &'static [Self] = &[
        Self::MaxJobs,
        Self::MaxCachedModels,
        Self::ModelPoolBytes,
        Self::MaxModelBytes,
    ];

    fn as_str(self) -> &'static str {
        match self {
            Self::MaxJobs => "max_jobs",
            Self::MaxCachedModels => "max_cached_models",
            Self::ModelPoolBytes => "model_pool_bytes",
            Self::MaxModelBytes => "max_model_bytes",
        }
    }

    fn effect(self) -> QuotaEffectMode {
        QuotaEffectMode::RestartProcess
    }

    fn unit(self) -> QuotaUnit {
        match self {
            Self::MaxJobs | Self::MaxCachedModels => QuotaUnit::Count,
            Self::ModelPoolBytes | Self::MaxModelBytes => QuotaUnit::Bytes,
        }
    }

    fn bounds(self) -> (QuotaAmount, QuotaAmount) {
        let maximum = match self {
            Self::MaxJobs => EngineeringAdmissionQuotaLimits::MAX_JOBS,
            Self::MaxCachedModels => EngineeringAdmissionQuotaLimits::MAX_CACHED_MODELS,
            Self::ModelPoolBytes => EngineeringAdmissionQuotaLimits::MAX_POOL_BYTES,
            Self::MaxModelBytes => EngineeringAdmissionQuotaLimits::MAX_MODEL_BYTES,
        };
        (QuotaAmount(1), maximum.into())
    }

    fn configured(self, policy: &Self::Values) -> QuotaAmount {
        match self {
            Self::MaxJobs => policy.max_jobs.into(),
            Self::MaxCachedModels => policy.max_cached_models.into(),
            Self::ModelPoolBytes => policy.model_pool_bytes.into(),
            Self::MaxModelBytes => policy.max_model_bytes.into(),
        }
    }
}

/// Desired admission limits applied by the original engineering startup owner.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct EngineeringAdmissionQuotaPatch {
    /// New job slot count.
    pub max_jobs: Option<QuotaAmount>,
    /// New cache entry count.
    pub max_cached_models: Option<QuotaAmount>,
    /// New model reservation total.
    pub model_pool_bytes: Option<QuotaAmount>,
    /// New single model reservation limit.
    pub max_model_bytes: Option<QuotaAmount>,
}

impl GlobalQuotaPatch for EngineeringAdmissionQuotaPatch {
    type Values = EngineeringAdmissionQuotaLimits;
    type Key = EngineeringAdmissionQuotaKey;
    const TABLE_PATH: &'static [&'static str] = &["general", "engineering"];
    const RESOURCE: GlobalQuotaResource = GlobalQuotaResource::EngineeringAdmission;
    const REQUIRES_PROCESS_RESTART: bool = true;

    fn values(settings: &Settings) -> Self::Values {
        (&settings.general.engineering).into()
    }

    fn defaults() -> Self::Values {
        (&EngineeringSettings::default()).into()
    }

    fn validate(policy: &Self::Values) -> NGResult<()> {
        policy.validate()
    }

    fn entries(self) -> impl Iterator<Item = (Self::Key, QuotaAmount)> {
        [
            self.max_jobs,
            self.max_cached_models,
            self.model_pool_bytes,
            self.max_model_bytes,
        ]
        .into_iter()
        .zip(Self::Key::ALL.iter().copied())
        .filter_map(|(value, key)| value.map(|value| (key, value)))
    }

    fn desired(self, mut policy: Self::Values) -> NGResult<Self::Values> {
        for (key, limit) in self.entries() {
            let native = usize::try_from(limit.0)?;
            match key {
                EngineeringAdmissionQuotaKey::MaxJobs => policy.max_jobs = native,
                EngineeringAdmissionQuotaKey::MaxCachedModels => policy.max_cached_models = native,
                EngineeringAdmissionQuotaKey::ModelPoolBytes => policy.model_pool_bytes = native,
                EngineeringAdmissionQuotaKey::MaxModelBytes => policy.max_model_bytes = native,
            }
        }
        policy.validate()?;
        Ok(policy)
    }
}

/// Actual job, model and cache accounting from the original engineering service.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct EngineeringAdmissionQuotaSnapshot {
    /// Process incarnation for the job and model admissions.
    pub owner_id: Uuid,
    /// Immutable startup policy revision of this service.
    pub policy_revision: QuotaAmount,
    /// When the original receipts were observed.
    pub sampled_at: DateTime<Utc>,
    /// The actual work lanes are open for admission.
    pub accepting: bool,
    /// Jobs with an original capacity slot through their last native stage.
    pub jobs: QuotaUsage,
    /// Current cached entries; external readers retain their own model bytes after eviction.
    pub cached_models: QuotaUsage,
    /// Model or construction bytes held by actual independent owners.
    pub model_bytes: QuotaUsage,
    /// Original maximum reservation for one model or construction.
    pub max_model_bytes: QuotaAmount,
    /// Original source compilation and preflight work bound per job.
    pub max_source_work: QuotaAmount,
    /// Original source preflight scratch and retained output bound per job.
    pub max_source_bytes: QuotaAmount,
    /// Cache references released to honour count or memory bounds.
    pub cache_evictions: QuotaAmount,
    /// Original job admissions refused at the slot limit.
    pub refused_jobs: QuotaAmount,
    /// Model reservations refused after the available cache references were retired.
    pub refused_model_pool: QuotaAmount,
    /// Individual model byte reservations above their original construction bound.
    pub refused_model_envelope: QuotaAmount,
    /// NSD compilations refused by the original semantic work bound.
    pub refused_nsd_source_work: QuotaAmount,
    /// Installed maximum requested page count for preview, browse and comparison.
    pub max_preview_page: QuotaAmount,
    /// Installed per-page byte reservation.
    pub max_browse_bytes: QuotaAmount,
    /// Original shared page output pool, including retained encoded response owners.
    pub page_output_bytes: QuotaUsage,
    /// Actual failures to reserve space for a new engineering page.
    pub refused_page_output_bytes: QuotaAmount,
    /// Requests rejected because their item count exceeds the installed page limit.
    pub refused_page_items: QuotaAmount,
    /// Installed maximum point or report intents per complete mapping.
    pub max_mapping_points: QuotaAmount,
    /// Installed reservation bytes per mapping output or publication snapshot.
    pub max_mapping_bytes: QuotaAmount,
    /// Real mapping output reservations through the last proposal or response owner.
    pub mapping_output_bytes: QuotaUsage,
    /// Real publication snapshot reservations through completed material preparation.
    pub publication_snapshot_bytes: QuotaUsage,
    /// Mapping requests rejected by the installed intent-count limit.
    pub refused_mapping_items: QuotaAmount,
    /// Refused reservations in the mapping output pool.
    pub refused_mapping_output: QuotaAmount,
    /// Refused reservations in the publication snapshot pool.
    pub refused_publication_snapshot: QuotaAmount,
    /// Installed byte limit for an individual new engineering input.
    pub max_input_bytes: QuotaAmount,
    /// Installed count limit for distinct durable assets.
    pub max_assets: QuotaAmount,
    /// Installed total logical original bytes allowed in the catalog.
    pub max_asset_bytes: QuotaAmount,
    /// Whether the original asset installation owner is open for use.
    pub asset_store_available: bool,
    /// Count established by actual reads or commits to the original catalog.
    pub stored_assets: Option<QuotaUsage>,
    /// Logical original byte charges established in the same catalog snapshot.
    pub stored_asset_bytes: Option<QuotaUsage>,
    /// Uploads refused by the transport before the original file is admitted.
    pub refused_asset_file_size: QuotaAmount,
    /// Requests refused by the distinct durable original count limit.
    pub refused_asset_count: QuotaAmount,
    /// Requests refused by the durable original byte limit.
    pub refused_asset_bytes: QuotaAmount,
    /// Installed descriptor count bound for a complete comparison.
    pub max_comparison_items: QuotaAmount,
    /// Installed comparison scratch byte bound per job.
    pub max_comparison_bytes: QuotaAmount,
    /// Installed cumulative semantic work bound per job.
    pub max_comparison_work: QuotaAmount,
    /// Comparisons stopped by descriptor and result capacity.
    pub refused_comparison_descriptors: QuotaAmount,
    /// Comparisons stopped by native or documentary scratch admission.
    pub refused_comparison_scratch: QuotaAmount,
    /// Comparisons stopped by native or documentary work admission.
    pub refused_comparison_work: QuotaAmount,
}

impl EngineeringAdmissionQuotaSnapshot {
    /// Confirm the fixed original limits of the actual startup owner.
    pub fn has_policy(&self, policy: &EngineeringAdmissionQuotaLimits) -> bool {
        EngineeringAdmissionQuotaKey::ALL
            .iter()
            .all(|key| key.running(self) == key.configured(policy))
    }
}
