//! Startup policy for the original engineering page output, with independent live readback.

use super::{
    GlobalQuotaKey, GlobalQuotaPatch, GlobalQuotaResource, QuotaAmount, QuotaEffectMode, QuotaUnit,
};
use crate::domain::resource_quota::engineering_admission::EngineeringAdmissionQuotaSnapshot;
use crate::settings::{EngineeringBrowseQuotaLimits, EngineeringSettings, Settings};
use ng_gateway_error::NGResult;
use serde::{Deserialize, Serialize};

/// Scalar bounds used by the existing engineering page producers.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum EngineeringBrowseQuotaKey {
    /// Maximum requested item count of one page.
    MaxPreviewPage,
    /// Maximum bytes reserved before a page is assembled.
    MaxBrowseBytes,
}

impl EngineeringBrowseQuotaKey {
    /// Read the installed value from the original engineering service.
    pub fn running(self, sample: &EngineeringAdmissionQuotaSnapshot) -> QuotaAmount {
        match self {
            Self::MaxPreviewPage => sample.max_preview_page,
            Self::MaxBrowseBytes => sample.max_browse_bytes,
        }
    }
}

impl GlobalQuotaKey for EngineeringBrowseQuotaKey {
    type Values = EngineeringBrowseQuotaLimits;
    const ALL: &'static [Self] = &[Self::MaxPreviewPage, Self::MaxBrowseBytes];

    fn as_str(self) -> &'static str {
        match self {
            Self::MaxPreviewPage => "max_preview_page",
            Self::MaxBrowseBytes => "max_browse_bytes",
        }
    }

    fn effect(self) -> QuotaEffectMode {
        QuotaEffectMode::RestartProcess
    }

    fn unit(self) -> QuotaUnit {
        match self {
            Self::MaxPreviewPage => QuotaUnit::Count,
            Self::MaxBrowseBytes => QuotaUnit::Bytes,
        }
    }

    fn bounds(self) -> (QuotaAmount, QuotaAmount) {
        match self {
            Self::MaxPreviewPage => (
                QuotaAmount(1),
                EngineeringBrowseQuotaLimits::MAX_PAGE_ITEMS.into(),
            ),
            Self::MaxBrowseBytes => (
                EngineeringBrowseQuotaLimits::MIN_PAGE_BYTES.into(),
                EngineeringBrowseQuotaLimits::MAX_PAGE_BYTES.into(),
            ),
        }
    }

    fn configured(self, policy: &Self::Values) -> QuotaAmount {
        match self {
            Self::MaxPreviewPage => policy.max_preview_page.into(),
            Self::MaxBrowseBytes => policy.max_browse_bytes.into(),
        }
    }
}

/// Edit the original engineering page settings via the existing singleton writer.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct EngineeringBrowseQuotaPatch {
    /// Desired item bound for a single page request.
    pub max_preview_page: Option<QuotaAmount>,
    /// Desired byte bound for a single page.
    pub max_browse_bytes: Option<QuotaAmount>,
}

impl GlobalQuotaPatch for EngineeringBrowseQuotaPatch {
    type Values = EngineeringBrowseQuotaLimits;
    type Key = EngineeringBrowseQuotaKey;
    const TABLE_PATH: &'static [&'static str] = &["general", "engineering"];
    const RESOURCE: GlobalQuotaResource = GlobalQuotaResource::EngineeringBrowse;
    const REQUIRES_PROCESS_RESTART: bool = true;

    fn values(settings: &Settings) -> Self::Values {
        EngineeringBrowseQuotaLimits::from(&settings.general.engineering)
    }

    fn defaults() -> Self::Values {
        EngineeringBrowseQuotaLimits::from(&EngineeringSettings::default())
    }

    fn validate(policy: &Self::Values) -> NGResult<()> {
        policy.validate()
    }

    fn entries(self) -> impl Iterator<Item = (Self::Key, QuotaAmount)> {
        [self.max_preview_page, self.max_browse_bytes]
            .into_iter()
            .zip(Self::Key::ALL.iter().copied())
            .filter_map(|(value, key)| value.map(|value| (key, value)))
    }

    fn desired(self, mut policy: Self::Values) -> NGResult<Self::Values> {
        for (key, amount) in self.entries() {
            let native = usize::try_from(amount.0)?;
            match key {
                EngineeringBrowseQuotaKey::MaxPreviewPage => policy.max_preview_page = native,
                EngineeringBrowseQuotaKey::MaxBrowseBytes => policy.max_browse_bytes = native,
            }
        }
        policy.validate()?;
        Ok(policy)
    }
}

impl EngineeringAdmissionQuotaSnapshot {
    /// Confirm both page bounds installed by the new engineering service.
    pub fn has_browse_policy(&self, policy: &EngineeringBrowseQuotaLimits) -> bool {
        EngineeringBrowseQuotaKey::ALL
            .iter()
            .all(|key| key.running(self) == key.configured(policy))
    }
}
