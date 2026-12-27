//! Commissioning HTTP contracts. Every identifier is local to one installation.

mod observation;

use super::{
    channel::{ChannelConnectionPolicyView, ChannelCreateRequest},
    connection::DecimalU64,
    control::ControlKind,
};
use ng_gateway_models::{
    change::{NullablePatch, Patch},
    commissioning::{
        ComparisonClass, Disposition, EntryKind, EvidenceKind, Finding, ObservedValue, Protocol,
        SourceKind, VerificationState,
    },
    value::data_type::DataType,
};
use serde::{Deserialize, Serialize};
use serde_json::{value::RawValue, Value};
use uuid::Uuid;

/// An unchecked item is never a deletion from production.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum SelectionIntent {
    /// Keep existing exact matches, add new coordinates.
    Add,
    /// Explicit one-to-one read address replacement.
    Associate,
    /// Commit an explicitly reviewed object retirement.
    Remove,
    /// Deselect a draft candidate.
    Clear,
    /// Resolve a single row against a conflict actually shown in the comparison.
    Resolve,
}

/// A reviewed logical device, including its reference inside the draft.
#[derive(Debug, Deserialize, Serialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
pub struct DraftDevice {
    /// Reference used by selected rows in this draft.
    pub local_ref: String,
    /// Existing device identity when the target is already installed.
    pub device_id: Option<i32>,
    /// Reviewed display name.
    pub name: String,
    /// Model or protocol device kind.
    pub device_type: String,
    /// Connection-independent device fields.
    #[cfg_attr(test, schemars(with = "Option<super::schema::JsonValue>"))]
    pub driver_config: Option<Value>,
}

/// Local path component used to resume one owner-scoped draft.
#[derive(Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
#[serde(transparent)]
pub struct DraftIdentity(
    #[cfg_attr(test, schemars(schema_with = "super::schema::uuid_text_schema"))] pub Uuid,
);

/// Local creation with an idempotency key. Omit both IDs for a new gateway.
#[derive(Debug, Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
pub struct CreateDraft {
    /// Read-only reversal of one installed version. Excludes device and connection edits.
    pub restore: Option<RestoreRequest>,
    /// Caller-generated creation key, scoped to the account.
    #[cfg_attr(test, schemars(with = "String"))]
    pub request_id: Uuid,
    /// Supported driver family.
    #[cfg_attr(test, schemars(schema_with = "protocol_schema"))]
    pub protocol: Protocol,
    /// Original installed channel, when selected.
    pub channel_id: Option<i32>,
    /// Original installed device within this channel.
    pub device_id: Option<i32>,
    /// Optional uninstalled channel, without secret material.
    pub channel: Option<ChannelCreateRequest>,
    /// New or explicitly retained device bindings.
    #[serde(default)]
    pub devices: Vec<DraftDevice>,
}

/// Change only specified target fields. Omitted values retain their prior meaning.
#[derive(Debug, Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
pub struct UpdateDraft {
    /// Revision before this edit.
    pub expected_draft_rev: DecimalU64,
    /// Explicit null clears the draft channel without affecting production.
    #[serde(default)]
    #[cfg_attr(test, schemars(with = "Option<ChannelCreateRequest>"))]
    pub channel: NullablePatch<ChannelCreateRequest>,
    /// Complete replacement of local device bindings only.
    #[serde(default)]
    #[cfg_attr(test, schemars(with = "Vec<DraftDevice>"))]
    pub devices: Patch<Vec<DraftDevice>>,
}

/// One offline engineering declaration. It cannot supply a current observation.
#[derive(Debug, Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
pub struct ManualPoint {
    /// Human-facing name.
    pub name: String,
    /// Proposed persistent business key.
    pub key: String,
    /// Declared type, validated by the installed driver before publication.
    #[cfg_attr(test, schemars(with = "super::schema::DataTypeCode"))]
    pub data_type: DataType,
    /// Unit of the measurement.
    pub unit: Option<String>,
    /// Native address and conversion parameters.
    #[cfg_attr(test, schemars(with = "super::schema::JsonValue"))]
    pub driver_config: Value,
    /// Read, write, or read and write capability. Defaults to read.
    pub access_mode: Option<i16>,
    /// Native device identity when known.
    pub device: Option<String>,
}

/// Exactly one local source, without authority to submit an observed value.
#[derive(Debug, Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
pub struct AttachSource {
    /// Original draft revision.
    pub expected_draft_rev: DecimalU64,
    /// Visible provenance, kept separately from the content identity.
    pub label: String,
    /// Explicitly entered declarations.
    pub manual: Option<Vec<ManualPoint>>,
    /// The exact quoted JSON string is retained until the admitted CPU worker decodes it.
    #[cfg_attr(test, schemars(with = "Option<String>"))]
    pub project: Option<Box<RawValue>>,
    /// Digest of an existing SCL or MMS asset.
    pub asset_digest: Option<String>,
}

/// Literal filter applied to the same sealed source for browsing and bulk editing.
#[derive(Debug, Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
pub struct EntryFilter {
    /// Current session's inventory review for this exact source and draft revision.
    #[cfg_attr(test, schemars(with = "Option<String>"))]
    pub inventory_id: Option<Uuid>,
    /// Optional partition of the frozen inventory.
    #[serde(default)]
    #[cfg_attr(test, schemars(schema_with = "inventory_partition"))]
    pub disposition: Option<Disposition>,
    /// Native traversal parent.
    pub parent: Option<String>,
    /// Search for literal name or address text.
    pub search: Option<String>,
    /// Optional directory role.
    #[cfg_attr(test, schemars(with = "Option<String>"))]
    pub purpose: Option<EntryKind>,
    /// Include only rows already selected.
    #[serde(default)]
    pub selected_only: bool,
}

/// Deliberate per-item settings. Null explicitly clears an optional conversion.
#[derive(Debug, Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
pub struct EditChoice {
    /// Draft-local logical device reference.
    pub device_ref: String,
    /// Existing point identity for explicit association or removal.
    pub existing_id: Option<i32>,
    /// Reviewed name override.
    pub name: Option<String>,
    /// Key for a new point or action only.
    pub key: Option<String>,
    /// Override when the original type is unknown.
    #[cfg_attr(test, schemars(with = "Option<super::schema::DataTypeCode>"))]
    pub data_type: Option<DataType>,
    /// Explicit read/write choice.
    pub access_mode: Option<i16>,
    /// Change, retain or clear unit.
    #[serde(default)]
    #[cfg_attr(test, schemars(with = "Option<String>"))]
    pub unit: NullablePatch<String>,
    /// Change, retain or clear affine multiplier.
    #[serde(default)]
    #[cfg_attr(test, schemars(with = "Option<f64>"))]
    pub scale: NullablePatch<f64>,
    /// Change, retain or clear affine offset.
    #[serde(default)]
    #[cfg_attr(test, schemars(with = "Option<f64>"))]
    pub offset: NullablePatch<f64>,
    /// Change negation only if present.
    pub negate: Option<bool>,
    /// Exact additional native write binding.
    #[cfg_attr(test, schemars(with = "Option<super::schema::JsonValue>"))]
    pub write_binding: Option<Value>,
    /// Explicit same-device feedback conditions. Empty means no state feedback is promised.
    #[serde(default)]
    #[cfg_attr(test, schemars(with = "Vec<super::schema::JsonValue>"))]
    pub feedback: Vec<Value>,
    /// Applications with a specific requested execution grant.
    #[serde(default)]
    pub applications: Vec<i32>,
}

