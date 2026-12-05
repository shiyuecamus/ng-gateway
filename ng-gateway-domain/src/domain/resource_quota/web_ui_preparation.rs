//! Startup UI preparation quota fields and readback of the real retained resource set.

use super::{
    GlobalQuotaKey, GlobalQuotaPatch, GlobalQuotaResource, QuotaAmount, QuotaEffectMode, QuotaUnit,
    QuotaUsage,
};
use crate::{
    domain::resource_quota::web_ui_response::WebUiResponseQuotaSnapshot,
    error::NGResult,
    settings::{Settings, WebUiLimits, WebUiMode},
};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

/// Original startup preparation and retained backing fields.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum WebUiPreparationQuotaKey {
    /// Maximum immutable entries admitted to the UI index.
    MaxFiles,
    /// Maximum bytes in one original UI asset.
    MaxAssetBytes,
    /// Aggregate bytes of the original immutable content.
    MaxContentBytes,
    /// Maximum original retained UI budget.
    MaxRetainedBytes,
    /// Maximum verified filesystem manifest bytes.
    MaxManifestBytes,
    /// Maximum original relative asset path bytes.
    MaxPathBytes,
    /// Maximum components of a validated asset path.
    MaxDepth,
    /// Maximum preparation lifetime before startup confirmation.
    PrepareTimeoutMs,
    /// Maximum charged byte-work of the original UI preparation.
    MaxWorkBytes,
    /// Original native preparation worker reservation.
    NativeWorkerBytes,
}

impl WebUiPreparationQuotaKey {
    /// Read the actual installed value on the activated UI owner.
    pub fn running(self, sample: &WebUiPreparationQuotaSnapshot) -> QuotaAmount {
        match self {
            Self::MaxFiles => sample.files.limit,
            Self::MaxAssetBytes => sample.max_asset_bytes,
            Self::MaxContentBytes => sample.content_bytes.limit,
            Self::MaxRetainedBytes => sample.retained_bytes.limit,
            Self::MaxManifestBytes => sample.max_manifest_bytes,
            Self::MaxPathBytes => sample.max_path_bytes,
            Self::MaxDepth => sample.max_depth,
            Self::PrepareTimeoutMs => sample.prepare_timeout_ms,
            Self::MaxWorkBytes => sample.max_work_bytes,
            Self::NativeWorkerBytes => sample.native_worker_bytes,
        }
    }
}

impl GlobalQuotaKey for WebUiPreparationQuotaKey {
    type Values = WebUiLimits;
    const ALL: &'static [Self] = &[
        Self::MaxFiles,
        Self::MaxAssetBytes,
        Self::MaxContentBytes,
        Self::MaxRetainedBytes,
        Self::MaxManifestBytes,
        Self::MaxPathBytes,
        Self::MaxDepth,
        Self::PrepareTimeoutMs,
        Self::MaxWorkBytes,
        Self::NativeWorkerBytes,
    ];

    fn as_str(self) -> &'static str {
        match self {
            Self::MaxFiles => "max_files",
            Self::MaxAssetBytes => "max_asset_bytes",
            Self::MaxContentBytes => "max_content_bytes",
            Self::MaxRetainedBytes => "max_retained_bytes",
            Self::MaxManifestBytes => "max_manifest_bytes",
            Self::MaxPathBytes => "max_path_bytes",
            Self::MaxDepth => "max_depth",
            Self::PrepareTimeoutMs => "prepare_timeout_ms",
            Self::MaxWorkBytes => "max_work_bytes",
            Self::NativeWorkerBytes => "native_worker_bytes",
        }
    }

    fn effect(self) -> QuotaEffectMode {
        QuotaEffectMode::RestartProcess
    }

    fn unit(self) -> QuotaUnit {
        match self {
            Self::MaxFiles => QuotaUnit::Count,
            Self::MaxDepth => QuotaUnit::Depth,
            Self::PrepareTimeoutMs => QuotaUnit::Milliseconds,
            _ => QuotaUnit::Bytes,
        }
    }

    fn bounds(self) -> (QuotaAmount, QuotaAmount) {
        let native_maximum = (usize::MAX as u64).min(i64::MAX as u64);
        let (minimum, maximum) = match self {
            Self::NativeWorkerBytes => (
                (WebUiLimits::NATIVE_STACK_BYTES + 64 * 1024) as u64,
                native_maximum,
            ),
            Self::MaxPathBytes | Self::MaxDepth => (1, 4096),
            Self::PrepareTimeoutMs => (1, 300_000),
            Self::MaxAssetBytes | Self::MaxManifestBytes | Self::MaxRetainedBytes => {
                (1, isize::MAX as u64)
            }
            Self::MaxContentBytes | Self::MaxWorkBytes => (1, i64::MAX as u64),
            Self::MaxFiles => (1, native_maximum),
        };
        (QuotaAmount(minimum), QuotaAmount(maximum))
    }

    fn configured(self, policy: &Self::Values) -> QuotaAmount {
        match self {
            Self::MaxFiles => policy.max_files.into(),
            Self::MaxAssetBytes => QuotaAmount(policy.max_asset_bytes),
            Self::MaxContentBytes => QuotaAmount(policy.max_content_bytes),
            Self::MaxRetainedBytes => policy.max_retained_bytes.into(),
            Self::MaxManifestBytes => policy.max_manifest_bytes.into(),
            Self::MaxPathBytes => policy.max_path_bytes.into(),
            Self::MaxDepth => policy.max_depth.into(),
            Self::PrepareTimeoutMs => QuotaAmount(policy.prepare_timeout_ms),
            Self::MaxWorkBytes => QuotaAmount(policy.max_work_bytes),
            Self::NativeWorkerBytes => policy.native_worker_bytes.into(),
        }
    }
}

