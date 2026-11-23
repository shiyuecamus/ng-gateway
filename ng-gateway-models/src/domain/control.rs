//! Durable control identity, dispatch phases and protocol-evidence states.

use chrono::{DateTime, Utc};
use ng_gateway_sdk::{
    control::ControlSendPhase,
    control_binding::{ControlBinding, PhysicalAuthorityId},
    control_operation::ControlOperationState,
};
use sea_orm::{sea_query::StringLen, DeriveActiveEnum, EnumIter};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use uuid::Uuid;

/// Explicit host limits; the repository supplies no service defaults.
#[derive(Debug, Clone, Copy)]
pub struct ControlCapacity {
    pub max_operations: u64,
    pub max_bytes: u64,
    pub max_event_bytes: u64,
    pub max_request_bytes: u64,
    pub max_json_depth: usize,
    pub max_json_nodes: usize,
    pub max_footprints: usize,
    pub max_binding_bytes: u64,
}

/// Authenticated, resolved input. Only client identity fields determine idempotency.
#[derive(Debug, Clone)]
pub struct ControlRegistration {
    pub session: Option<crate::authentication::ControlRegistrationSession>,
    pub operation_id: Uuid,
    pub principal: String,
    pub scope: String,
    pub idempotency_key: String,
    pub client_request: Value,
    pub target_snapshot: Value,
    pub channel_id: i32,
    pub device_id: i32,
    pub authority_binding_revision: u64,
    pub binding: ControlBinding,
    pub configuration_revision: u64,
    pub deadline: DateTime<Utc>,
}

/// An explicit piece of evidence, appended before an external caller observes the outcome.
#[derive(Debug, Clone)]
pub struct ControlTransition {
    pub state: ControlOperationState,
    pub reason: String,
    pub evidence: Option<Value>,
}

/// Unresolved evidence cannot be erased by a generic transition or automatic retry.
#[derive(Debug, Clone)]
pub enum ControlReconciliation {
    /// A late positive selection is retained as fact without reopening sending authority.
    VerifiedSelectionResponse {
        reason: String,
        evidence: Value,
    },
    VerifiedCompletion {
        state: ControlOperationState,
        reason: String,
        evidence: Value,
    },
    VerifiedCancelResponse {
        reason: String,
        evidence: Value,
    },
    VerifiedRetainedOutcome {
        reason: String,
        evidence: Value,
    },
    VerifiedReleaseResponse {
        state: ControlOperationState,
        reason: String,
        evidence: Value,
    },
    Operator {
        principal: String,
        reason: String,
        evidence: Value,
    },
}

/// Immutable identity and current durable state returned to the host coordinator.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ControlOperation {
    pub operation_id: Uuid,
    pub principal: String,
    pub scope: String,
    pub idempotency_key: String,
    pub client_request: Value,
    pub fingerprint: String,
    /// Set once after the owned driver invocation produces its final report.
    pub completion_fingerprint: Option<String>,
    /// Immutable operator request; confirmation remains a separate protocol event.
    pub cancellation: Option<ControlCancellation>,
    pub target_snapshot: Value,
    pub channel_id: i32,
    pub device_id: i32,
    #[serde(serialize_with = "decimal_revision")]
    pub authority_binding_revision: u64,
    pub binding: ControlBinding,
    #[serde(serialize_with = "decimal_revision")]
    pub configuration_revision: u64,
    pub deadline: DateTime<Utc>,
    pub state: ControlOperationState,
    pub phase: Option<ControlSendPhase>,
    pub phase_mask: u8,
    #[serde(serialize_with = "decimal_revision")]
    pub event_count: u64,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

/// One authenticated cancellation is retained with its original operation and audit.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ControlCancellation {
    /// Host-created identity, never used to resolve another physical target.
    pub request_id: Uuid,
    /// Stable authenticated original operator identity.
    pub principal: String,
    /// Business deduplication is independent from the original execution key.
    pub idempotency_key: String,
    /// Exact operator reason; it is not protocol confirmation.
    pub reason: String,
    /// Accepted intent time, bounded by the original absolute send deadline.
    pub requested_at: DateTime<Utc>,
}