/// A complete partition of the overlapping site fields for exactly one candidate.
#[derive(Debug, Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
pub struct ConflictChoice {
    /// Host-issued review showing both values.
    #[cfg_attr(test, schemars(with = "String"))]
    pub preview_id: Uuid,
    /// Start of the displayed conflict fragment.
    pub start: u32,
    /// Exact physical point shown in the review.
    pub point_id: i32,
    /// Fields retained as currently installed.
    pub installed: Vec<String>,
    /// Fields requiring explicit replacement by the proposed values.
    pub proposed: Vec<String>,
}

/// Select individual rows or a snapshot-wide predicate with explicit exclusions.
#[derive(Debug, Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
pub struct SelectEntries {
    /// Original draft revision.
    pub expected_draft_rev: DecimalU64,
    /// Host-issued identity of one sealed source.
    #[cfg_attr(test, schemars(with = "String"))]
    pub source_id: Uuid,
    /// Explicit positive source row numbers.
    pub ordinals: Option<Vec<u32>>,
    /// Snapshot-wide selection.
    pub filter: Option<EntryFilter>,
    /// Excluded ordinals within the filter.
    #[serde(default)]
    pub except: Vec<u32>,
    /// Only an explicit clear operation unselects rows.
    pub intent: SelectionIntent,
    /// Required for explicit selection. Cannot be supplied when clearing or resolving.
    pub choice: Option<EditChoice>,
    /// Required for resolution only.
    pub resolution: Option<ConflictChoice>,
}

/// Request a fresh review of one version before submission.
#[derive(Debug, Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
pub struct ReviewDraft {
    /// Original draft revision.
    pub expected_draft_rev: DecimalU64,
}

/// Confirm one reviewed snapshot without re-uploading a mutable topology.
#[derive(Debug, Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
pub struct SubmitChange {
    /// Idempotency key for this publication.
    #[cfg_attr(test, schemars(with = "String"))]
    pub change_id: Uuid,
    /// Host-assigned draft identifier.
    #[cfg_attr(test, schemars(with = "String"))]
    pub draft_id: Uuid,
    /// Original draft version.
    pub draft_rev: DecimalU64,
    /// Exact prior server preview.
    #[cfg_attr(test, schemars(with = "String"))]
    pub preview_id: Uuid,
    /// Full canonical digest from the review.
    pub preview_digest: String,
    /// Every displayed affected channel, in ascending order.
    pub confirmed_reconnect_channels: Vec<i32>,
}

/// Server-issued identity and latest confirmed draft head.
#[derive(Debug, Serialize)]
#[cfg_attr(test, derive(schemars::JsonSchema), schemars(deny_unknown_fields))]
pub struct DraftVersionView {
    /// Local draft identity.
    #[cfg_attr(test, schemars(with = "String"))]
    pub draft_id: Uuid,
    /// Confirmed revision.
    pub draft_rev: DecimalU64,
}

/// Connection intent for a channel not yet published.
#[derive(Debug, Serialize)]
#[cfg_attr(test, derive(schemars::JsonSchema), schemars(deny_unknown_fields))]
pub struct DraftChannelView {
    /// Channel name.
    pub name: String,
    /// Selected driver.
    pub driver_id: i32,
    /// Active or passive acquisition.
    pub collection_type: i16,
    /// Requested polling period.
    pub period: Option<u32>,
    /// Change-only or always.
    pub report_type: i16,
    /// Connection policy.
    pub connection_policy: ChannelConnectionPolicyView,
    /// Driver-specific public settings.
    #[cfg_attr(test, schemars(with = "super::schema::JsonValue"))]
    pub driver_config: Value,
    /// Intended initial state.
    pub status: i16,
}

/// Host-assigned acquisition identity and coverage.
#[derive(Debug, Serialize)]
#[cfg_attr(test, derive(schemars::JsonSchema), schemars(deny_unknown_fields))]
pub struct SourceView {
    /// Immutable source identity.
    #[cfg_attr(test, schemars(with = "String"))]
    pub source_id: Uuid,
    /// Actual origin.
    #[cfg_attr(test, schemars(schema_with = "source_schema"))]
    pub kind: SourceKind,
    /// Original display name.
    pub label: String,
    /// SHA-256 identity of the input.
    pub digest: String,
    /// Available catalog original.
    pub asset_digest: Option<String>,
    /// Host-stamped service address when this came from a temporary connection.
    pub endpoint: Option<String>,
    /// Reception time in milliseconds.
    pub created_ms: DecimalU64,
    /// Number in this acquisition only.
    pub entries: u32,
    /// Number of unadopted rows released after publication.
    pub retired: u32,
    /// Whether the requested scope was fully traversed.
    pub complete: bool,
    /// Recorded coverage losses.
    pub gaps: u32,
    /// Reason for a partial result.
    pub reason: Option<String>,
    /// Acquisition generation.
    pub generation: Option<String>,
    /// First admitted observation.
    pub first: Option<String>,
    /// End of the observation interval.
    pub last: Option<String>,
    /// Native IEC 104 receipt for this one isolated request.
    pub interrogation: Option<InterrogationView>,
}

/// IEC 104 service receipt, distinct from completeness of the returned monitoring data.
#[derive(Debug, Serialize)]
#[cfg_attr(test, derive(schemars::JsonSchema), schemars(deny_unknown_fields))]
pub struct InterrogationView {
    /// Station address.
    pub ca: u16,
    /// Read totals or general information.
    pub counter: bool,
    /// QCC or QOI.
    pub qualifier: u8,
    /// COT, N(S), N(R) at acceptance.
    pub acceptance: Option<[u16; 3]>,
    /// COT, N(S), N(R) on the final reply.
    pub termination: [u16; 3],
    /// A matching positive ACTTERM was observed.
    pub completed: bool,
}

