//! Resource quota measurements from the original admission owner.

use self::{
    app_configuration::AppConfigurationQuotaSnapshot,
    auth_admission::AuthAdmissionQuotaSnapshot,
    authorization_policy::AuthorizationPolicyQuotaSnapshot,
    capability_admission::CapabilityAdmissionQuotaSnapshot,
    control_admission::ControlAdmissionQuotaSnapshot,
    engineering_admission::EngineeringAdmissionQuotaSnapshot,
    engineering_publication::EngineeringPublicationQuotaSnapshot,
    engineering_validator::EngineeringValidatorQuotaSnapshot,
    ethernet_capture::EthernetCaptureQuotaSnapshot,
    login_admission::LoginAdmissionQuotaSnapshot,
    native_libraries::NativeLibraryQuotaSnapshot,
    northward_queue::NorthwardEventQueueQuotaSnapshot,
    session_admission::SessionAdmissionQuotaSnapshot,
    southward_configuration::SouthwardConfigurationQuotaSnapshot,
    southward_materials::SouthwardMaterialQuotaSnapshot,
    southward_retained_state::SouthwardRetainedStateQuotaSnapshot,
    web_http_ingress::{HttpIngressQuotaSnapshot, QuotaManagementSnapshot},
    web_template_transport::WebTemplateTransportQuotaSnapshot,
    web_template_workbook::WebTemplateWorkbookQuotaSnapshot,
    web_tls::WebTlsQuotaSnapshot,
    web_ui_preparation::WebUiPreparationQuotaSnapshot,
    web_ui_response::WebUiResponseQuotaSnapshot,
    websocket_admission::WebSocketAdmissionQuotaSnapshot,
    websocket_traffic::WebSocketTrafficQuotaSnapshot,
};
use super::system_settings::SettingValueSource;
use crate::{
    authentication::AuthenticatedSessionLease,
    settings::{ExtensionStoreSettings, Settings},
    web::input::RequestInput,
};
use chrono::{DateTime, Utc};
use ng_gateway_error::{auth::AuthError, NGError, NGResult};
use serde::{de::DeserializeOwned, Deserialize, Serialize};
use serde_with::{serde_as, DisplayFromStr};
use std::sync::Arc;
use tokio::sync::watch;
use uuid::Uuid;

pub mod app_configuration;
pub mod auth_admission;
pub mod authorization_policy;
pub mod capability_admission;
pub mod control_admission;
pub mod engineering_admission;
pub mod engineering_assets;
pub mod engineering_browse;
pub mod engineering_comparison;
pub mod engineering_mapping;
pub mod engineering_publication;
pub mod engineering_source;
pub mod engineering_validator;
pub mod ethernet_capture;
pub mod login_admission;
pub mod native_libraries;
pub mod northward_app_queue;
pub mod northward_events;
pub mod northward_queue;
pub mod session_admission;
pub mod southward_configuration;
pub mod southward_materials;
pub mod southward_retained_state;
pub mod web_http_ingress;
pub mod web_template_transport;
pub mod web_template_workbook;
pub mod web_tls;
pub mod web_ui_preparation;
pub mod web_ui_response;
pub mod websocket_admission;
pub mod websocket_traffic;

/// An exact integer across the HTTP and JavaScript boundary.
#[serde_as]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(transparent)]
pub struct QuotaAmount(#[serde_as(as = "DisplayFromStr")] pub u64);

impl From<usize> for QuotaAmount {
    fn from(value: usize) -> Self {
        Self(value as u64)
    }
}

/// Exact live logical charges within one resource, including retained older work.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct QuotaUsage {
    /// The current admission bound.
    pub limit: QuotaAmount,
    /// The actual live charges in the original domain.
    pub used: QuotaAmount,
    /// The highest live charge since this owner was created.
    pub peak: QuotaAmount,
    /// Remaining space for new admissions, floored at zero when draining.
    pub available: QuotaAmount,
}

/// Categorical extension-storage refusal, independent of protocol or error message text.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ExtensionStoreRefusalReason {
    /// Pending operation-count limit, including work with a live result receipt.
    CountLimit,
    /// Total prepaid request and response backing limit.
    AggregateBytes,
    /// One encoded request would exceed its captured byte limit.
    RequestBytes,
    /// One encoded reply would exceed its captured byte limit.
    ResultBytes,
    /// Too many keys in one request.
    KeyCount,
    /// JSON depth or traversal-work admission refused the request.
    JsonWork,
    /// Original repository refused the combined row/key/byte result constraints.
    ResultBounds,
    /// The actual mailbox had no remaining slot.
    QueueFull,
}

