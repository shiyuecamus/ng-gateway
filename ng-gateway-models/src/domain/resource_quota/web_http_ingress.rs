//! Original HTTP entry and native worker quota observations.

use super::{
    GlobalQuotaKey, GlobalQuotaPatch, GlobalQuotaResource, QuotaAmount, QuotaEffectMode, QuotaUnit,
    QuotaUsage,
};
use crate::{
    settings::{HttpIngressQuotaLimits, Settings, Web},
    web::input::RequestOrigin,
};
use chrono::{DateTime, Utc};
use ng_gateway_error::NGResult;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

/// Original API admission counters and installed JSON defaults.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct HttpIngressQuotaSnapshot {
    /// Stable identity of this process's concrete HTTP owner.
    pub owner_id: Uuid,
    /// Revision of the startup-only HTTP admission policy.
    pub policy_revision: QuotaAmount,
    /// Time when the original owner was sampled.
    pub sampled_at: DateTime<Utc>,
    /// Whether the original owner is still accepting requests.
    pub accepting: bool,
    /// Request slots from arrival through accepted work and output retirement.
    pub requests: QuotaUsage,
    /// Native work count including accepted children that are still retiring.
    pub native_work: QuotaUsage,
    /// Raw decoded body limit for the ordinary management JSON policy.
    pub management_json_bytes: QuotaAmount,
    /// Read and decode lifetime of ordinary management JSON after arrival.
    pub json_body_timeout_ms: QuotaAmount,
    /// Admissions refused by the original arrival count.
    pub refused_request_slots: QuotaAmount,
    /// Admitted arrival slots whose original state could not be allocated.
    pub refused_arrival_backing: QuotaAmount,
    /// Native children refused by the original native slot count.
    pub refused_native_slots: QuotaAmount,
    /// Typed JSON bodies refused by their applicable decoded size caps.
    pub refused_json_bytes: QuotaAmount,
    /// Typed JSON input or decoding missed its original request deadline.
    pub refused_json_deadline: QuotaAmount,
    /// Typed JSON input could not reserve its original backing or work.
    pub refused_json_capacity: QuotaAmount,
}

/// Actual independent quota-management host admission and paid source staging.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct QuotaManagementSnapshot {
    /// Same named management owner implements original HTTP ingress counters.
    #[serde(flatten)]
    pub ingress: HttpIngressQuotaSnapshot,
    /// Real independent management byte-domain charges.
    pub backing: QuotaUsage,
    /// Original source reservations refused by this management byte domain.
    pub refused_source_backing: QuotaAmount,
    /// Monotonic uptime of the original independent management owner.
    pub owner_uptime_ms: QuotaAmount,
    /// Successful authorized source reads handed to the original HTTP reply owner.
    pub successful_source_handoffs: QuotaAmount,
}

/// Shared read access to the real original listener-side quota owner.
pub trait HttpIngressQuotaSource: Send + Sync {
    /// Read the policy bound by the real HTTP activation.
    fn sample_http_ingress(&self) -> Option<HttpIngressQuotaSnapshot>;
}

/// The independent Web admission owner authorized to submit typed quota commands.
pub trait QuotaManagementSource: Send + Sync {
    /// Verify an admitted request originated from this exact active owner.
    fn owns_request_origin(&self, origin: &dyn RequestOrigin) -> bool;

    /// Observe the same admission implementation used for the independent quota lane.
    fn sample_quota_management(&self) -> Option<QuotaManagementSnapshot>;
}

/// Fields that the original HTTP and ordinary JSON owners install at boot.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum HttpIngressQuotaKey {
    /// Maximum original API arrivals owned through their output.
    MaxPendingRequests,
    /// Limit of the original ordinary JSON body extractor.
    ManagementJsonBytes,
    /// Original ordinary JSON input lifetime from request arrival.
    JsonBodyTimeoutMs,
}

impl HttpIngressQuotaKey {
    /// Read the same limit directly from the current bound Web owner.
    pub fn running(self, sample: &HttpIngressQuotaSnapshot) -> QuotaAmount {
        match self {
            Self::MaxPendingRequests => sample.requests.limit,
            Self::ManagementJsonBytes => sample.management_json_bytes,
            Self::JsonBodyTimeoutMs => sample.json_body_timeout_ms,
        }
    }
}