/// A consistent local snapshot. This operation cannot open a device connection.
#[derive(Debug, Serialize)]
#[cfg_attr(test, derive(schemars::JsonSchema), schemars(deny_unknown_fields))]
pub struct DraftView {
    /// Archived revision proposed as a new commit.
    pub restored_from: Option<DecimalU64>,
    /// Only the current login can inspect its active job.
    #[cfg_attr(test, schemars(with = "Option<String>"))]
    pub task_id: Option<Uuid>,
    /// Eligible for a passive, local observation window.
    pub observable: bool,
    /// Non-production route that the host can presently consider.
    pub isolated_endpoint: Option<String>,
    /// The sealed IEC mapping selected for the next common review.
    #[cfg_attr(test, schemars(with = "Option<String>"))]
    pub engineering_source: Option<Uuid>,
    /// Host-issued draft identity.
    #[cfg_attr(test, schemars(with = "String"))]
    pub draft_id: Uuid,
    /// Current editable revision.
    pub draft_rev: DecimalU64,
    /// Selected driver family.
    #[cfg_attr(test, schemars(schema_with = "protocol_schema"))]
    pub protocol: Protocol,
    /// Referenced installation channel.
    pub channel_id: Option<i32>,
    /// Referenced installation device.
    pub device_id: Option<i32>,
    /// Desired revision at creation.
    pub base_revision: Option<DecimalU64>,
    /// New channel settings, if supplied.
    pub channel: Option<DraftChannelView>,
    /// Local device bindings.
    pub devices: Vec<DraftDevice>,
    /// Sealed source inventory, including coverage gaps.
    pub sources: Vec<SourceView>,
    /// Selected items across pages.
    pub selected: u32,
    /// Previously committed submission.
    #[cfg_attr(test, schemars(with = "Option<String>"))]
    pub change_id: Option<Uuid>,
    /// Draft expiration.
    pub expires_ms: DecimalU64,
}

/// A recent draft summary without configuration data.
#[derive(Debug, Serialize)]
#[cfg_attr(test, derive(schemars::JsonSchema), schemars(deny_unknown_fields))]
pub struct DraftListItem {
    /// Archived revision proposed as a new commit.
    pub restored_from: Option<DecimalU64>,
    /// A committed item reopens its receipt. It cannot be edited as a draft.
    #[cfg_attr(test, schemars(with = "Option<String>"))]
    pub change_id: Option<Uuid>,
    /// Local identity.
    #[cfg_attr(test, schemars(with = "String"))]
    pub draft_id: Uuid,
    /// Editable revision.
    pub draft_rev: DecimalU64,
    /// Selected driver.
    #[cfg_attr(test, schemars(schema_with = "protocol_schema"))]
    pub protocol: Protocol,
    /// Previously installed channel.
    pub channel_id: Option<i32>,
    /// Previously installed device.
    pub device_id: Option<i32>,
    /// Target label when present.
    pub name: Option<String>,
    /// Number of selected items.
    pub selected: u32,
    /// Last resumable time.
    pub expires_ms: DecimalU64,
}

/// One native entry and its separate user overrides.
#[derive(Debug, Serialize)]
#[cfg_attr(test, derive(schemars::JsonSchema), schemars(deny_unknown_fields))]
pub struct EntryView {
    /// Non-authorizing, device-specific classification.
    pub assessment: Option<Assessment>,
    /// Stable index within this acquisition.
    pub ordinal: u32,
    /// Source coordinate.
    pub native_id: String,
    /// Directory parent.
    pub parent: String,
    /// Source label.
    pub label: String,
    /// Directory role.
    #[cfg_attr(test, schemars(schema_with = "entry_schema"))]
    pub purpose: EntryKind,
    /// Proposed business key.
    pub key: Option<String>,
    /// Declared logical type.
    #[cfg_attr(test, schemars(with = "Option<super::schema::DataTypeCode>"))]
    pub data_type: Option<DataType>,
    /// Engineering unit.
    pub unit: Option<String>,
    /// Evidence of read capability.
    pub readable: bool,
    /// Evidence of write capability without a user grant.
    pub writable: bool,
    /// Non-secret native engineering configuration.
    #[cfg_attr(test, schemars(with = "super::schema::JsonValue"))]
    pub configuration: Value,
    /// Inspection data only, never a production sample.
    #[serde(serialize_with = "observation::serialize")]
    #[cfg_attr(test, schemars(with = "Option<observation::SampleView<'static>>"))]
    pub sample: Option<ObservedValue>,
    /// Why a candidate cannot be selected.
    pub unavailable: Option<String>,
    /// Explicit reviewed override fields.
    #[cfg_attr(test, schemars(with = "Option<super::schema::JsonValue>"))]
    pub selection: Option<Value>,
}

/// A locally materialized window with a query-bound continuation.
#[derive(Debug, Serialize)]
#[cfg_attr(test, derive(schemars::JsonSchema), schemars(deny_unknown_fields))]
pub struct EntryPage {
    /// Sealed source.
    #[cfg_attr(test, schemars(with = "String"))]
    pub source_id: Uuid,
    /// Revision used for reading.
    pub draft_rev: DecimalU64,
    /// Exact ordered rows.
    pub entries: Vec<EntryView>,
    /// Opaque token for the next page.
    pub cursor: Option<String>,
}

/// Separate durable configuration and current activation outcome.
#[derive(Debug, Serialize)]
#[cfg_attr(test, derive(schemars::JsonSchema), schemars(deny_unknown_fields))]
pub struct ChannelOutcome {
    /// Installed channel.
    pub channel_id: i32,
    /// Version committed by the original change.
    pub target_revision: DecimalU64,
    /// Latest desired version.
    pub desired: Option<DecimalU64>,
    /// Most recently applied version.
    pub applied: Option<DecimalU64>,
    /// Activation state.
    pub state: Option<String>,
    /// Failure cause, when available.
    pub diagnostic: Option<String>,
    /// Latest observation window on this exact change.
    pub verification: Option<VerificationSummary>,
}

/// Visibility under the current account, re-evaluated on every lookup.
#[derive(Debug, Serialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum EvidenceAccess {
    /// Only aggregate state and counts.
    Summary,
    /// May read samples and start passive rechecks.
    Samples,
    /// May also request independent output readback.
    Readback,
}

/// A committed transaction and its per-channel outcomes.
#[derive(Debug, Serialize)]
#[cfg_attr(test, derive(schemars::JsonSchema), schemars(deny_unknown_fields))]
pub struct ChangeView {
    /// Authorization is always rechecked on the selected operation.
    pub evidence: EvidenceAccess,
    /// Publication idempotency identity.
    #[cfg_attr(test, schemars(with = "String"))]
    pub change_id: Uuid,
    /// Reviewed draft.
    #[cfg_attr(test, schemars(with = "String"))]
    pub draft_id: Uuid,
    /// Reviewed draft version.
    pub draft_rev: DecimalU64,
    /// Commit timestamp.
    pub committed_ms: DecimalU64,
    /// All committed channel targets.
    pub channels: Vec<ChannelOutcome>,
}

/// The actor cannot create a connection in observation mode.
#[derive(Clone, Copy, Debug, Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum StartMode {
    /// A bounded local window on a real runtime.
    Observe,
    /// One temporally scoped connection on an approved lab interface.
    Connect,
}