/// A bounded diagnostic with no request keys, values or plugin secrets.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ExtensionStoreRefusal {
    /// Classified by the admission point that refused the request.
    pub reason: ExtensionStoreRefusalReason,
    /// Revision of the policy that actually rejected this request.
    pub policy_revision: QuotaAmount,
    /// Requested quantity, when the owner observed it in this resource's unit.
    pub requested: Option<QuotaAmount>,
    /// Applicable limit, when the rejection identifies one bound.
    pub limit: Option<QuotaAmount>,
    /// Current charge in that dimension, when applicable.
    pub used: Option<QuotaAmount>,
    /// Last observation's monotonic offset from creation of this owner.
    pub last_seen_ms: QuotaAmount,
    /// Consecutive refusals with the same resource, amount and policy.
    pub occurrences: QuotaAmount,
}

/// Runtime facts from the active extension-storage owner, shared by all app clients.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ExtensionStoreQuotaSnapshot {
    /// Lifetime identity of this specific owner, changed only by owner recreation.
    pub owner_id: Uuid,
    /// Wall-clock start of the peak and rejection count window.
    pub owner_created_at: DateTime<Utc>,
    /// Wall-clock instant of this coherent sample.
    pub sampled_at: DateTime<Utc>,
    /// Owner uptime at this sample, suitable for interpreting monotonic diagnostics.
    pub owner_uptime_ms: QuotaAmount,
    /// Applied runtime policy revision within this owner lifetime.
    pub policy_revision: QuotaAmount,
    /// Whether the actor currently accepts new work.
    pub accepting: bool,
    /// Whether outstanding charges exceed a newly lowered bound.
    pub draining: bool,
    /// Operations from admission through reply handover or retirement.
    pub pending: QuotaUsage,
    /// Conservative serialized request and result reservation, separate from RSS.
    pub bytes: QuotaUsage,
    /// Maximum encoded bytes per request, captured on the next admission.
    pub max_request_bytes: QuotaAmount,
    /// Maximum encoded bytes per result, captured on the next admission.
    pub max_result_bytes: QuotaAmount,
    /// Maximum keys per admitted operation.
    pub max_keys: QuotaAmount,
    /// Maximum JSON traversal depth per admitted operation.
    pub max_json_depth: QuotaAmount,
    /// Request lifetime captured at original admission.
    pub request_timeout_ms: QuotaAmount,
    /// Observed age of the oldest operation that still holds a charge.
    pub oldest_owner_age_ms: Option<QuotaAmount>,
    /// Time since the last actual owner retired, or null before the first retirement.
    pub last_retirement_age_ms: Option<QuotaAmount>,
    /// Successfully received replies from this owner. Failed, abandoned and unknown work do not count.
    pub successful_handoffs: QuotaAmount,
    /// Age of the most recent successful reply handover, or null before the first observed success.
    pub last_successful_handoff_age_ms: Option<QuotaAmount>,
    /// All refusals since the same owner was created, including evicted detail.
    pub refusals_total: QuotaAmount,
    /// Number of refusals whose detail aged out of the bounded in-memory window.
    pub refusals_evicted: QuotaAmount,
    /// Recent categorical refusals in observation order.
    pub recent_refusals: Vec<ExtensionStoreRefusal>,
}

impl ExtensionStoreQuotaSnapshot {
    /// Confirm all running limits against a policy, independently of occupancy and peaks.
    pub fn has_policy(&self, policy: &ExtensionStoreSettings) -> bool {
        ExtensionStoreQuotaKey::ALL
            .into_iter()
            .all(|key| key.running(self) == key.configured(policy))
    }
}

/// Live command and RPC event capacity shared across northward senders and processors.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct NorthwardEventsQuotaSnapshot {
    /// Lifetime identity of this original bus, including draining sender generations.
    pub owner_id: Uuid,
    /// Wall-clock instant of the sample.
    pub sampled_at: DateTime<Utc>,
    /// Revision of the actual policy on the original bus.
    pub policy_revision: QuotaAmount,
    /// The active event receiver is still open for sends.
    pub accepting: bool,
    /// Retained events, including events awaiting execution or reply handoff.
    pub pending: QuotaUsage,
    /// Encoded event bytes, measured in logical bytes independently of physical allocations.
    pub bytes: QuotaUsage,
    /// Execution slots that remain charged until their actual handlers exit.
    pub execution: QuotaUsage,
    /// Maximum encoded bytes applied when new validation starts.
    pub max_event_bytes: QuotaAmount,
    /// Maximum JSON depth applied when new validation starts.
    pub max_json_depth: QuotaAmount,
    /// Submissions refused at the original pending-count boundary.
    pub refused_pending: QuotaAmount,
    /// Submissions refused at the original aggregate byte boundary.
    pub refused_bytes: QuotaAmount,
    /// Submissions whose encoded event size exceeded the captured policy.
    pub refused_encoding: QuotaAmount,
    /// Submissions that exceeded captured JSON depth or traversal work.
    pub refused_json_work: QuotaAmount,
    /// Submissions deferred while the original physical queue is draining for replacement.
    pub refused_queue_drain: QuotaAmount,
    /// Existing work exceeds at least one of the current aggregate limits.
    pub draining: bool,
}

