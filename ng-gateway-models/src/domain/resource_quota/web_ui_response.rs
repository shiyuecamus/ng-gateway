//! Startup bounds and observations of the original static UI response path.

use super::{
    GlobalQuotaKey, GlobalQuotaPatch, GlobalQuotaResource, QuotaAmount, QuotaEffectMode, QuotaUnit,
};
use crate::settings::{Settings, WebUiLimits};
use chrono::{DateTime, Utc};
use ng_gateway_error::NGResult;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

/// Original static UI response field identities.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum WebUiResponseQuotaKey {
    /// Raw path length admitted before UI request processing.
    MaxRequestPathBytes,
    /// Aggregate bytes of the original conditional, range, and encoding headers.
    MaxConditionalHeaderBytes,
    /// Byte limit for a considered Range header.
    MaxRangeHeaderBytes,
    /// Maximum requested ranges before merging.
    MaxRanges,
    /// Maximum encoded multipart boundary metadata.
    MaxResponseMetadataBytes,
    /// Original preparation deadline for one static response.
    RequestTimeoutMs,
}

impl WebUiResponseQuotaKey {
    /// Read the actual installed field.
    pub fn running(self, sample: &WebUiResponseQuotaSnapshot) -> QuotaAmount {
        match self {
            Self::MaxRequestPathBytes => sample.max_request_path_bytes,
            Self::MaxConditionalHeaderBytes => sample.max_conditional_header_bytes,
            Self::MaxRangeHeaderBytes => sample.max_range_header_bytes,
            Self::MaxRanges => sample.max_ranges,
            Self::MaxResponseMetadataBytes => sample.max_response_metadata_bytes,
            Self::RequestTimeoutMs => sample.request_timeout_ms,
        }
    }
}

impl GlobalQuotaKey for WebUiResponseQuotaKey {
    type Values = WebUiLimits;
    const ALL: &'static [Self] = &[
        Self::MaxRequestPathBytes,
        Self::MaxConditionalHeaderBytes,
        Self::MaxRangeHeaderBytes,
        Self::MaxRanges,
        Self::MaxResponseMetadataBytes,
        Self::RequestTimeoutMs,
    ];

    fn as_str(self) -> &'static str {
        match self {
            Self::MaxRequestPathBytes => "max_request_path_bytes",
            Self::MaxConditionalHeaderBytes => "max_conditional_header_bytes",
            Self::MaxRangeHeaderBytes => "max_range_header_bytes",
            Self::MaxRanges => "max_ranges",
            Self::MaxResponseMetadataBytes => "max_response_metadata_bytes",
            Self::RequestTimeoutMs => "request_timeout_ms",
        }
    }

    fn effect(self) -> QuotaEffectMode {
        QuotaEffectMode::RestartProcess
    }

    fn unit(self) -> QuotaUnit {
        match self {
            Self::MaxRanges => QuotaUnit::Count,
            Self::RequestTimeoutMs => QuotaUnit::Milliseconds,
            _ => QuotaUnit::Bytes,
        }
    }

    fn bounds(self) -> (QuotaAmount, QuotaAmount) {
        let native = (usize::MAX as u64).min(i64::MAX as u64);
        let maximum = match self {
            Self::MaxRequestPathBytes => (((usize::MAX - 1024) / 4) as u64).min(native),
            Self::MaxConditionalHeaderBytes => (((usize::MAX - 8192) / 64) as u64).min(native),
            Self::MaxRanges => 128,
            Self::RequestTimeoutMs => 300_000,
            _ => native,
        };
        (QuotaAmount(1), QuotaAmount(maximum))
    }

    fn configured(self, policy: &Self::Values) -> QuotaAmount {
        match self {
            Self::MaxRequestPathBytes => policy.max_request_path_bytes.into(),
            Self::MaxConditionalHeaderBytes => policy.max_conditional_header_bytes.into(),
            Self::MaxRangeHeaderBytes => policy.max_range_header_bytes.into(),
            Self::MaxRanges => policy.max_ranges.into(),
            Self::MaxResponseMetadataBytes => policy.max_response_metadata_bytes.into(),
            Self::RequestTimeoutMs => QuotaAmount(policy.request_timeout_ms),
        }
    }
}

/// Typed edit of the existing per-request static UI limits.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct WebUiResponseQuotaPatch {
    /// Raw path length admitted before UI request processing.
    pub max_request_path_bytes: Option<QuotaAmount>,
    /// Aggregate bytes of the original conditional, range, and encoding headers.
    pub max_conditional_header_bytes: Option<QuotaAmount>,
    /// Byte limit for a considered Range header.
    pub max_range_header_bytes: Option<QuotaAmount>,
    /// Maximum requested ranges before merging.
    pub max_ranges: Option<QuotaAmount>,
    /// Maximum encoded multipart boundary metadata.
    pub max_response_metadata_bytes: Option<QuotaAmount>,
    /// Original preparation deadline for one static response.
    pub request_timeout_ms: Option<QuotaAmount>,
}