/// Borrowed decimal wire text avoids a temporary String while preserving option framing.
struct DecimalRevision<'a>(&'a u64);

impl Serialize for DecimalRevision<'_> {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_str(self.0)
    }
}

fn decimal_revision<S: serde::Serializer>(value: &u64, serializer: S) -> Result<S::Ok, S::Error> {
    DecimalRevision(value).serialize(serializer)
}

fn optional_decimal_revision<S: serde::Serializer>(
    value: &Option<u64>,
    serializer: S,
) -> Result<S::Ok, S::Error> {
    match value {
        Some(value) => serializer.serialize_some(&DecimalRevision(value)),
        None => serializer.serialize_none(),
    }
}

/// Append-only state/phase evidence. The original Indeterminate event remains after resolution.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ControlOperationEvent {
    pub operation_id: Uuid,
    #[serde(serialize_with = "decimal_revision")]
    pub sequence: u64,
    /// Non-null only for the single state-preserving driver completion evidence event.
    pub completion_fingerprint: Option<String>,
    /// Present only on the single authenticated cancellation-intent event.
    pub cancellation: Option<ControlCancellation>,
    pub previous_state: Option<ControlOperationState>,
    pub state: ControlOperationState,
    pub phase: Option<ControlSendPhase>,
    pub actor: Option<String>,
    pub reason: String,
    pub evidence: Option<Value>,
    pub recorded_at: DateTime<Utc>,
}

/// Verification is explicit evidence, never inferred from a name or IP address.
#[derive(Debug, Clone, Copy, PartialEq, Eq, EnumIter, DeriveActiveEnum, Serialize, Deserialize)]
#[sea_orm(rs_type = "String", db_type = "String(StringLen::N(16))")]
#[serde(rename_all = "camelCase")]
pub enum ControlVerificationState {
    #[sea_orm(string_value = "unverified")]
    Unverified,
    #[sea_orm(string_value = "verified")]
    Verified,
}

/// A stable engineering identity, independent from all mutable network routes.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ControlAuthority {
    pub authority_id: PhysicalAuthorityId,
    pub label: String,
    pub state: ControlVerificationState,
    #[serde(serialize_with = "decimal_revision")]
    pub revision: u64,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

/// An explicit route candidate; creating or editing it always removes verification.
#[derive(Debug, Clone)]
pub struct ControlRouteProposal {
    pub authority_id: PhysicalAuthorityId,
    pub channel_id: i32,
    pub device_id: i32,
    pub expected_revision: Option<u64>,
    pub route_snapshot: Value,
}

/// Authenticated verification record, retained in append-only engineering history.
#[derive(Debug, Clone)]
pub struct ControlVerification {
    pub principal: String,
    pub reason: String,
    pub evidence: Value,
}

/// Current engineering route; its complete history remains after unbinding/deletion.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ControlRouteBinding {
    pub authority_id: PhysicalAuthorityId,
    pub channel_id: i32,
    pub device_id: i32,
    #[serde(serialize_with = "decimal_revision")]
    pub revision: u64,
    #[serde(serialize_with = "optional_decimal_revision")]
    pub authority_revision: Option<u64>,
    pub state: ControlVerificationState,
    pub route_snapshot: Value,
    pub configuration_fingerprint: String,
    pub verified_by: Option<String>,
    pub verified_at: Option<DateTime<Utc>>,
    pub verification_evidence: Option<Value>,
    pub updated_at: DateTime<Utc>,
}