/// Reserved, non-control operations at an isolated endpoint.
#[derive(Clone, Copy, Debug, Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum TaskOperationKind {
    /// List discovery services on the original peer only.
    Services,
    /// Enumerate the children of an explicit parent.
    Browse,
    /// General or group interrogation.
    General,
    /// Read-only counter interrogation.
    Counter,
    /// Isolated host-captured MMS domain directory and model.
    Mms,
}
/// Start one explicitly requested acquisition under an installed deployment policy.
#[derive(Debug, Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
pub struct StartTask {
    /// Exact frozen draft version.
    pub expected_draft_rev: DecimalU64,
    /// Choose existing traffic or a separately authorized lab endpoint.
    pub mode: StartMode,
    /// Finite observation or connection lease.
    pub duration_secs: u32,
    /// Optional native sub-scope for a passive observer.
    pub device: Option<String>,
    /// A single literal lab endpoint including its port.
    pub endpoint: Option<String>,
}

/// One explicit command sent to an accepted lab session.
#[derive(Debug, Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
pub struct TaskOperation {
    /// Original draft identifier.
    #[cfg_attr(test, schemars(with = "String"))]
    pub draft_id: Uuid,
    /// Expected draft head after the previous command.
    pub expected_draft_rev: DecimalU64,
    /// Select one operation.
    pub operation: TaskOperationKind,
    /// Stable directory coordinate.
    pub parent: Option<String>,
    /// Known station address, without broadcast.
    pub ca: Option<u16>,
    /// General interrogation qualifier or read-only counter group.
    pub qualifier: Option<u8>,
    /// One to 256 exact logical device names for an MMS capture. Omit for other commands.
    #[serde(
        default,
        deserialize_with = "super::engineering::request::capture_domains"
    )]
    #[cfg_attr(
        test,
        schemars(schema_with = "super::engineering::request::domains_schema")
    )]
    pub domains: Vec<String>,
}

/// The latest host task progress; polling does not issue native commands.
#[derive(Debug, Serialize)]
#[cfg_attr(test, derive(schemars::JsonSchema), schemars(deny_unknown_fields))]
pub struct TaskView {
    /// Unique session-bound job.
    #[cfg_attr(test, schemars(with = "String"))]
    pub task_id: Uuid,
    /// Bound draft.
    #[cfg_attr(test, schemars(with = "String"))]
    pub draft_id: Uuid,
    /// Current draft revision after any source publication.
    pub draft_rev: DecimalU64,
    /// Current lifecycle.
    pub phase: String,
    /// Actual acquired generation.
    pub generation: Option<String>,
    /// Fixed deadline in Unix milliseconds.
    pub expires_ms: DecimalU64,
    /// Retained rows in the last active source.
    pub entries: u32,
    /// Observed loss count.
    pub gaps: u32,
    /// Most recently sealed local source.
    #[cfg_attr(test, schemars(with = "Option<String>"))]
    pub source_id: Option<Uuid>,
    /// Bounded operator diagnostic or operation stage.
    pub detail: Option<String>,
    /// Stable, operator-safe protocol failure identifier.
    pub problem: Option<String>,
    /// The task established a session and successfully received a directory.
    pub browsed: bool,
    /// May explicitly list offered endpoints.
    pub services: bool,
    /// May explicitly browse the native model.
    pub directory: bool,
    /// May explicitly request a station interrogation.
    pub interrogation: bool,
    /// Can acquire a complete MMS model of the selected domains.
    pub mms: bool,
}

/// One exact source position and its proposed effect.
#[derive(Debug, Serialize)]
#[cfg_attr(test, derive(schemars::JsonSchema), schemars(deny_unknown_fields))]
pub struct DifferenceView {
    /// Sealed acquisition identifier.
    #[cfg_attr(test, schemars(with = "String"))]
    pub source_id: Uuid,
    /// Stable row within the source.
    pub ordinal: u32,
    /// Installed subject when present.
    pub existing_id: Option<i32>,
    /// Business key or command.
    pub key: String,
    /// Stable reason code.
    pub reason: String,
}

/// Actual application affected by this configuration. This is not an acknowledgement.
#[derive(Debug, Serialize)]
#[cfg_attr(test, derive(schemars::JsonSchema), schemars(deny_unknown_fields))]
pub struct RecipientView {
    /// Installed application identifier.
    pub id: i32,
    /// Application name.
    pub name: String,
    /// Registered northward plugin.
    pub plugin: String,
    /// Target revision.
    pub revision: DecimalU64,
    /// Last activated revision, if available.
    pub applied: Option<DecimalU64>,
    /// Configured to run.
    pub enabled: bool,
    /// Whether the application subscribes to all devices.
    pub all_devices: bool,
}

/// Net occupancy immediately after publication. Later retirement is not assumed.
#[derive(Debug, Serialize)]
#[cfg_attr(test, derive(schemars::JsonSchema), schemars(deny_unknown_fields))]
pub struct PublicationSpaceView {
    /// Bytes that become permanent through this operation.
    pub permanent_growth: DecimalU64,
    /// Protected history and engineering sources, including this change.
    pub permanent_after: DecimalU64,
    /// Projected total with the current review retired.
    pub projected: DecimalU64,
    /// Current ceiling after preserving working room for both classes.
    pub ceiling: DecimalU64,
    /// Reserved for incoming engineering sessions.
    pub onboarding_reserve: DecimalU64,
    /// Reserved for incoming management proposals.
    pub editing_reserve: DecimalU64,
    /// Capacity remaining under the projected ceiling.
    pub remaining: DecimalU64,
    /// The explicit shortfall when this change is too large.
    pub shortfall: DecimalU64,
    /// Independent of authorization and connection readiness.
    pub fits: bool,
}