/// The original operating-system resident-memory measurement for the gateway process.
#[derive(Debug, Clone, Copy, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ProcessRssObservation {
    /// Resident bytes reported by the existing process sampler.
    pub bytes: QuotaAmount,
    /// Time at which the process sample was acquired.
    pub sampled_at: DateTime<Utc>,
}

/// Bounded gateway-scope resource observations published by the unified console API.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct GatewayQuotaSnapshot {
    /// Whole-process RSS from the original sampler, independently of logical quota charges.
    pub process_rss: Option<ProcessRssObservation>,
    /// The shared extension storage owner, if its current observation is available.
    pub extension_store: Option<ExtensionStoreQuotaSnapshot>,
    /// The original global event domain shared by all northward apps.
    pub northward_events: NorthwardEventsQuotaSnapshot,
    /// Physical mailbox owned by the actual northward command and RPC processor.
    pub northward_event_queue: NorthwardEventQueueQuotaSnapshot,
    /// Original owner for northward application configuration publication.
    pub northward_app_configuration: AppConfigurationQuotaSnapshot,
    /// Original retained latest state and intake staging domains across southward channels.
    pub southward_retained_state: SouthwardRetainedStateQuotaSnapshot,
    /// Original Southward configuration publication admission, if available.
    pub southward_configuration: Option<SouthwardConfigurationQuotaSnapshot>,
    /// Original Southward compiler/verification and retained material reservations.
    pub southward_materials: SouthwardMaterialQuotaSnapshot,
    /// Exclusive interface owners and their shared native/model/runtime bytes, if available.
    pub ethernet_capture: Option<EthernetCaptureQuotaSnapshot>,
    /// The original control preflight and execution admission domains.
    pub control_admission: ControlAdmissionQuotaSnapshot,
    /// Original process-resident native artifacts and bounded load jobs, if available.
    pub native_libraries: Option<NativeLibraryQuotaSnapshot>,
    /// Original engineering job, cache entry and model reservations, if available.
    pub engineering_admission: Option<EngineeringAdmissionQuotaSnapshot>,
    /// Durable charges of the original engineering publication writer.
    pub engineering_publication: EngineeringPublicationQuotaSnapshot,
    /// Original native validator policy and independent startup readiness.
    pub engineering_validator: EngineeringValidatorQuotaSnapshot,
    /// Original Web authentication and password CPU admission.
    pub auth_admission: AuthAdmissionQuotaSnapshot,
    /// Original HTTP arrival and read/parse admission, available after successful Web activation.
    pub http_ingress: Option<HttpIngressQuotaSnapshot>,
    /// Current independent quota management owner, when available.
    pub quota_management: Option<QuotaManagementSnapshot>,
    /// Installed login token buckets and physical account table, if sampleable.
    pub login_admission: Option<LoginAdmissionQuotaSnapshot>,
    /// Original persisted session issuance and in-process lease quotas.
    pub session_admission: SessionAdmissionQuotaSnapshot,
    /// Original authorization graph and its logical quotas, if sampleable.
    pub authorization_policy: Option<AuthorizationPolicyQuotaSnapshot>,
    /// The actual WebSocket ticket and connection owner after Web activation.
    pub websocket_admission: Option<WebSocketAdmissionQuotaSnapshot>,
    /// Original WebSocket traffic/ACK quotas from the same activated stream owner.
    pub websocket_traffic: Option<WebSocketTrafficQuotaSnapshot>,
    /// Activated static UI preparation and retained bytes, when enabled.
    pub web_ui_preparation: Option<WebUiPreparationQuotaSnapshot>,
    /// Per-response static UI policy and its actual decisions.
    pub web_ui_response: Option<WebUiResponseQuotaSnapshot>,
    /// Installed Web TLS policy and numeric admission from the active original listener.
    pub web_tls: Option<WebTlsQuotaSnapshot>,
    /// Jobs and transport limits from the actual template upload/export service.
    pub web_template_transport: Option<WebTemplateTransportQuotaSnapshot>,
    /// Original workbook decoder limits and completed parse observations.
    pub web_template_workbook: Option<WebTemplateWorkbookQuotaSnapshot>,
    /// Original host-owned capability observation count and retained reservation budget.
    pub capability_admission: CapabilityAdmissionQuotaSnapshot,
}

