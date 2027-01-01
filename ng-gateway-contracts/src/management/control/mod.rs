//! Management wire projections for immutable control evidence and explicit operator commands.

#[cfg(test)]
use schemars::{JsonSchema, Schema, SchemaGenerator};
#[cfg(test)]
use std::borrow::Cow;
mod observation;

use chrono::{DateTime, Utc};
use ng_gateway_models::{
    control::{
        binding::{ControlBinding, ControlFootprint, PhysicalAuthorityId},
        phase::ControlSendPhase,
        state::ControlOperationState,
    },
    identity::{CompletionFingerprint, IntentFingerprint, OperationId},
    sample::PointSample,
};
use serde::{Deserialize, Serialize, Serializer};
use serde_json::{value::RawValue, Value};
use uuid::Uuid;
use validator::Validate;

/// The endpoint does not choose permissions from a mutable device parameter.
#[derive(Clone, Copy, Debug, Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum ControlKind {
    /// One point with a verified native write binding.
    PointWrite,
    /// A named action, including an OPC UA Method.
    Action,
}

/// Submit one explicitly addressed command on the originally displayed active revision.
#[derive(Debug, Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
pub struct SubmitControl {
    /// The operation controls the required authorization.
    pub operation: ControlKind,
    /// Point ID for a write or action ID for a named command.
    pub target_id: i32,
    /// A single business value or a named argument object.
    #[cfg_attr(test, schemars(with = "super::schema::JsonValue"))]
    pub input: Value,
    /// Immutable client key for replay.
    pub idempotency_key: String,
    /// Reviewed channel identity.
    pub expected_channel_id: i32,
    /// Reviewed device identity.
    pub expected_device_id: i32,
    /// Canonical positive decimal revision.
    pub expected_configuration_revision: String,
    /// Total caller budget including upload and validation.
    pub timeout_ms: Option<u32>,
}

/// Existing operation addressed by the native URL capture.
#[derive(Debug, Deserialize)]
#[cfg_attr(
    test,
    derive(schemars::JsonSchema),
    schemars(rename = "ControlDetailRequest")
)]
#[serde(transparent)]
pub struct ControlDetailRequest(
    #[cfg_attr(test, schemars(schema_with = "super::schema::uuid_text_schema"))] pub OperationId,
);

/// Resolve an operation for the authenticated actor and the original business key.
#[derive(Debug, Deserialize, Validate)]
#[serde(deny_unknown_fields)]
pub struct ControlByKeyRequest {
    /// Original control intent identity.
    pub idempotency_key: String,
}

/// Authenticated operator intent to cancel an existing operation.
#[derive(Debug, Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
pub struct ControlCancelRequest {
    /// Independent cancellation identity, reused for retries.
    pub idempotency_key: String,
    /// Fingerprint of the original operation reviewed by the operator.
    #[cfg_attr(test, schemars(schema_with = "fingerprint_schema"))]
    pub expected_fingerprint: IntentFingerprint,
    /// Explicit bounded operator reason.
    pub reason: String,
}

/// Human reconciliation evidence for an existing operation.
#[derive(Debug, Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
pub struct ControlReconcileRequest {
    /// Fingerprint of the original operation reviewed by the operator.
    #[cfg_attr(test, schemars(schema_with = "fingerprint_schema"))]
    pub expected_fingerprint: IntentFingerprint,
    /// Explanation retained in the append-only evidence.
    pub reason: String,
    /// Exact operator-supplied evidence.
    #[cfg_attr(test, schemars(with = "super::schema::JsonValue"))]
    pub evidence: Value,
}

/// Current durable evidence and the separately observed point state.
#[derive(Serialize)]
#[cfg_attr(
    test,
    derive(schemars::JsonSchema),
    schemars(rename = "ControlDetailView", deny_unknown_fields)
)]
pub struct ControlDetailView<'a, Events, Target> {
    /// Server-projected cancellation eligibility for this operator.
    pub can_cancel: bool,
    /// Original intent and current durable operation state.
    pub operation: ControlOperationView<'a, Target>,
    /// Original operation events, in retained order.
    pub events: Events,
    /// Ordered feedback from the execution window, never reconstructed from a current read.
    pub feedback: Vec<FeedbackView<'a>>,
    /// Current field observation, independent of physical execution evidence.
    #[serde(serialize_with = "observation::serialize_current")]
    #[cfg_attr(test, schemars(with = "Option<observation::ObservationView<'_>>"))]
    pub current_observation: Option<&'a PointSample>,
}