/// Immutable preview of an entire publication.
#[derive(Debug, Serialize)]
#[cfg_attr(test, derive(schemars::JsonSchema), schemars(deny_unknown_fields))]
pub struct ReviewView {
    pub storage: PublicationSpaceView,
    /// Exact archived revision, only for a historical proposal.
    pub restored_from: Option<DecimalU64>,
    /// Updated and retired device counts are separate from point changes.
    pub edited_devices: u32,
    pub removed_devices: u32,
    /// Revision at draft creation, distinct from the current desired state.
    pub base_revision: Option<DecimalU64>,
    /// Totals for all available categories in the comparison.
    #[cfg_attr(test, schemars(schema_with = "comparison_counts"))]
    pub breakdown: std::collections::BTreeMap<ComparisonClass, u32>,
    /// Identifies this reviewed submission.
    #[cfg_attr(test, schemars(with = "String"))]
    pub preview_id: Uuid,
    /// Reviewed draft.
    #[cfg_attr(test, schemars(with = "String"))]
    pub draft_id: Uuid,
    /// Exact editor revision.
    pub draft_rev: DecimalU64,
    /// Full SHA-256 of the reviewed scope and effects.
    pub preview_digest: String,
    /// The confirmation expires at this time.
    pub expires_ms: DecimalU64,
    /// Installation plan.
    pub activation: String,
    /// Previous desired revision.
    pub desired: Option<DecimalU64>,
    /// Last applied revision.
    pub applied: Option<DecimalU64>,
    /// Connection or channel policy will change.
    pub channel_changed: bool,
    /// The reviewed engineering binding will change.
    pub engineering_changed: bool,
    /// Report blocks requiring formal configuration and GI at activation.
    pub report_activation: u32,
    /// Independently qualified receive-only GOOSE sources.
    pub goose_subscriptions: u32,
    /// New devices.
    pub new_devices: u32,
    /// New points.
    pub new_points: u32,
    /// New commands.
    pub new_actions: u32,
    /// Selected control grants.
    pub control_targets: u32,
    /// Changed installed objects.
    pub changed: u32,
    /// Preserved objects.
    pub retained: u32,
    /// Explicit removals.
    pub removed: u32,
    /// Definitions without process observations.
    pub unobserved: u32,
    /// Exact count of publication conflicts.
    pub conflict_count: u32,
    /// First conflicts with navigable source positions.
    pub conflicts: Vec<DifferenceView>,
    /// First changes for inline review.
    pub differences: Vec<DifferenceView>,
    /// Potential consumers, separately identified by their effective generation.
    pub applications: Vec<RecipientView>,
    /// Count of previous application control grants retired by the change.
    pub retired_grants: u32,
    /// Count of feedback links that must be configured again.
    pub stale_feedback: u32,
    /// Exact list of channel interruptions requiring confirmation.
    pub reconnect_channels: Vec<i32>,
    /// The server can admit this nonempty and conflict-free review.
    pub can_publish: bool,
}

/// Change exactly one control target after reviewing the current consumers.
#[derive(Debug, Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
pub struct GrantChange {
    /// Current channel.
    pub channel_id: i32,
    /// Current device.
    pub device_id: i32,
    /// Typed resource kind.
    pub operation: ControlKind,
    /// Existing point or action.
    pub target_id: i32,
    /// Scope digest from the read operation.
    pub expected_digest: String,
    /// Exact sorted app identifiers.
    pub applications: Vec<i32>,
    /// Replace existing conditions only when this list is supplied.
    #[cfg_attr(test, schemars(with = "Option<Vec<super::schema::JsonValue>>"))]
    pub feedback: Option<Vec<Value>>,
    /// Operator reason.
    pub reason: String,
}

/// One subscribed consumer independent of the application grant.
#[derive(Debug, Serialize)]
#[cfg_attr(test, derive(schemars::JsonSchema), schemars(deny_unknown_fields))]
pub struct ConsumerView {
    /// Application identifier.
    pub id: i32,
    /// Name.
    pub name: String,
    /// Current configuration revision.
    pub revision: DecimalU64,
    /// Can submit this particular command.
    pub granted: bool,
}

/// Per-target application permissions.
#[derive(Debug, Serialize)]
#[cfg_attr(test, derive(schemars::JsonSchema), schemars(deny_unknown_fields))]
pub struct AccessView {
    /// Current channel.
    pub channel_id: i32,
    /// Current device.
    pub device_id: i32,
    /// Point or action target.
    pub operation: String,
    /// Actual target.
    pub target_id: i32,
    /// Reviewed target label.
    pub name: String,
    /// Desired channel revision.
    pub revision: DecimalU64,
    /// Opaque grant scope.
    pub digest: String,
    /// Reviewable consumers.
    pub applications: Vec<ConsumerView>,
    /// Bindings to the actual configured feedback points.
    #[cfg_attr(test, schemars(with = "Vec<super::schema::JsonValue>"))]
    pub feedback: Vec<Value>,
    /// At least one dependency needs explicit confirmation before execution.
    pub feedback_stale: bool,
}

/// A new passive window never authorizes a device request.
#[derive(Debug, Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
pub struct StartVerification {
    /// Installed channel within this change.
    pub channel_id: i32,
    /// Exact applied revision.
    pub revision: DecimalU64,
    /// Empty means every eligible point, otherwise sorted positive identifiers.
    pub points: Vec<i32>,
    /// Empty means all original destinations.
    pub applications: Vec<i32>,
}

/// Evidence is bound to a single activation and never inferred from current values.
#[derive(Debug, Serialize)]
#[cfg_attr(test, derive(schemars::JsonSchema), schemars(deny_unknown_fields))]
pub struct VerificationSummary {
    /// Immutable verification identity.
    #[cfg_attr(test, schemars(with = "String"))]
    pub run_id: Uuid,
    /// Published change.
    #[cfg_attr(test, schemars(with = "String"))]
    pub change_id: Uuid,
    /// Activated channel.
    pub channel_id: i32,
    /// Exact revision.
    pub revision: DecimalU64,
    /// Monotonic activation attempt.
    pub attempt: DecimalU64,
    /// Host execution that received the observations.
    #[cfg_attr(test, schemars(with = "String"))]
    pub boot_id: Uuid,
    /// Previous immutable run for this change.
    #[cfg_attr(test, schemars(with = "Option<String>"))]
    pub predecessor: Option<Uuid>,
    /// Registration timestamp.
    pub started_ms: DecimalU64,
    /// Absolute end of passive admission.
    pub deadline_ms: DecimalU64,
    /// Local drainage completion.
    pub finished_ms: Option<DecimalU64>,
    /// Window state independent of activation and transport.
    #[cfg_attr(test, schemars(schema_with = "verification_state"))]
    pub state: VerificationState,
    /// Only a successful activation can prove commissioning.
    pub activated: bool,
    /// Actual eligible point count.
    pub expected: u32,
    /// Distinct retained observations.
    pub observed: u32,
    /// Qualified current observations.
    pub qualified: u32,
    /// Missed records or lost window boundaries.
    pub gaps: DecimalU64,
}

/// A declared point appears even when no usable sample has been obtained.
#[derive(Debug, Serialize)]
#[cfg_attr(test, derive(schemars::JsonSchema), schemars(deny_unknown_fields))]
pub struct VerificationMember {
    /// Historical point identifier.
    pub point_id: i32,
    /// Device at the time of publication.
    pub device_id: i32,
    /// Original business key.
    pub key: String,
    /// The sealed engineering source, or null for a direct edit.
    pub source: Option<SourceLocation>,
    /// Whether the initial observation itself was good.
    pub first_qualified: bool,
    /// Original production observation.
    #[cfg_attr(test, schemars(with = "Option<super::schema::JsonValue>"))]
    pub first: Option<Box<RawValue>>,
    /// First good observation after a non-qualified first sample.
    #[cfg_attr(test, schemars(with = "Option<super::schema::JsonValue>"))]
    pub subsequent_qualified: Option<Box<RawValue>>,
    /// Actual private output receipts, if present.
    pub outputs: Vec<DeliveryView>,
    /// Select an individual application for the remainder.
    pub more_outputs: bool,
}