/// Exact editable keys in the startup ExtensionStore policy.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ExtensionStoreQuotaKey {
    /// Maximum admitted operations.
    MaxPending,
    /// Total request and result reservations.
    MaxBytes,
    /// Maximum serialized bytes of one request.
    MaxRequestBytes,
    /// Maximum serialized bytes of one result.
    MaxResultBytes,
    /// Maximum keys in one operation.
    MaxKeys,
    /// Maximum JSON depth of one admitted value.
    MaxJsonDepth,
    /// Deadline assigned when one operation is admitted.
    RequestTimeoutMs,
}

impl ExtensionStoreQuotaKey {
    /// Stable catalog order and complete set of configurable fields.
    pub const ALL: [Self; 7] = [
        Self::MaxPending,
        Self::MaxBytes,
        Self::MaxRequestBytes,
        Self::MaxResultBytes,
        Self::MaxKeys,
        Self::MaxJsonDepth,
        Self::RequestTimeoutMs,
    ];

    /// Read the corresponding value measured in the original runtime owner.
    pub fn running(self, snapshot: &ExtensionStoreQuotaSnapshot) -> QuotaAmount {
        match self {
            Self::MaxPending => snapshot.pending.limit,
            Self::MaxBytes => snapshot.bytes.limit,
            Self::MaxRequestBytes => snapshot.max_request_bytes,
            Self::MaxResultBytes => snapshot.max_result_bytes,
            Self::MaxKeys => snapshot.max_keys,
            Self::MaxJsonDepth => snapshot.max_json_depth,
            Self::RequestTimeoutMs => snapshot.request_timeout_ms,
        }
    }
}

impl GlobalQuotaKey for ExtensionStoreQuotaKey {
    type Values = ExtensionStoreSettings;
    const ALL: &'static [Self] = &ExtensionStoreQuotaKey::ALL;

    fn as_str(self) -> &'static str {
        match self {
            Self::MaxPending => "max_pending",
            Self::MaxBytes => "max_bytes",
            Self::MaxRequestBytes => "max_request_bytes",
            Self::MaxResultBytes => "max_result_bytes",
            Self::MaxKeys => "max_keys",
            Self::MaxJsonDepth => "max_json_depth",
            Self::RequestTimeoutMs => "request_timeout_ms",
        }
    }

    fn effect(self) -> QuotaEffectMode {
        match self {
            Self::MaxPending | Self::MaxBytes => QuotaEffectMode::HotAdmission,
            _ => QuotaEffectMode::HotNextOperation,
        }
    }

    fn unit(self) -> QuotaUnit {
        match self {
            Self::MaxPending | Self::MaxKeys => QuotaUnit::Count,
            Self::MaxBytes | Self::MaxRequestBytes | Self::MaxResultBytes => QuotaUnit::Bytes,
            Self::MaxJsonDepth => QuotaUnit::Depth,
            Self::RequestTimeoutMs => QuotaUnit::Milliseconds,
        }
    }

    fn bounds(self) -> (QuotaAmount, QuotaAmount) {
        let max_permits = ExtensionStoreSettings::MAX_PERMITS as u64;
        let min_result_bytes = ExtensionStoreSettings::MIN_RESULT_BYTES as u64;
        let (min, max) = match self {
            Self::MaxPending => (1, max_permits),
            Self::MaxBytes => (1 + min_result_bytes, max_permits),
            Self::MaxRequestBytes => (1, max_permits - min_result_bytes),
            Self::MaxResultBytes => (min_result_bytes, max_permits - 1),
            Self::MaxKeys => (1, ExtensionStoreSettings::MAX_KEYS as u64),
            Self::MaxJsonDepth => (1, ExtensionStoreSettings::MAX_JSON_DEPTH as u64),
            Self::RequestTimeoutMs => (1, ExtensionStoreSettings::MAX_REQUEST_TIMEOUT_MS),
        };
        (QuotaAmount(min), QuotaAmount(max))
    }

    fn configured(self, settings: &Self::Values) -> QuotaAmount {
        match self {
            Self::MaxPending => settings.max_pending.into(),
            Self::MaxBytes => settings.max_bytes.into(),
            Self::MaxRequestBytes => settings.max_request_bytes.into(),
            Self::MaxResultBytes => settings.max_result_bytes.into(),
            Self::MaxKeys => settings.max_keys.into(),
            Self::MaxJsonDepth => settings.max_json_depth.into(),
            Self::RequestTimeoutMs => QuotaAmount(settings.request_timeout_ms),
        }
    }
}

