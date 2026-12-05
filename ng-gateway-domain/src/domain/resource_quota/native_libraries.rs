//! Startup quota policy for the original process-wide native library registry.

use super::{
    GlobalQuotaKey, GlobalQuotaPatch, GlobalQuotaResource, QuotaAmount, QuotaEffectMode, QuotaUnit,
    QuotaUsage,
};
use crate::{
    error::NGResult,
    settings::{NativeLibrarySettings, Settings},
};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use tokio::sync::Semaphore;
use uuid::Uuid;

/// Actual original native load and artifact-size fields.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum NativeLibraryQuotaKey {
    /// Distinct private artifact digests retained or admitted at this process.
    MaxImages,
    /// File bytes charged by all original top-level images.
    MaxTotalBytes,
    /// Maximum accepted single artifact file length.
    MaxImageBytes,
    /// Actual blocking load and probe slots.
    MaxConcurrentLoads,
}

impl NativeLibraryQuotaKey {
    /// Read the bound actually captured by the native owner.
    pub fn running(self, sample: &NativeLibraryQuotaSnapshot) -> QuotaAmount {
        match self {
            Self::MaxImages => sample.images.limit,
            Self::MaxTotalBytes => sample.bytes.limit,
            Self::MaxImageBytes => sample.max_image_bytes,
            Self::MaxConcurrentLoads => sample.loads.limit,
        }
    }
}

impl GlobalQuotaKey for NativeLibraryQuotaKey {
    type Values = NativeLibrarySettings;
    const ALL: &'static [Self] = &[
        Self::MaxImages,
        Self::MaxTotalBytes,
        Self::MaxImageBytes,
        Self::MaxConcurrentLoads,
    ];

    fn as_str(self) -> &'static str {
        match self {
            Self::MaxImages => "max_images",
            Self::MaxTotalBytes => "max_total_bytes",
            Self::MaxImageBytes => "max_image_bytes",
            Self::MaxConcurrentLoads => "max_concurrent_loads",
        }
    }

    fn effect(self) -> QuotaEffectMode {
        QuotaEffectMode::RestartProcess
    }

    fn unit(self) -> QuotaUnit {
        match self {
            Self::MaxImages | Self::MaxConcurrentLoads => QuotaUnit::Count,
            Self::MaxTotalBytes | Self::MaxImageBytes => QuotaUnit::Bytes,
        }
    }

    fn bounds(self) -> (QuotaAmount, QuotaAmount) {
        let max = match self {
            Self::MaxImages => QuotaAmount((usize::MAX as u64).min(i64::MAX as u64)),
            Self::MaxTotalBytes | Self::MaxImageBytes => QuotaAmount(i64::MAX as u64),
            Self::MaxConcurrentLoads => Semaphore::MAX_PERMITS.into(),
        };
        (QuotaAmount(1), max)
    }

    fn configured(self, policy: &Self::Values) -> QuotaAmount {
        match self {
            Self::MaxImages => policy.max_images.into(),
            Self::MaxTotalBytes => QuotaAmount(policy.max_total_bytes),
            Self::MaxImageBytes => QuotaAmount(policy.max_image_bytes),
            Self::MaxConcurrentLoads => policy.max_concurrent_loads.into(),
        }
    }
}

/// Desired startup limits for both native driver and plugin loading.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct NativeLibraryQuotaPatch {
    /// New process-wide mapped or reserved image count.
    pub max_images: Option<QuotaAmount>,
    /// New total logical artifact file bytes.
    pub max_total_bytes: Option<QuotaAmount>,
    /// New individual file length upper bound.
    pub max_image_bytes: Option<QuotaAmount>,
    /// New blocking loader and probe concurrency.
    pub max_concurrent_loads: Option<QuotaAmount>,
}

impl GlobalQuotaPatch for NativeLibraryQuotaPatch {
    type Values = NativeLibrarySettings;
    type Key = NativeLibraryQuotaKey;
    const TABLE_PATH: &'static [&'static str] = &["general", "native_libraries"];
    const RESOURCE: GlobalQuotaResource = GlobalQuotaResource::NativeLibraries;
    const REQUIRES_PROCESS_RESTART: bool = true;

    fn values(settings: &Settings) -> Self::Values {
        settings.general.native_libraries
    }

    fn defaults() -> Self::Values {
        NativeLibrarySettings::default()
    }

    fn validate(policy: &Self::Values) -> NGResult<()> {
        policy.validate()
    }

    fn entries(self) -> impl Iterator<Item = (Self::Key, QuotaAmount)> {
        [
            self.max_images,
            self.max_total_bytes,
            self.max_image_bytes,
            self.max_concurrent_loads,
        ]
        .into_iter()
        .zip(Self::Key::ALL.iter().copied())
        .filter_map(|(value, key)| value.map(|value| (key, value)))
    }

    fn desired(self, mut policy: Self::Values) -> NGResult<Self::Values> {
        for (key, limit) in self.entries() {
            match key {
                NativeLibraryQuotaKey::MaxImages => policy.max_images = usize::try_from(limit.0)?,
                NativeLibraryQuotaKey::MaxTotalBytes => policy.max_total_bytes = limit.0,
                NativeLibraryQuotaKey::MaxImageBytes => policy.max_image_bytes = limit.0,
                NativeLibraryQuotaKey::MaxConcurrentLoads => {
                    policy.max_concurrent_loads = usize::try_from(limit.0)?
                }
            }
        }
        policy.validate()?;
        Ok(policy)
    }
}

/// Coherent native admission facts, based on original file bytes and owner jobs.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct NativeLibraryQuotaSnapshot {
    /// Process-wide native library registry identity.
    pub owner_id: Uuid,
    /// Immutable policy revision for this actual owner.
    pub policy_revision: QuotaAmount,
    /// When the observed original owner was read.
    pub sampled_at: DateTime<Utc>,
    /// Whether the process can still admit new native jobs.
    pub accepting: bool,
    /// Distinct native artifacts retained or reserved, including mapped rejected artifacts.
    pub images: QuotaUsage,
    /// Permanently bound runtime slots, including failed image initialization.
    pub runtimes: QuotaUsage,
    /// Scheduler workers granted to each runtime slot.
    pub plugin_worker_threads: u16,
    /// Additional blocking threads granted to each runtime slot.
    pub plugin_max_blocking_threads: u16,
    /// Number of fresh runtime identities denied by the runtime slot ceiling.
    pub refused_runtimes: QuotaAmount,
    /// Charged file lengths, independent of native heap and dependent library pages.
    pub bytes: QuotaUsage,
    /// Active owned native load or probe jobs and their retained capacity.
    pub loads: QuotaUsage,
    /// The exact original bound on a single artifact file.
    pub max_image_bytes: QuotaAmount,
    /// Distinct artifacts refused at the image count limit.
    pub refused_count: QuotaAmount,
    /// Artifacts refused at the shared file byte limit.
    pub refused_total_bytes: QuotaAmount,
    /// Artifacts refused at the individual length limit.
    pub refused_image_bytes: QuotaAmount,
    /// Native work refused before entering a job slot.
    pub refused_loads: QuotaAmount,
}

impl NativeLibraryQuotaSnapshot {
    /// Qualified startup evidence must reflect all original limits for this process.
    pub fn has_policy(&self, policy: &NativeLibrarySettings) -> bool {
        NativeLibraryQuotaKey::ALL
            .iter()
            .all(|key| key.running(self) == key.configured(policy))
    }
}