/// A bounded keyset page over durable observations.
#[derive(Debug, Serialize)]
#[cfg_attr(test, derive(schemars::JsonSchema), schemars(deny_unknown_fields))]
pub struct VerificationPage {
    /// Counts from the same database snapshot.
    pub summary: VerificationSummary,
    /// Destinations as registered for the window.
    pub applications: Vec<i32>,
    /// Ordered point membership.
    pub rows: Vec<VerificationMember>,
    /// Exclusive continuation, absent on the final page.
    pub next: Option<i32>,
}

/// Reference to one committed passive window.
#[derive(Debug, Serialize)]
#[cfg_attr(test, derive(schemars::JsonSchema), schemars(deny_unknown_fields))]
pub struct VerificationStarted {
    /// Server-issued verification identity.
    #[cfg_attr(test, schemars(with = "String"))]
    pub run_id: Uuid,
}

#[derive(Debug, Serialize)]
#[cfg_attr(test, derive(schemars::JsonSchema), schemars(deny_unknown_fields))]
/// A concrete path at one terminal native delivery boundary.
pub struct DeliveryView {
    /// Original application identity.
    pub app_id: i32,
    /// Evidence category, distinct from the transport status.
    #[cfg_attr(test, schemars(schema_with = "destination_kind"))]
    pub kind: EvidenceKind,
    /// The serialized output field or local address.
    pub field: String,
    /// Time the original receipt passed its generation fence.
    pub observed_ms: DecimalU64,
    /// Private payload identity, position, generation and destination coordinates.
    #[cfg_attr(test, schemars(with = "super::schema::JsonValue"))]
    pub original: Box<RawValue>,
}

/// A stored destination is the only authority for readback.
#[derive(Debug, Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
pub struct InspectDelivery {
    /// Idempotent inspection identity.
    #[cfg_attr(test, schemars(with = "String"))]
    pub check_id: Uuid,
    /// Exact previously acknowledged ticket.
    #[cfg_attr(test, schemars(with = "String"))]
    pub delivery_id: Uuid,
    /// The point as originally delivered.
    pub point_id: i32,
    /// The receiving application.
    pub app_id: i32,
}

/// A recorded readback leaves the protocol receipt unchanged.
#[derive(Debug, Serialize)]
#[cfg_attr(test, derive(schemars::JsonSchema), schemars(deny_unknown_fields))]
pub struct InspectionView {
    /// Requested check.
    #[cfg_attr(test, schemars(with = "String"))]
    pub check_id: Uuid,
    /// Verification window.
    #[cfg_attr(test, schemars(with = "String"))]
    pub run_id: Uuid,
    /// Destination.
    pub app_id: i32,
    /// Actual point.
    pub point_id: i32,
    /// Exact ticket.
    #[cfg_attr(test, schemars(with = "String"))]
    pub delivery_id: Uuid,
    /// Deployed reader identity.
    pub reader: Option<String>,
    /// Evidence stage.
    #[cfg_attr(test, schemars(schema_with = "inspection_finding"))]
    pub finding: Finding,
    /// Digest of the independent original.
    pub observed_sha256: Option<String>,
    /// Digest of the retained ticket.
    pub receipt_sha256: String,
    /// Receipt timestamp in decimal milliseconds.
    pub finished_ms: String,
}

/// Capabilities of an actual installed artifact. They do not convey access rights.
#[derive(Debug, Serialize)]
#[cfg_attr(test, derive(schemars::JsonSchema), schemars(deny_unknown_fields))]
pub struct InstalledDriver {
    pub id: i32,
    pub name: String,
    pub protocol: String,
    pub version: String,
    pub observe: bool,
    pub isolated: bool,
    pub services: bool,
    pub browse: bool,
    pub interrogate: bool,
    pub mms: bool,
    pub methods: bool,
}

/// One explicit destination on an installation-controlled interface.
#[derive(Debug, Serialize)]
#[cfg_attr(test, derive(schemars::JsonSchema), schemars(deny_unknown_fields))]
pub struct LabEndpoint {
    pub protocol: String,
    pub endpoint: String,
    pub requires_mms_tls: bool,
}

/// Independent XLSX boundaries. A small compressed document can have a large worksheet.
#[derive(Debug, Serialize)]
#[cfg_attr(test, derive(schemars::JsonSchema), schemars(deny_unknown_fields))]
pub struct WorkbookLimits {
    pub file_bytes: DecimalU64,
    pub expanded_bytes: DecimalU64,
    pub entry_bytes: DecimalU64,
    pub cells: DecimalU64,
    pub row_bytes: DecimalU64,
    pub rows: u32,
}

/// Aggregate capacity, with availability scoped to this operator.
#[derive(Debug, Serialize)]
#[cfg_attr(test, derive(schemars::JsonSchema), schemars(deny_unknown_fields))]
pub struct OccupancyView {
    pub used: DecimalU64,
    pub limit: DecimalU64,
    pub available: DecimalU64,
}

/// Storage classes have independent retention and admission policies.
#[derive(Debug, Serialize)]
#[cfg_attr(test, derive(schemars::JsonSchema), schemars(deny_unknown_fields))]
pub struct CapacityView {
    pub onboarding: OccupancyView,
    pub previews: OccupancyView,
    pub source_bytes: OccupancyView,
    pub original_files: OccupancyView,
    pub original_bytes: OccupancyView,
    pub evidence_bytes: OccupancyView,
    pub history_bytes: DecimalU64,
    pub publication_ceiling: DecimalU64,
    pub preview_bytes: DecimalU64,
    pub onboarding_available: DecimalU64,
    pub edit_available: DecimalU64,
    pub retirement_pending: bool,
}

/// Current authorization and resource boundaries. Offline file access remains independent.
#[derive(Debug, Serialize)]
#[cfg_attr(test, derive(schemars::JsonSchema), schemars(deny_unknown_fields))]
pub struct OptionsView {
    pub capacity: CapacityView,
    pub edit: bool,
    pub publish: bool,
    pub controls: bool,
    pub verify: bool,
    pub observe: bool,
    pub isolated: bool,
    pub task_seconds: u32,
    pub max_candidates: u32,
    pub page: u32,
    pub max_input_bytes: DecimalU64,
    /// File, archive and decoded cell limits actually installed on this host.
    pub workbook: WorkbookLimits,
    pub drivers: Vec<InstalledDriver>,
    pub targets: Vec<LabEndpoint>,
}