/// Families sharing the single selected gateway TOML and its journal.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum GlobalQuotaResource {
    /// Host-owned storage for northward plugins.
    #[default]
    ExtensionStore,
    /// Gateway command and RPC admission and execution.
    NorthwardEvents,
    /// Physical mailbox whose capacity changes after its original work joins.
    NorthwardEventQueue,
    /// Application configuration publication and its bounded original task registry.
    NorthwardAppConfiguration,
    /// Authoritative southward latest-state reservations.
    SouthwardRetainedState,
    /// Original Southward configuration publication count and byte budgets.
    SouthwardConfiguration,
    /// Original immutable resource material preparation.
    SouthwardMaterials,
    /// Original shared Ethernet capture native/model runtime admission.
    EthernetCapture,
    /// Original control preflight and execution admission.
    ControlAdmission,
    /// Original driver/plugin native image residency and loader reservations.
    NativeLibraries,
    /// Engineering CPU tasks, cached graphs and shared model bytes.
    EngineeringAdmission,
    /// Engineering file admission and logical durable original occupancy.
    EngineeringAssets,
    /// Original engineering page output occupancy and installed per-page bounds.
    EngineeringBrowse,
    /// Original independent per-job SCL and MMS comparison bounds.
    EngineeringComparison,
    /// Original mapping output and publication snapshot quotas.
    EngineeringMapping,
    /// Durable engineering publication count and logical byte allowance.
    EngineeringPublication,
    /// Original per-job engineering source work and scratch limits.
    EngineeringSource,
    /// Native XML validation deadlines, heap and captured output.
    EngineeringValidator,
    /// Original Web authentication worker and credential jobs.
    AuthAdmission,
    /// HTTP arrival, JSON policy and native work admission.
    HttpIngress,
    /// Original login token buckets and account tracking table.
    LoginAdmission,
    /// Original authentication sessions and their associated lease registry.
    SessionAdmission,
    /// Original authorization graph input limits and revision.
    AuthorizationPolicy,
    /// Original WebSocket ticket and connection limits.
    #[serde(rename = "websocket_admission")]
    WebSocketAdmission,
    /// Original WebSocket traffic and acknowledgement policy.
    #[serde(rename = "websocket_traffic")]
    WebSocketTraffic,
    /// Original static UI preparation and retained backing.
    WebUiPreparation,
    /// Existing per-request static UI response limits.
    WebUiResponse,
    /// Original Web TLS complete material admission.
    WebTlsPem,
    /// Original Web TLS material work and retained signing budgets.
    WebTlsWork,
    /// Original template upload and export work admission.
    WebTemplateTransport,
    /// Actual workbook decoder limits and decode admission.
    WebTemplateWorkbook,
    /// Original host capability observation admission and retained response backing.
    CapabilityAdmission,
}

impl GlobalQuotaResource {
    /// Stable family name in the original journal.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::ExtensionStore => "extension_store",
            Self::NorthwardEvents => "northward_events",
            Self::NorthwardEventQueue => "northward_event_queue",
            Self::NorthwardAppConfiguration => "northward_app_configuration",
            Self::SouthwardRetainedState => "southward_retained_state",
            Self::SouthwardConfiguration => "southward_configuration",
            Self::SouthwardMaterials => "southward_materials",
            Self::EthernetCapture => "ethernet_capture",
            Self::ControlAdmission => "control_admission",
            Self::NativeLibraries => "native_libraries",
            Self::EngineeringAdmission => "engineering_admission",
            Self::EngineeringAssets => "engineering_assets",
            Self::EngineeringBrowse => "engineering_browse",
            Self::EngineeringComparison => "engineering_comparison",
            Self::EngineeringMapping => "engineering_mapping",
            Self::EngineeringPublication => "engineering_publication",
            Self::EngineeringSource => "engineering_source",
            Self::EngineeringValidator => "engineering_validator",
            Self::AuthAdmission => "auth_admission",
            Self::HttpIngress => "http_ingress",
            Self::LoginAdmission => "login_admission",
            Self::SessionAdmission => "session_admission",
            Self::AuthorizationPolicy => "authorization_policy",
            Self::WebSocketAdmission => "websocket_admission",
            Self::WebSocketTraffic => "websocket_traffic",
            Self::WebUiPreparation => "web_ui_preparation",
            Self::WebUiResponse => "web_ui_response",
            Self::WebTlsPem => "web_tls_pem",
            Self::WebTlsWork => "web_tls_work",
            Self::WebTemplateTransport => "web_template_transport",
            Self::WebTemplateWorkbook => "web_template_workbook",
            Self::CapabilityAdmission => "capability_admission",
        }
    }
}

/// Scalar metadata shared by the real editable quota catalogs.
pub trait GlobalQuotaKey: Copy + Eq + Serialize + Send + Sync + 'static {
    /// Effective startup policy used by the owning subsystem.
    type Values;

    /// Stable catalog order for the complete family.
    const ALL: &'static [Self];

    /// Original TOML leaf and startup environment override suffix.
    fn as_str(self) -> &'static str;
    /// When the real owner starts using the field's value.
    fn effect(self) -> QuotaEffectMode;
    /// Unit of the field.
    fn unit(self) -> QuotaUnit;
    /// Bounds for one scalar, before applying cross-field validation.
    fn bounds(self) -> (QuotaAmount, QuotaAmount);
    /// Exact value the startup loader resolved.
    fn configured(self, policy: &Self::Values) -> QuotaAmount;
}