/// Immutable engineering evidence for identity and route verification changes.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ControlAuthorityEvent {
    #[serde(serialize_with = "decimal_revision")]
    pub id: u64,
    pub authority_id: PhysicalAuthorityId,
    pub device_id: Option<i32>,
    pub kind: String,
    pub principal: String,
    pub reason: String,
    pub snapshot: Value,
    pub evidence: Option<Value>,
    pub recorded_at: DateTime<Utc>,
}

/// Calculate the audit reservation from every legal finite phase/state path.
/// Completion, operator cancellation and one late-selection evidence note have independent slots.
/// A future accidental cycle is rejected rather than reserving an unbounded journal.
pub fn maximum_control_events(requires_termination: bool, requires_release: bool) -> Option<usize> {
    fn visit(
        node: (ControlOperationState, Option<ControlSendPhase>, u8),
        path: &mut Vec<(ControlOperationState, Option<ControlSendPhase>, u8)>,
        requires_termination: bool,
        requires_release: bool,
    ) -> Option<usize> {
        if path.contains(&node) {
            return None;
        }
        path.push(node);
        let (state, phase, mask) = node;
        let mut maximum = 1;
        for next in [
            ControlOperationState::Registered,
            ControlOperationState::Selected,
            ControlOperationState::ReleasePending,
            ControlOperationState::ReleasePendingLate,
            ControlOperationState::AwaitingTermination,
            ControlOperationState::ServiceAccepted,
            ControlOperationState::PartialServiceAccepted,
            ControlOperationState::PartialProtocolCompleted,
            ControlOperationState::ProtocolSucceeded,
            ControlOperationState::ProtocolRejected,
            ControlOperationState::FailedBeforeDispatch,
            ControlOperationState::Cancelled,
            ControlOperationState::Expired,
            ControlOperationState::Indeterminate,
            ControlOperationState::ResolvedByOperator,
        ] {
            if state.permits_transition(phase, mask, next, requires_termination, requires_release) {
                maximum = maximum.max(
                    1 + visit(
                        (next, phase, mask),
                        path,
                        requires_termination,
                        requires_release,
                    )?,
                );
            }
        }
        for next in [
            ControlSendPhase::ParameterWrite,
            ControlSendPhase::Action,
            ControlSendPhase::Select,
            ControlSendPhase::SelectWithValue,
            ControlSendPhase::Operate,
            ControlSendPhase::Cancel,
        ] {
            if state.permits_dispatch(phase, mask, next, requires_release) {
                maximum = maximum.max(
                    1 + visit(
                        (
                            ControlOperationState::Dispatching,
                            Some(next),
                            mask | next.bit(),
                        ),
                        path,
                        requires_termination,
                        requires_release,
                    )?,
                );
            }
        }
        path.pop();
        Some(maximum)
    }
    visit(
        (ControlOperationState::Registered, None, 0),
        &mut Vec::new(),
        requires_termination,
        requires_release,
    )?
    .checked_add(3)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn phase_graph_is_finite_and_reserves_the_complete_sbo_unknown_resolution_path() {
        assert_eq!(maximum_control_events(true, false), Some(10));
        assert_eq!(maximum_control_events(false, false), Some(10));
        let enhanced = maximum_control_events(true, true);
        let normal = maximum_control_events(false, true);
        assert!(enhanced.is_some_and(|events| events > 8), "{enhanced:?}");
        assert!(normal.is_some_and(|events| events > 8), "{normal:?}");
        assert!(!ControlOperationState::Selected.permits_dispatch(
            Some(ControlSendPhase::Select),
            4,
            ControlSendPhase::Select,
            false
        ));
        assert!(!ControlOperationState::Dispatching.permits_transition(
            Some(ControlSendPhase::Operate),
            20,
            ControlOperationState::FailedBeforeDispatch,
            true,
            false,
        ));
        assert!(!ControlOperationState::Selected.is_terminal());
        assert!(!ControlOperationState::Indeterminate.is_terminal());
    }
}

#[cfg(test)]
#[path = "../../tests/unit/domain/control/decimal.rs"]
mod decimal_tests;