/// Typed preparation edit of the existing startup Web UI policy.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct WebUiPreparationQuotaPatch {
    /// Maximum immutable entries admitted to the UI index.
    pub max_files: Option<QuotaAmount>,
    /// Maximum bytes in one original UI asset.
    pub max_asset_bytes: Option<QuotaAmount>,
    /// Aggregate bytes of the original immutable content.
    pub max_content_bytes: Option<QuotaAmount>,
    /// Maximum original retained UI budget.
    pub max_retained_bytes: Option<QuotaAmount>,
    /// Maximum verified filesystem manifest bytes.
    pub max_manifest_bytes: Option<QuotaAmount>,
    /// Maximum original relative asset path bytes.
    pub max_path_bytes: Option<QuotaAmount>,
    /// Maximum components of a validated asset path.
    pub max_depth: Option<QuotaAmount>,
    /// Maximum preparation lifetime before startup confirmation.
    pub prepare_timeout_ms: Option<QuotaAmount>,
    /// Maximum charged byte-work of the original UI preparation.
    pub max_work_bytes: Option<QuotaAmount>,
    /// Original native preparation worker reservation.
    pub native_worker_bytes: Option<QuotaAmount>,
}

impl GlobalQuotaPatch for WebUiPreparationQuotaPatch {
    type Values = WebUiLimits;
    type Key = WebUiPreparationQuotaKey;
    const TABLE_PATH: &'static [&'static str] = &["web", "ui", "limits"];
    const RESOURCE: GlobalQuotaResource = GlobalQuotaResource::WebUiPreparation;
    const REQUIRES_PROCESS_RESTART: bool = true;

    fn values(settings: &Settings) -> Self::Values {
        settings.web.ui.limits
    }

    fn defaults() -> Self::Values {
        WebUiLimits::default()
    }

    fn validate(policy: &Self::Values) -> NGResult<()> {
        policy.validate()
    }

    fn entries(self) -> impl Iterator<Item = (Self::Key, QuotaAmount)> {
        [
            self.max_files,
            self.max_asset_bytes,
            self.max_content_bytes,
            self.max_retained_bytes,
            self.max_manifest_bytes,
            self.max_path_bytes,
            self.max_depth,
            self.prepare_timeout_ms,
            self.max_work_bytes,
            self.native_worker_bytes,
        ]
        .into_iter()
        .zip(Self::Key::ALL.iter().copied())
        .filter_map(|(value, key)| value.map(|value| (key, value)))
    }

    fn desired(self, mut policy: Self::Values) -> NGResult<Self::Values> {
        for (key, amount) in self.entries() {
            match key {
                WebUiPreparationQuotaKey::MaxFiles => {
                    policy.max_files = usize::try_from(amount.0)?;
                }
                WebUiPreparationQuotaKey::MaxAssetBytes => {
                    policy.max_asset_bytes = amount.0;
                }
                WebUiPreparationQuotaKey::MaxContentBytes => {
                    policy.max_content_bytes = amount.0;
                }
                WebUiPreparationQuotaKey::MaxRetainedBytes => {
                    policy.max_retained_bytes = usize::try_from(amount.0)?;
                }
                WebUiPreparationQuotaKey::MaxManifestBytes => {
                    policy.max_manifest_bytes = usize::try_from(amount.0)?;
                }
                WebUiPreparationQuotaKey::MaxPathBytes => {
                    policy.max_path_bytes = usize::try_from(amount.0)?;
                }
                WebUiPreparationQuotaKey::MaxDepth => {
                    policy.max_depth = usize::try_from(amount.0)?;
                }
                WebUiPreparationQuotaKey::PrepareTimeoutMs => {
                    policy.prepare_timeout_ms = amount.0;
                }
                WebUiPreparationQuotaKey::MaxWorkBytes => {
                    policy.max_work_bytes = amount.0;
                }
                WebUiPreparationQuotaKey::NativeWorkerBytes => {
                    policy.native_worker_bytes = usize::try_from(amount.0)?;
                }
            }
        }
        policy.validate()?;
        Ok(policy)
    }
}