/// Borrow the retained operation while writing its management response.
#[derive(Serialize)]
#[cfg_attr(test, derive(schemars::JsonSchema), schemars(deny_unknown_fields))]
pub struct ControlOperationView<'a, Target> {
    /// Durable operation identity.
    #[cfg_attr(test, schemars(with = "String"))]
    pub operation_id: Uuid,
    /// Authenticated actor recorded when the operation was registered.
    pub principal: &'a str,
    /// Original operation scope.
    pub scope: &'a str,
    /// Original business deduplication key.
    pub idempotency_key: &'a str,
    /// Original client evidence as it was retained.
    #[cfg_attr(test, schemars(with = "super::schema::JsonValue"))]
    pub client_request: &'a RawValue,
    /// Immutable operation fingerprint.
    #[cfg_attr(test, schemars(schema_with = "fingerprint_schema"))]
    pub fingerprint: IntentFingerprint,
    /// Completion fingerprint, when the original invocation has completed.
    #[cfg_attr(test, schemars(schema_with = "optional_fingerprint_schema"))]
    pub completion_fingerprint: Option<CompletionFingerprint>,
    /// Recorded cancellation intent, when present.
    pub cancellation: Option<ControlCancellationView<'a>>,
    /// Original target evidence as it was retained.
    #[cfg_attr(test, schemars(schema_with = "wire::target_schema"))]
    pub target_snapshot: &'a Target,
    /// Original source channel.
    pub channel_id: i32,
    /// Original source device.
    pub device_id: i32,
    /// Exact physical authority binding revision.
    #[serde(serialize_with = "super::query::serialize_count")]
    #[cfg_attr(test, schemars(schema_with = "super::schema::count_schema"))]
    pub authority_binding_revision: u64,
    /// Complete physical exclusion scope.
    pub binding: ControlBindingView<'a>,
    /// Exact configuration revision used to accept the operation.
    #[serde(serialize_with = "super::query::serialize_count")]
    #[cfg_attr(test, schemars(schema_with = "super::schema::count_schema"))]
    pub configuration_revision: u64,
    /// Original absolute send deadline.
    #[cfg_attr(test, schemars(with = "String"))]
    pub deadline: DateTime<Utc>,
    /// Current retained operation state.
    #[cfg_attr(test, schemars(with = "super::control_history::StateSchema"))]
    pub state: ControlOperationState,
    /// Latest protocol phase for which an action was admitted.
    #[cfg_attr(test, schemars(with = "Option<PhaseSchema>"))]
    pub phase: Option<ControlSendPhase>,
    /// Historical bits of admitted phases.
    pub phase_mask: u8,
    /// Exact number of retained events.
    #[serde(serialize_with = "super::query::serialize_count")]
    #[cfg_attr(test, schemars(schema_with = "super::schema::count_schema"))]
    pub event_count: u64,
    /// Registration time.
    #[cfg_attr(test, schemars(with = "String"))]
    pub created_at: DateTime<Utc>,
    /// Last durable change.
    #[cfg_attr(test, schemars(with = "String"))]
    pub updated_at: DateTime<Utc>,
}

/// Borrow one retained audit event from the operation's owner.
#[derive(Serialize)]
#[cfg_attr(test, derive(schemars::JsonSchema), schemars(deny_unknown_fields))]
pub struct ControlEventView<'a> {
    /// Operation that owns the event.
    #[cfg_attr(test, schemars(with = "String"))]
    pub operation_id: Uuid,
    /// Exact sequence within the operation.
    #[serde(serialize_with = "super::query::serialize_count")]
    #[cfg_attr(test, schemars(schema_with = "super::schema::count_schema"))]
    pub sequence: u64,
    /// Original driver completion fingerprint, when this event supplies it.
    #[cfg_attr(test, schemars(schema_with = "optional_fingerprint_schema"))]
    pub completion_fingerprint: Option<CompletionFingerprint>,
    /// Authenticated cancellation intent, when this event records it.
    pub cancellation: Option<ControlCancellationView<'a>>,
    /// State before this event.
    #[cfg_attr(test, schemars(with = "Option<super::control_history::StateSchema>"))]
    pub previous_state: Option<ControlOperationState>,
    /// State recorded by this event.
    #[cfg_attr(test, schemars(with = "super::control_history::StateSchema"))]
    pub state: ControlOperationState,
    /// Protocol phase, when this event carries one.
    #[cfg_attr(test, schemars(with = "Option<PhaseSchema>"))]
    pub phase: Option<ControlSendPhase>,
    /// Authenticated actor, when established.
    pub actor: Option<&'a str>,
    /// Original event reason.
    pub reason: &'a str,
    /// Original evidence as retained.
    #[cfg_attr(test, schemars(with = "Option<super::schema::JsonValue>"))]
    pub evidence: Option<&'a Value>,
    /// Durable event time.
    #[cfg_attr(test, schemars(with = "String"))]
    pub recorded_at: DateTime<Utc>,
}