impl GlobalQuotaKey for HttpIngressQuotaKey {
    type Values = HttpIngressQuotaLimits;
    const ALL: &'static [Self] = &[
        Self::MaxPendingRequests,
        Self::ManagementJsonBytes,
        Self::JsonBodyTimeoutMs,
    ];

    fn as_str(self) -> &'static str {
        match self {
            Self::MaxPendingRequests => "max_pending_requests",
            Self::ManagementJsonBytes => "management_json_bytes",
            Self::JsonBodyTimeoutMs => "json_body_timeout_ms",
        }
    }

    fn effect(self) -> QuotaEffectMode {
        QuotaEffectMode::RestartProcess
    }

    fn unit(self) -> QuotaUnit {
        match self {
            Self::MaxPendingRequests => QuotaUnit::Count,
            Self::ManagementJsonBytes => QuotaUnit::Bytes,
            Self::JsonBodyTimeoutMs => QuotaUnit::Milliseconds,
        }
    }

    fn bounds(self) -> (QuotaAmount, QuotaAmount) {
        let (minimum, maximum) = match self {
            Self::MaxPendingRequests => (1, HttpIngressQuotaLimits::MAX_PENDING_REQUESTS as u64),
            Self::ManagementJsonBytes => (
                *HttpIngressQuotaLimits::JSON_BYTES.start() as u64,
                *HttpIngressQuotaLimits::JSON_BYTES.end() as u64,
            ),
            Self::JsonBodyTimeoutMs => (1, HttpIngressQuotaLimits::MAX_JSON_BODY_TIMEOUT_MS),
        };
        (QuotaAmount(minimum), QuotaAmount(maximum))
    }

    fn configured(self, policy: &Self::Values) -> QuotaAmount {
        match self {
            Self::MaxPendingRequests => policy.max_pending_requests.into(),
            Self::ManagementJsonBytes => policy.management_json_bytes.into(),
            Self::JsonBodyTimeoutMs => QuotaAmount(policy.json_body_timeout_ms),
        }
    }
}

/// Desired startup limits in the original Web settings table.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct HttpIngressQuotaPatch {
    /// New maximum pending API origins.
    pub max_pending_requests: Option<QuotaAmount>,
    /// New management JSON raw size.
    pub management_json_bytes: Option<QuotaAmount>,
    /// New input read and parse deadline.
    pub json_body_timeout_ms: Option<QuotaAmount>,
}

impl GlobalQuotaPatch for HttpIngressQuotaPatch {
    type Values = HttpIngressQuotaLimits;
    type Key = HttpIngressQuotaKey;
    const TABLE_PATH: &'static [&'static str] = &["web"];
    const RESOURCE: GlobalQuotaResource = GlobalQuotaResource::HttpIngress;
    const REQUIRES_PROCESS_RESTART: bool = true;

    fn values(settings: &Settings) -> Self::Values {
        HttpIngressQuotaLimits::from(&settings.web)
    }

    fn defaults() -> Self::Values {
        HttpIngressQuotaLimits::from(&Web::default())
    }

    fn validate(policy: &Self::Values) -> NGResult<()> {
        policy.validate()
    }

    fn entries(self) -> impl Iterator<Item = (Self::Key, QuotaAmount)> {
        [
            self.max_pending_requests,
            self.management_json_bytes,
            self.json_body_timeout_ms,
        ]
        .into_iter()
        .zip(Self::Key::ALL.iter().copied())
        .filter_map(|(value, key)| value.map(|value| (key, value)))
    }

    fn desired(self, mut policy: Self::Values) -> NGResult<Self::Values> {
        for (key, amount) in self.entries() {
            match key {
                HttpIngressQuotaKey::MaxPendingRequests => {
                    policy.max_pending_requests = usize::try_from(amount.0)?
                }
                HttpIngressQuotaKey::ManagementJsonBytes => {
                    policy.management_json_bytes = usize::try_from(amount.0)?
                }
                HttpIngressQuotaKey::JsonBodyTimeoutMs => policy.json_body_timeout_ms = amount.0,
            }
        }
        policy.validate()?;
        Ok(policy)
    }
}

impl HttpIngressQuotaSnapshot {
    /// Confirm that all installed Web fields match the desired boot policy.
    pub fn has_policy(&self, policy: &HttpIngressQuotaLimits) -> bool {
        HttpIngressQuotaKey::ALL
            .iter()
            .all(|key| key.running(self) == key.configured(policy))
    }
}