/// A single immutable keyset page of a sealed source.
#[derive(Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
pub struct EntryQuery {
    /// Current session's inventory review for this exact source and draft revision.
    #[cfg_attr(test, schemars(with = "Option<String>"))]
    pub inventory_id: Option<Uuid>,
    /// Optional partition of the frozen inventory.
    #[serde(default)]
    #[cfg_attr(test, schemars(schema_with = "inventory_partition"))]
    pub disposition: Option<Disposition>,
    /// Return exactly this position for review-to-source navigation. No filters or cursor allowed.
    pub ordinal: Option<u32>,
    pub draft_rev: DecimalU64,
    #[cfg_attr(test, schemars(schema_with = "super::schema::uuid_text_schema"))]
    pub source_id: Uuid,
    pub cursor: Option<String>,
    pub count: Option<usize>,
    pub parent: Option<String>,
    pub search: Option<String>,
    #[cfg_attr(test, schemars(with = "Option<String>"))]
    pub purpose: Option<EntryKind>,
    #[serde(default)]
    pub selected_only: bool,
}

/// Restrict a receipt to one authorized route or point and a bounded page.
#[derive(Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
pub struct VerificationQuery {
    pub after: Option<i32>,
    pub limit: Option<usize>,
    pub point_id: Option<i32>,
    pub app_id: Option<i32>,
}

/// Exact operation kind and installed object, distinct from data subscription.
#[derive(Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
pub struct ControlAddress {
    pub channel_id: i32,
    pub device_id: i32,
    pub operation: ControlKind,
    pub target_id: i32,
}

#[cfg(test)]
fn verification_state(_: &mut schemars::SchemaGenerator) -> schemars::Schema {
    schemars::json_schema!({"type":"string","enum":["active","complete","partial","interrupted"]})
}

#[cfg(test)]
fn destination_kind(_: &mut schemars::SchemaGenerator) -> schemars::Schema {
    schemars::json_schema!({"type":"string","enum":["delivery","observed","conflict","gap"]})
}

#[cfg(test)]
fn inspection_finding(_: &mut schemars::SchemaGenerator) -> schemars::Schema {
    schemars::json_schema!({"type":"string","enum":["matched","original_only","conflict","unconfigured","not_found","superseded","ambiguous","forbidden","unavailable"]})
}

#[cfg(test)]
fn protocol_schema(_: &mut schemars::SchemaGenerator) -> schemars::Schema {
    schemars::json_schema!({"type":"string","enum":["iec104","opcua","iec61850"]})
}
#[cfg(test)]
fn entry_schema(_: &mut schemars::SchemaGenerator) -> schemars::Schema {
    schemars::json_schema!({"type":"string","enum":["device","service","branch","point","action"]})
}
#[cfg(test)]
fn source_schema(_: &mut schemars::SchemaGenerator) -> schemars::Schema {
    schemars::json_schema!({"type":"string","enum":["manual","workbook","engineering","scl","mms","observation","isolated","revision"]})
}
#[cfg(test)]
pub(super) mod wire;

/// Exact metadata beside one multipart workbook. The file cannot supply an operator or target.
#[derive(Debug, Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
pub struct AttachWorkbook {
    /// A positive, unchanged draft revision.
    pub expected_draft_rev: DecimalU64,
    /// Operator-provided document name or site reference.
    pub label: String,
}

/// Retrieve a single authenticated category in a particular preview.
#[derive(Debug, Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
pub struct ComparisonQuery {
    pub draft_rev: DecimalU64,
    #[cfg_attr(test, schemars(schema_with = "super::schema::uuid_text_schema"))]
    pub preview_id: Uuid,
    #[cfg_attr(test, schemars(schema_with = "comparison_class"))]
    pub category: ComparisonClass,
    pub cursor: Option<String>,
}

#[cfg(test)]
fn comparison_counts(_: &mut schemars::SchemaGenerator) -> schemars::Schema {
    schemars::json_schema!({
        "type":"object","additionalProperties":false,
        "properties":{
            "added":{"type":"integer","minimum":0},"changed":{"type":"integer","minimum":0},
            "retained":{"type":"integer","minimum":0},"outside":{"type":"integer","minimum":0},
            "unseen":{"type":"integer","minimum":0},"removed":{"type":"integer","minimum":0},
            "conflict":{"type":"integer","minimum":0},"scope":{"type":"integer","minimum":0}
        }
    })
}

#[cfg(test)]
fn inventory_counts(_: &mut schemars::SchemaGenerator) -> schemars::Schema {
    schemars::json_schema!({
        "type":"object","additionalProperties":false,
        "properties":{
            "new":{"type":"integer","minimum":0},"same":{"type":"integer","minimum":0},
            "site":{"type":"integer","minimum":0},"outside":{"type":"integer","minimum":0},
            "changed":{"type":"integer","minimum":0},"conflict":{"type":"integer","minimum":0},
            "unavailable":{"type":"integer","minimum":0}
        }
    })
}

#[cfg(test)]
fn comparison_class(_: &mut schemars::SchemaGenerator) -> schemars::Schema {
    schemars::json_schema!({"type":"string","enum":["added","changed","retained","outside","unseen","removed","conflict","scope"]})
}

/// Immutable source location, independent of the review position.
#[derive(Debug, Serialize)]
#[cfg_attr(test, derive(schemars::JsonSchema), schemars(deny_unknown_fields))]
pub struct SourceLocation {
    #[cfg_attr(test, schemars(with = "String"))]
    pub source_id: Uuid,
    pub ordinal: u32,
}

/// The three inputs and the resulting decision. Missing evidence is represented by null.
#[derive(Debug, Serialize)]
#[cfg_attr(test, derive(schemars::JsonSchema), schemars(deny_unknown_fields))]
pub struct ComparisonEntry {
    /// Explicit site conflicts. Native binding conflicts are never resolved field by field.
    pub overlaps: Vec<String>,
    pub kind: String,
    pub reason: String,
    pub key: String,
    pub device_id: Option<i32>,
    pub existing_id: Option<i32>,
    pub proposed_id: Option<i32>,
    pub previous: Option<SourceLocation>,
    pub source: Option<SourceLocation>,
    #[cfg_attr(test, schemars(with = "Option<super::schema::JsonValue>"))]
    pub adopted: Option<Box<RawValue>>,
    #[cfg_attr(test, schemars(with = "Option<super::schema::JsonValue>"))]
    pub base: Option<Box<RawValue>>,
    #[cfg_attr(test, schemars(with = "Option<super::schema::JsonValue>"))]
    pub current: Option<Box<RawValue>>,
    #[cfg_attr(test, schemars(with = "Option<super::schema::JsonValue>"))]
    pub offered: Option<Box<RawValue>>,
    #[cfg_attr(test, schemars(with = "Option<super::schema::JsonValue>"))]
    pub proposed: Option<Box<RawValue>>,
    #[cfg_attr(test, schemars(with = "Option<super::schema::JsonValue>"))]
    pub choice: Option<Box<RawValue>>,
}