impl GlobalQuotaPatch for WebUiResponseQuotaPatch {
    type Values = WebUiLimits;
    type Key = WebUiResponseQuotaKey;
    const TABLE_PATH: &'static [&'static str] = &["web", "ui", "limits"];
    const RESOURCE: GlobalQuotaResource = GlobalQuotaResource::WebUiResponse;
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
            self.max_request_path_bytes,
            self.max_conditional_header_bytes,
            self.max_range_header_bytes,
            self.max_ranges,
            self.max_response_metadata_bytes,
            self.request_timeout_ms,
        ]
        .into_iter()
        .zip(Self::Key::ALL.iter().copied())
        .filter_map(|(value, key)| value.map(|value| (key, value)))
    }

    fn desired(self, mut policy: Self::Values) -> NGResult<Self::Values> {
        for (key, amount) in self.entries() {
            match key {
                WebUiResponseQuotaKey::MaxRequestPathBytes => {
                    policy.max_request_path_bytes = usize::try_from(amount.0)?;
                }
                WebUiResponseQuotaKey::MaxConditionalHeaderBytes => {
                    policy.max_conditional_header_bytes = usize::try_from(amount.0)?;
                }
                WebUiResponseQuotaKey::MaxRangeHeaderBytes => {
                    policy.max_range_header_bytes = usize::try_from(amount.0)?;
                }
                WebUiResponseQuotaKey::MaxRanges => {
                    policy.max_ranges = usize::try_from(amount.0)?;
                }
                WebUiResponseQuotaKey::MaxResponseMetadataBytes => {
                    policy.max_response_metadata_bytes = usize::try_from(amount.0)?;
                }
                WebUiResponseQuotaKey::RequestTimeoutMs => {
                    policy.request_timeout_ms = amount.0;
                }
            }
        }
        policy.validate()?;
        Ok(policy)
    }
}

/// Active per-request bounds and original response decisions without request data.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct WebUiResponseQuotaSnapshot {
    /// Active UI owner identity.
    pub owner_id: Uuid,
    /// Immutable installed policy revision.
    pub policy_revision: QuotaAmount,
    /// UTC time of this observation.
    pub sampled_at: DateTime<Utc>,
    /// Whether the originally prepared UI still accepts work.
    pub accepting: bool,
    /// Largest decoded relative asset path plus the required leading slash.
    pub min_asset_request_path_bytes: QuotaAmount,
    /// Raw path length admitted before UI request processing.
    pub max_request_path_bytes: QuotaAmount,
    /// Aggregate bytes of the original conditional, range, and encoding headers.
    pub max_conditional_header_bytes: QuotaAmount,
    /// Byte limit for a considered Range header.
    pub max_range_header_bytes: QuotaAmount,
    /// Maximum requested ranges before merging.
    pub max_ranges: QuotaAmount,
    /// Maximum encoded multipart boundary metadata.
    pub max_response_metadata_bytes: QuotaAmount,
    /// Original preparation deadline for one static response.
    pub request_timeout_ms: QuotaAmount,
    /// Largest raw request path admitted.
    pub peak_path_bytes: QuotaAmount,
    /// Largest aggregate conditional request header charge admitted.
    pub peak_conditional_bytes: QuotaAmount,
    /// Largest considered Range header admitted.
    pub peak_range_header_bytes: QuotaAmount,
    /// Largest requested range count admitted.
    pub peak_ranges: QuotaAmount,
    /// Largest successful multipart metadata charge.
    pub peak_multipart_metadata_bytes: QuotaAmount,
    /// Longest observed synchronous response preparation.
    pub peak_assembly_ms: QuotaAmount,
    /// Original path cap decisions.
    pub refused_path: QuotaAmount,
    /// Original conditional and content negotiation header byte cap decisions.
    pub refused_conditional_headers: QuotaAmount,
    /// Original per-Range byte cap decisions.
    pub refused_range_header: QuotaAmount,
    /// Original raw range-count decisions.
    pub refused_ranges: QuotaAmount,
    /// Original multipart metadata-size decisions.
    pub refused_multipart_metadata: QuotaAmount,
    /// Original response preparation deadlines, excluding cancellation.
    pub refused_deadline: QuotaAmount,
}

impl WebUiResponseQuotaSnapshot {
    /// Confirm the startup fields against the existing response owner.
    pub fn has_policy(&self, policy: &WebUiLimits) -> bool {
        WebUiResponseQuotaKey::ALL
            .iter()
            .all(|&key| key.running(self) == key.configured(policy))
    }
}