/// One retained cancellation intent and its original actor.
#[derive(Serialize)]
#[cfg_attr(test, derive(schemars::JsonSchema), schemars(deny_unknown_fields))]
pub struct ControlCancellationView<'a> {
    /// Durable identity of the cancellation.
    #[cfg_attr(test, schemars(with = "String"))]
    pub request_id: Uuid,
    /// Original authenticated operator.
    pub principal: &'a str,
    /// Cancellation business identity.
    pub idempotency_key: &'a str,
    /// Original operator reason.
    pub reason: &'a str,
    /// Accepted intent time.
    #[cfg_attr(test, schemars(with = "String"))]
    pub requested_at: DateTime<Utc>,
}

/// Physical exclusion scope and completion requirements.
#[derive(Serialize)]
#[cfg_attr(test, derive(schemars::JsonSchema), schemars(deny_unknown_fields))]
pub struct ControlBindingView<'a> {
    #[cfg_attr(test, schemars(with = "String"))]
    authority_id: PhysicalAuthorityId,
    #[serde(serialize_with = "serialize_footprints")]
    #[cfg_attr(test, schemars(with = "Vec<ControlFootprintView<'_>>"))]
    footprints: &'a [ControlFootprint],
    requires_termination: bool,
    requires_release: bool,
}

impl<'a> From<&'a ControlBinding> for ControlBindingView<'a> {
    fn from(binding: &'a ControlBinding) -> Self {
        Self {
            authority_id: binding.authority_id,
            footprints: &binding.footprints,
            requires_termination: binding.requires_termination,
            requires_release: binding.requires_release,
        }
    }
}

#[derive(Serialize)]
#[cfg_attr(test, derive(schemars::JsonSchema), schemars(deny_unknown_fields))]
#[serde(tag = "kind", rename_all = "camelCase")]
enum ControlFootprintView<'a> {
    Object {
        space: &'a str,
        key: &'a str,
    },
    Range {
        space: &'a str,
        #[serde(serialize_with = "super::query::serialize_count")]
        #[cfg_attr(test, schemars(schema_with = "super::schema::count_schema"))]
        start: u64,
        #[serde(serialize_with = "super::query::serialize_count")]
        #[cfg_attr(test, schemars(schema_with = "super::schema::count_schema"))]
        end_exclusive: u64,
    },
    WholeAuthority,
}

impl<'a> From<&'a ControlFootprint> for ControlFootprintView<'a> {
    fn from(footprint: &'a ControlFootprint) -> Self {
        match footprint {
            ControlFootprint::Object { space, key } => Self::Object { space, key },
            ControlFootprint::Range {
                space,
                start,
                end_exclusive,
            } => Self::Range {
                space,
                start: *start,
                end_exclusive: *end_exclusive,
            },
            ControlFootprint::WholeAuthority => Self::WholeAuthority,
        }
    }
}

fn serialize_footprints<S: Serializer>(
    footprints: &[ControlFootprint],
    serializer: S,
) -> Result<S::Ok, S::Error> {
    serializer.collect_seq(footprints.iter().map(ControlFootprintView::from))
}

#[cfg(test)]
struct PhaseSchema;

#[cfg(test)]
impl JsonSchema for PhaseSchema {
    fn schema_name() -> Cow<'static, str> {
        "ControlSendPhase".into()
    }

    fn json_schema(_: &mut SchemaGenerator) -> Schema {
        let phases = [
            ControlSendPhase::Action,
            ControlSendPhase::Cancel,
            ControlSendPhase::Operate,
            ControlSendPhase::ParameterWrite,
            ControlSendPhase::Select,
            ControlSendPhase::SelectWithValue,
        ];
        schemars::json_schema!({"type": "string", "enum": phases})
    }
}

#[cfg(test)]
fn fingerprint_schema(_: &mut SchemaGenerator) -> Schema {
    schemars::json_schema!({"type":"string","pattern":"^[a-f0-9]{64}$"})
}
#[cfg(test)]
fn optional_fingerprint_schema(generator: &mut SchemaGenerator) -> Schema {
    schemars::json_schema!({"anyOf":[fingerprint_schema(generator),{"type":"null"}]})
}

#[cfg(test)]
mod wire;

#[derive(Serialize)]
#[cfg_attr(test, derive(schemars::JsonSchema), schemars(deny_unknown_fields))]
/// Feedback observed during an operation. It does not replace its protocol result.
pub struct FeedbackView<'a> {
    /// The point bound at execution.
    pub point_id: i32,
    /// Frozen expected value and acceptance condition.
    #[cfg_attr(test, schemars(with = "super::schema::JsonValue"))]
    pub condition: &'a RawValue,
    /// Immediately preceding state, if the effective phase was granted.
    #[cfg_attr(test, schemars(with = "Option<super::schema::JsonValue>"))]
    pub baseline: Option<&'a RawValue>,
    /// Passive observation deadline.
    pub deadline_ms: Option<&'a str>,
    /// Independent disposition of the observed state.
    pub verdict: &'a str,
    /// The actual stored observation and its provenance.
    #[cfg_attr(test, schemars(with = "Option<super::schema::JsonValue>"))]
    pub observation: Option<&'a RawValue>,
}