/// One bounded page in a complete reviewed set.
#[derive(Debug, Serialize)]
#[cfg_attr(test, derive(schemars::JsonSchema), schemars(deny_unknown_fields))]
pub struct ComparisonPage {
    #[cfg_attr(test, schemars(with = "String"))]
    pub preview_id: Uuid,
    pub draft_rev: DecimalU64,
    #[cfg_attr(test, schemars(schema_with = "comparison_class"))]
    pub category: ComparisonClass,
    pub total: u32,
    pub start: u32,
    pub items: Vec<ComparisonEntry>,
    pub cursor: Option<String>,
}

/// Explicit request to compare one directory against one draft device.
#[derive(Debug, Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
pub struct InventoryRequest {
    /// Optimistic lock before and after all read windows.
    pub expected_draft_rev: DecimalU64,
    /// Host-issued immutable source.
    #[cfg_attr(test, schemars(with = "String"))]
    pub source_id: Uuid,
    /// One selected existing or proposed device.
    pub device_ref: String,
}

/// Temporary result that can only narrow a page or a bulk selection.
#[derive(Debug, Serialize)]
#[cfg_attr(test, derive(schemars::JsonSchema), schemars(deny_unknown_fields))]
pub struct InventoryView {
    /// Authenticated scope for subsequent page queries.
    #[cfg_attr(test, schemars(with = "String"))]
    pub inventory_id: Uuid,
    /// Frozen source and revision.
    #[cfg_attr(test, schemars(with = "String"))]
    pub source_id: Uuid,
    pub draft_rev: DecimalU64,
    /// Installed generation, absent for a new channel.
    pub installed_revision: Option<DecimalU64>,
    /// Existing device members outside the supplied coverage.
    pub unseen: usize,
    /// Complete disjoint counts.
    #[cfg_attr(test, schemars(schema_with = "inventory_counts"))]
    pub counts: std::collections::BTreeMap<Disposition, u32>,
    /// Wall clock upper bound on the lifetime of this derived comparison.
    pub expires_ms: DecimalU64,
}

/// Small, read-only annotation for a returned candidate.
#[derive(Debug, Serialize)]
#[cfg_attr(test, derive(schemars::JsonSchema), schemars(deny_unknown_fields))]
pub struct Assessment {
    /// Inventory partition at the revision reviewed by the operator.
    #[cfg_attr(test, schemars(schema_with = "disposition_schema"))]
    pub category: Disposition,
    /// Matched target only if unique.
    pub existing_id: Option<i32>,
    /// Closed explanation from the host.
    pub reason: String,
}

#[cfg(test)]
fn disposition_schema(_: &mut schemars::SchemaGenerator) -> schemars::Schema {
    schemars::json_schema!({"type":"string","enum":["new","same","site","changed","conflict","unavailable","outside"]})
}
#[cfg(test)]
fn inventory_partition(g: &mut schemars::SchemaGenerator) -> schemars::Schema {
    schemars::json_schema!({"anyOf":[disposition_schema(g),{"type":"null"}]})
}

/// Exact historical choice, with no client-supplied topology or grant payload.
#[derive(Debug, Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
pub struct RestoreRequest {
    /// Current desired revision that the operator inspected.
    pub expected_revision: DecimalU64,
    /// Earlier revision selected within this exact channel.
    pub from_revision: DecimalU64,
    /// Original content fingerprint from version history.
    pub content_sha256: String,
}

/// Descending page over one channel's immutable versions.
#[derive(Debug, Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
pub struct VersionsQuery {
    /// Current desired revision for the next page.
    pub head: Option<DecimalU64>,
    /// Exclusive high cursor within that scope.
    pub before: Option<DecimalU64>,
}

/// Metadata is safe to display before loading a potentially large archive.
#[derive(Debug, Serialize)]
#[cfg_attr(test, derive(schemars::JsonSchema), schemars(deny_unknown_fields))]
pub struct VersionView {
    /// Immutable positive revision.
    pub revision: DecimalU64,
    /// SHA-256 of the version archive, including the reviewed origins.
    pub content_sha256: String,
    /// Original creation time.
    pub created_ms: DecimalU64,
    /// Absent on a normal publication.
    pub restored_from: Option<DecimalU64>,
    /// Absent for an ordinary maintenance edit.
    #[cfg_attr(test, schemars(with = "Option<String>"))]
    pub change_id: Option<Uuid>,
    /// Exact stored length.
    pub bytes: usize,
}

/// Stable history with independent activation state.
#[derive(Debug, Serialize)]
#[cfg_attr(test, derive(schemars::JsonSchema), schemars(deny_unknown_fields))]
pub struct VersionsView {
    pub channel_id: i32,
    pub head: DecimalU64,
    pub applied: Option<DecimalU64>,
    pub before: Option<DecimalU64>,
    pub versions: Vec<VersionView>,
}

/// Required on every form, status change, deletion and workbook proposal.
/// Each id@revision pair comes from the original editing view, in ascending order.
/// Only creation of a channel uses the literal "new".
#[derive(Debug, Deserialize, validator::Validate)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
pub struct EditQuery {
    #[cfg_attr(test, schemars(with = "String"))]
    pub request_id: Uuid,
    pub expected: String,
}

/// Row counts are split by object role and affected channel.
#[derive(Debug, Serialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
pub struct EditCounts {
    pub added: u32,
    pub changed: u32,
    pub removed: u32,
    pub retained: u32,
}

#[derive(Debug, Serialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum EditActivation {
    Disabled,
    Start,
    Reconnect,
    InSession,
    Removed,
}

#[derive(Debug, Serialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
pub struct EditedChannel {
    pub channel_id: i32,
    pub name: String,
    pub expected: Option<DecimalU64>,
    pub applied: Option<DecimalU64>,
    pub target: DecimalU64,
    pub activation: EditActivation,
    /// Enabled readable members that can produce fresh proof after activation.
    pub verification_points: u32,
    pub devices: EditCounts,
    pub points: EditCounts,
    pub actions: EditCounts,
}

/// A review never implies a database write to the installed topology.
#[derive(Debug, Serialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
pub struct EditReviewView {
    pub storage: PublicationSpaceView,
    #[cfg_attr(test, schemars(with = "String"))]
    pub draft_id: Uuid,
    pub draft_rev: DecimalU64,
    #[cfg_attr(test, schemars(with = "String"))]
    pub preview_id: Uuid,
    pub preview_digest: String,
    pub expires_ms: DecimalU64,
    pub channels: Vec<EditedChannel>,
    pub control_targets: u32,
    pub retired_grants: u32,
    pub stale_feedback: u32,
    pub applications: Vec<i32>,
    pub reconnect_channels: Vec<i32>,
}

/// Both lists use owner-scoped read access. Only editable drafts may be paged.
#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum DraftListScope {
    Recent,
    Editable,
}

#[derive(Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
pub struct DraftListQuery {
    pub scope: DraftListScope,
    pub cursor: Option<String>,
}

#[derive(Serialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
pub struct DraftListView {
    pub items: Vec<DraftListItem>,
    pub cursor: Option<String>,
}