/// A closed delta for a real family of quotas managed by the selected TOML.
pub trait GlobalQuotaPatch:
    Copy + Eq + std::fmt::Debug + Serialize + DeserializeOwned + Send + Sync + 'static
{
    /// One complete policy validated by startup and the original live owner.
    type Values: Copy + Eq + std::fmt::Debug + Serialize + DeserializeOwned + Send + Sync;
    /// The exact set of editable TOML leaves.
    type Key: GlobalQuotaKey<Values = Self::Values>;

    /// Table path of the family within the startup TOML syntax tree.
    const TABLE_PATH: &'static [&'static str];
    /// Family identity carried across acknowledgement loss and restart.
    const RESOURCE: GlobalQuotaResource;
    /// Whether the original constructor is the only supported policy publisher.
    const REQUIRES_PROCESS_RESTART: bool = false;
    /// Keep existing resolved field values when the policy table has no fields in the file.
    const PRESERVE_ABSENT_TABLE_PROFILE: bool = false;

    /// The effective policy resolved by the original loader.
    fn values(settings: &Settings) -> Self::Values;
    /// Default policy before overrides and explicitly persisted values.
    fn defaults() -> Self::Values;
    /// Check a complete stored policy with the original startup invariants.
    fn validate(policy: &Self::Values) -> NGResult<()>;
    /// Iterate only the explicitly requested changes.
    fn entries(self) -> impl Iterator<Item = (Self::Key, QuotaAmount)>;
    /// Validate every bound and the final policy before it can reach the live owner.
    fn desired(self, previous: Self::Values) -> NGResult<Self::Values>;
}

/// How a committed configuration is activated by the existing owner.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum QuotaEffectMode {
    /// New admissions see this limit immediately; existing charges remain.
    HotAdmission,
    /// The next operation captures the policy; pending work keeps the old one.
    HotNextOperation,
    /// The original accepted work drains and joins before the replacement is published.
    HotAfterDrain,
    /// The next verified process start constructs the actual owner from this policy.
    RestartProcess,
}

/// Measurement unit shown alongside a quota.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum QuotaUnit {
    /// A discrete number of operations or keys.
    Count,
    /// Bytes of a serialized request, result, or reservation.
    Bytes,
    /// Structural nesting levels.
    Depth,
    /// Elapsed milliseconds.
    Milliseconds,
    /// Integral multiplier, such as the maximum expanded-to-compressed byte ratio.
    Ratio,
    /// Cumulative semantic work charged by an original compiler or validator.
    Work,
}

/// Current desired value and independent file/environment provenance for a field.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct QuotaField<Key> {
    /// The field's stable identity.
    pub key: Key,
    /// Measurement unit.
    pub unit: QuotaUnit,
    /// Effect on live work once the new policy is published.
    pub effect_mode: QuotaEffectMode,
    /// Smallest scalar value before cross-field validation.
    pub min: QuotaAmount,
    /// Largest scalar value before cross-field validation.
    pub max: QuotaAmount,
    /// Default value if neither the file nor environment supplies one.
    pub default: QuotaAmount,
    /// Value stored explicitly in the current TOML, if representable.
    pub persisted: Option<QuotaAmount>,
    /// Whether TOML explicitly contains this field, including unrepresentable values.
    pub file_value_present: bool,
    /// Actual startup policy value from defaults, file and then the environment.
    pub desired: QuotaAmount,
    /// The winning source.
    pub source: SettingValueSource,
    /// Actual environment key, when this field is locked by an override.
    pub env_key: Option<String>,
    /// Whether the file supports writing this field, independent of caller permission.
    pub writable: bool,
}

/// Readback of one configured quota family, independent of the live owner revision.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct QuotaConfiguration<Key> {
    /// SHA-256 of the exact selected startup file, null when it does not exist.
    pub source_hash: Option<String>,
    /// Catalog and configured/persisted values for this policy.
    pub fields: Vec<QuotaField<Key>>,
}

/// Configuration catalog and the ability to request a change from this session.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct QuotaCatalog<Key> {
    /// Policy values and exact source sampled from the selected startup file.
    #[serde(flatten)]
    pub configuration: QuotaConfiguration<Key>,
    /// Current server-side gateway configuration permission.
    pub can_configure: bool,
    /// Current channel read permission for the retained-state catalog.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub can_read_channels: Option<bool>,
    /// Current app read permission for the northward app configuration catalog.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub can_read_apps: Option<bool>,
    /// Whether the shared file journal can admit a new change, visible to configuration operators.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub writer_availability: Option<QuotaWriterAvailability>,
}

