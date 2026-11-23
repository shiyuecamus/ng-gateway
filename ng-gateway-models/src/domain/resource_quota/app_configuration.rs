//! Source catalog and original runtime observations for northward app configuration.

use super::{
    GlobalQuotaKey, GlobalQuotaPatch, GlobalQuotaResource, QuotaAmount, QuotaEffectMode, QuotaUnit,
    QuotaUsage,
};
use crate::settings::{AppConfigurationSettings, Settings};
use chrono::{DateTime, Utc};
use ng_gateway_error::{NGError, NGResult};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

/// Startup fields consumed by the original app publication and input owners.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum AppConfigurationQuotaKey {
    /// Concurrent admitted publications or subscription changes.
    MaxPending,
    /// Maximum individual serialized app configuration request.
    MaxRequestBytes,
}

impl AppConfigurationQuotaKey {
    /// Sample the real running policy independently of configured values.
    pub fn running(self, sample: &AppConfigurationQuotaSnapshot) -> QuotaAmount {
        match self {
            Self::MaxPending => sample.pending.limit,
            Self::MaxRequestBytes => sample.max_request_bytes,
        }
    }
}

impl GlobalQuotaKey for AppConfigurationQuotaKey {
    type Values = AppConfigurationSettings;
    const ALL: &'static [Self] = &[Self::MaxPending, Self::MaxRequestBytes];

    fn as_str(self) -> &'static str {
        match self {
            Self::MaxPending => "max_pending",
            Self::MaxRequestBytes => "max_request_bytes",
        }
    }

    fn effect(self) -> QuotaEffectMode {
        QuotaEffectMode::RestartProcess
    }

    fn unit(self) -> QuotaUnit {
        match self {
            Self::MaxPending => QuotaUnit::Count,
            Self::MaxRequestBytes => QuotaUnit::Bytes,
        }
    }

    fn bounds(self) -> (QuotaAmount, QuotaAmount) {
        match self {
            Self::MaxPending => (QuotaAmount(1), AppConfigurationSettings::MAX_PENDING.into()),
            Self::MaxRequestBytes => (
                AppConfigurationSettings::MIN_REQUEST_BYTES.into(),
                AppConfigurationSettings::MAX_REQUEST_BYTES.into(),
            ),
        }
    }

    fn configured(self, policy: &Self::Values) -> QuotaAmount {
        match self {
            Self::MaxPending => policy.max_pending,
            Self::MaxRequestBytes => policy.max_request_bytes,
        }
        .into()
    }
}

/// Editable policy for the original count and individual app configuration request size.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct AppConfigurationQuotaPatch {
    /// Desired admitted publication count after a verified process restart.
    pub max_pending: Option<QuotaAmount>,
    /// Desired individual encoded request size after a verified process restart.
    pub max_request_bytes: Option<QuotaAmount>,
}

impl GlobalQuotaPatch for AppConfigurationQuotaPatch {
    type Values = AppConfigurationSettings;
    type Key = AppConfigurationQuotaKey;
    const TABLE_PATH: &'static [&'static str] = &["general", "northward", "app_configuration"];
    const RESOURCE: GlobalQuotaResource = GlobalQuotaResource::NorthwardAppConfiguration;
    const REQUIRES_PROCESS_RESTART: bool = true;

    fn values(settings: &Settings) -> Self::Values {
        settings.general.northward.app_configuration
    }

    fn defaults() -> Self::Values {
        AppConfigurationSettings::default()
    }

    fn validate(policy: &Self::Values) -> NGResult<()> {
        policy.validate()
    }

    fn entries(self) -> impl Iterator<Item = (Self::Key, QuotaAmount)> {
        [self.max_pending, self.max_request_bytes]
            .into_iter()
            .zip(Self::Key::ALL.iter().copied())
            .filter_map(|(value, key)| value.map(|value| (key, value)))
    }

    fn desired(self, mut previous: Self::Values) -> NGResult<Self::Values> {
        for (key, value) in self.entries() {
            let (min, max) = key.bounds();
            if !(min.0..=max.0).contains(&value.0) {
                return Err(NGError::ConfigurationError(format!(
                    "{} is outside the supported range",
                    key.as_str()
                )));
            }
            let value = usize::try_from(value.0)?;
            match key {
                AppConfigurationQuotaKey::MaxPending => previous.max_pending = value,
                AppConfigurationQuotaKey::MaxRequestBytes => previous.max_request_bytes = value,
            }
        }
        previous.validate()?;
        Ok(previous)
    }
}

/// Actual counts for the owner that retains app configuration publication work.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AppConfigurationQuotaSnapshot {
    /// Identity of the running original publication owner.
    pub owner_id: Uuid,
    /// Actual startup policy revision of this owner.
    pub policy_revision: QuotaAmount,
    /// UTC time of the coherent original-owner sample.
    pub sampled_at: DateTime<Utc>,
    /// Whether the running owner can admit new work.
    pub accepting: bool,
    /// Work retained from admission through publication and reply handoff.
    pub pending: QuotaUsage,
    /// Individual encoded app configuration limit.
    pub max_request_bytes: QuotaAmount,
    /// Requests stopped at the original publication-count boundary.
    pub refused_pending: QuotaAmount,
    /// App configuration payloads refused by the original encoding step.
    pub refused_payload: QuotaAmount,
}

impl AppConfigurationQuotaSnapshot {
    /// Confirm startup activation against the actual publication owner.
    pub fn has_policy(&self, policy: &AppConfigurationSettings) -> bool {
        AppConfigurationQuotaKey::ALL
            .iter()
            .all(|key| key.running(self) == key.configured(policy))
    }
}