/// The active immutable UI source, its owned byte budget, and preparation observations.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct WebUiPreparationQuotaSnapshot {
    /// Real Web UI preparation owner.
    pub owner_id: Uuid,
    /// Startup quota revision.
    pub policy_revision: QuotaAmount,
    /// UTC time of the observation.
    pub sampled_at: DateTime<Utc>,
    /// Whether the prepared UI still serves requests.
    pub accepting: bool,
    /// The actual read mode without exposing a private path.
    pub source_mode: WebUiMode,
    /// Identifier of the verified immutable tree.
    pub tree_id: String,
    /// Actual admitted immutable file entries.
    pub files: QuotaUsage,
    /// Original unencoded content, independent of the retained backing domain.
    pub content_bytes: QuotaUsage,
    /// Actual owned bytes and their observed peak in the original UI budget.
    pub retained_bytes: QuotaUsage,
    /// Maximum bytes in one original UI asset.
    pub max_asset_bytes: QuotaAmount,
    /// Maximum verified filesystem manifest bytes.
    pub max_manifest_bytes: QuotaAmount,
    /// Maximum original relative asset path bytes.
    pub max_path_bytes: QuotaAmount,
    /// Maximum components of a validated asset path.
    pub max_depth: QuotaAmount,
    /// Maximum preparation lifetime before startup confirmation.
    pub prepare_timeout_ms: QuotaAmount,
    /// Maximum charged byte-work of the original UI preparation.
    pub max_work_bytes: QuotaAmount,
    /// Original native preparation worker reservation.
    pub native_worker_bytes: QuotaAmount,
    /// Filesystem manifest length when the original source uses a physical manifest.
    pub manifest_bytes: Option<QuotaAmount>,
    /// Largest accepted source asset.
    pub largest_asset_bytes: QuotaAmount,
    /// Largest validated relative path.
    pub largest_path_bytes: QuotaAmount,
    /// Largest validated number of path components.
    pub deepest_path: QuotaAmount,
    /// Byte-work charged by the original successful preparation.
    pub preparation_work_bytes: QuotaAmount,
    /// Worker time for the original asset preparation.
    pub preparation_elapsed_ms: QuotaAmount,
    /// Largest original retained charge observed during preparation.
    pub preparation_retained_peak: QuotaAmount,
    /// Requests refused at the original response workspace reservation.
    pub refused_retained_reservations: QuotaAmount,
}

impl WebUiPreparationQuotaSnapshot {
    /// Confirm the desired configuration from the original serving owner.
    pub fn has_policy(&self, policy: &WebUiLimits) -> bool {
        WebUiPreparationQuotaKey::ALL
            .iter()
            .all(|&key| key.running(self) == key.configured(policy))
    }
}

/// Observe the original budget and preparation metadata without retaining the asset tree.
pub trait WebUiQuotaSource: Send + Sync {
    /// Read the actual published UI preparation and retained charges.
    fn sample_ui_preparation(&self) -> Option<WebUiPreparationQuotaSnapshot>;

    /// Read the original static response bounds and measurements.
    fn sample_ui_response(&self) -> Option<WebUiResponseQuotaSnapshot>;
}