/// Observation of the original single file writer, independent of field-level permission.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum QuotaWriterAvailability {
    /// The journal can reserve a new change at the observed instant.
    Available,
    /// One prepared, saved or recovering change still owns the writer.
    ChangePending,
    /// All durable history slots are occupied.
    HistoryFull,
}

/// A field delta. Missing options preserve the corresponding policy and file value.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ExtensionStoreQuotaPatch {
    /// New maximum admitted operation count.
    pub max_pending: Option<QuotaAmount>,
    /// New aggregate reservation in bytes.
    pub max_bytes: Option<QuotaAmount>,
    /// New request bound.
    pub max_request_bytes: Option<QuotaAmount>,
    /// New result bound.
    pub max_result_bytes: Option<QuotaAmount>,
    /// New key count bound.
    pub max_keys: Option<QuotaAmount>,
    /// New JSON depth bound.
    pub max_json_depth: Option<QuotaAmount>,
    /// New operation lifetime.
    pub request_timeout_ms: Option<QuotaAmount>,
}

impl GlobalQuotaPatch for ExtensionStoreQuotaPatch {
    type Values = ExtensionStoreSettings;
    type Key = ExtensionStoreQuotaKey;
    const TABLE_PATH: &'static [&'static str] = &["general", "northward", "extension_store"];
    const RESOURCE: GlobalQuotaResource = GlobalQuotaResource::ExtensionStore;

    fn values(settings: &Settings) -> Self::Values {
        settings.general.northward.extension_store
    }

    fn defaults() -> Self::Values {
        ExtensionStoreSettings::default()
    }

    fn validate(policy: &Self::Values) -> NGResult<()> {
        policy.validate()
    }

    fn entries(self) -> impl Iterator<Item = (Self::Key, QuotaAmount)> {
        [
            self.max_pending,
            self.max_bytes,
            self.max_request_bytes,
            self.max_result_bytes,
            self.max_keys,
            self.max_json_depth,
            self.request_timeout_ms,
        ]
        .into_iter()
        .zip(ExtensionStoreQuotaKey::ALL)
        .filter_map(|(value, key)| value.map(|value| (key, value)))
    }

    fn desired(self, mut previous: Self::Values) -> NGResult<Self::Values> {
        for (key, value) in self.entries() {
            let (min, max) = key.bounds();
            let invalid = || {
                NGError::ConfigurationError(format!(
                    "{} is outside the supported range",
                    key.as_str()
                ))
            };
            if !(min.0..=max.0).contains(&value.0) {
                return Err(invalid());
            }
            let native = usize::try_from(value.0).map_err(|_| invalid())?;
            match key {
                ExtensionStoreQuotaKey::MaxPending => previous.max_pending = native,
                ExtensionStoreQuotaKey::MaxBytes => previous.max_bytes = native,
                ExtensionStoreQuotaKey::MaxRequestBytes => previous.max_request_bytes = native,
                ExtensionStoreQuotaKey::MaxResultBytes => previous.max_result_bytes = native,
                ExtensionStoreQuotaKey::MaxKeys => previous.max_keys = native,
                ExtensionStoreQuotaKey::MaxJsonDepth => previous.max_json_depth = native,
                ExtensionStoreQuotaKey::RequestTimeoutMs => previous.request_timeout_ms = value.0,
            }
        }
        previous.validate()?;
        Ok(previous)
    }
}

/// A bounded edit against both the original configuration source and the original runtime owner.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct QuotaEdit<Patch> {
    /// Expected hash of the selected TOML file, or null for an absent file.
    pub expected_source_hash: Option<String>,
    /// Expected quota owner incarnation.
    pub expected_owner_id: Uuid,
    /// Expected live admission revision within that owner.
    pub expected_policy_revision: QuotaAmount,
    /// Fields the caller requests to change.
    pub patch: Patch,
}

/// A projected field change, with current configuration and effective limit independently visible.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct QuotaDelta<Key> {
    /// Changed key.
    pub key: Key,
    /// Value that would be loaded from current settings.
    pub configured: QuotaAmount,
    /// Limit currently used by the existing owner.
    pub effective: QuotaAmount,
    /// Proposed value, subject to the commit preconditions.
    pub desired: QuotaAmount,
    /// Effect on new work after publication.
    pub effect_mode: QuotaEffectMode,
}

/// Preview computed from a real source sample and the same owner that would be updated.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct QuotaPreview<Key, Snapshot> {
    /// Exact per-field changes requested.
    pub delta: Vec<QuotaDelta<Key>>,
    /// Identity, limits, use, and diagnostics at preview time.
    pub running: Snapshot,
    /// Whether any live aggregate would be above the proposed bound.
    pub would_drain: bool,
    /// Count room projected for resources with a separate count boundary.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub projected_pending_available: Option<QuotaAmount>,
    /// Byte room projected for resources with encoded byte admission.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub projected_bytes_available: Option<QuotaAmount>,
    /// Execution room at the current occupancy for families with a separate execution budget.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub projected_execution_available: Option<QuotaAmount>,
    /// Remaining preflight count at the proposed limit, with current work still retained.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub projected_preflight_available: Option<QuotaAmount>,
    /// Remaining preflight bytes at the proposed limit, with current work still retained.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub projected_preflight_bytes_available: Option<QuotaAmount>,
    /// The physical cutover would need to join accepted work before it can finish.
    pub requires_queue_drain: bool,
    /// A changed policy will be loaded by the original startup constructor.
    pub requires_process_restart: bool,
}

/// Submit the same versioned edit with a stable, caller-generated idempotency key.
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct QuotaChangeRequest<Patch> {
    /// Reuse this ID for retries of this exact edit.
    pub request_id: Uuid,
    /// The confirmed source, runtime version, and requested fields.
    pub edit: QuotaEdit<Patch>,
}

/// Durable progress of an individual quota change.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
#[repr(i32)]
pub enum QuotaChangePhase {
    /// The before/after identity is durable; activation has not been recorded.
    Prepared = 1,
    /// The desired TOML was synchronized; the running owner still needs confirmation.
    DesiredCommitted = 2,
    /// The original runtime owner confirmed the resulting policy.
    Applied = 3,
    /// The selected source or uncommitted owner changed. An independent edit was preserved.
    SourceConflict = 4,
    /// Persistence returned an error; recovery must identify the actual file before retrying.
    RecoveryRequired = 5,
    /// Authority changed before replacing the file. The edit was not committed.
    PermissionRevoked = 6,
}

/// Exact owner acknowledgement stored independently of the current process and pressure state.
#[derive(Debug, Clone, Copy, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct QuotaPolicyWitness {
    /// Runtime owner that confirmed the new limit.
    pub owner_id: Uuid,
    /// Policy revision measured after publication or verified boot.
    pub policy_revision: QuotaAmount,
}

/// A captured grant checked again by the actual publisher after the old work drains.
pub struct QuotaPublicationGrant {
    session: Arc<AuthenticatedSessionLease>,
    revisions: watch::Receiver<i64>,
    revision: i64,
}

impl QuotaPublicationGrant {
    /// Bind the exact session and current authorization revision to one operation.
    pub fn new(
        session: Arc<AuthenticatedSessionLease>,
        revisions: watch::Receiver<i64>,
        revision: i64,
    ) -> Self {
        Self {
            session,
            revisions,
            revision,
        }
    }

    /// Check the original grant at the file, drain, and owner publication boundaries.
    pub fn check(&self) -> NGResult<()> {
        if self.session.cancellation.is_cancelled() {
            return Err(AuthError::InvalidSession.into());
        }
        if *self.revisions.borrow() != self.revision {
            return Err(AuthError::Forbidden.into());
        }
        Ok(())
    }
}

/// The original authority, request, and selected file identity for runtime publication.
pub struct QuotaApplyContext {
    /// Keep the real request alive through asynchronous drain and publication.
    pub request: RequestInput<()>,
    /// Current authorization must still validate when the owner applies a new policy.
    pub grant: QuotaPublicationGrant,
    /// Exact selected TOML bytes already synchronized by the original writer.
    pub confirmed_source_hash: String,
}

impl QuotaApplyContext {
    /// Fence effects using the original accepted input and the same live grant.
    pub fn check(&self) -> NGResult<()> {
        self.request.check()?;
        self.grant.check()
    }
}

/// The lifecycle work still needed by an already-synchronized configuration.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum QuotaPendingActivation {
    /// A later verified process start must load and confirm the new policy.
    ProcessRestart,
}

/// The state of a journaled edit, with no source content or private path.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct QuotaChangeReceipt<Patch> {
    /// Server-generated change ID.
    pub operation_id: Uuid,
    /// Whether the exact edit was saved and whether the actual owner acknowledged it.
    pub phase: QuotaChangePhase,
    /// An explicit saved state whose remaining action differs from online publication.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pending_activation: Option<QuotaPendingActivation>,
    /// SHA-256 before the proposed edit, or null for an absent file.
    pub source_before: Option<String>,
    /// Expected SHA-256 of the edited configuration.
    pub source_after: String,
    /// Exact fields proposed by the requester.
    pub patch: Patch,
    /// The observed runtime acknowledgement, if this operation reached applied.
    pub applied: Option<QuotaPolicyWitness>,
    /// UTC milliseconds when the server durably registered the intent.
    pub created_at_ms: QuotaAmount,
    /// UTC milliseconds of the last durable phase transition.
    pub updated_at_ms: QuotaAmount,
}
