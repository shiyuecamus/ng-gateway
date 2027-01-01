//! Durable control identity, dispatch phases and protocol-evidence states.

pub mod access;
pub mod feedback;
pub mod intent;
pub mod target;

use self::{
    intent::OriginalIntent,
    target::{RegisteredTarget, Resolution},
};
use crate::{authentication::ControlRegistrationSession, settings::BrokerLimits};
use chrono::{DateTime, Utc};
use ng_gateway_models::{
    broker::BrokerRecord,
    control::{
        binding::{ControlBinding, PhysicalAuthorityId},
        phase::ControlSendPhase,
        state::ControlOperationState,
    },
    identity::{
        AppId, AppRevision, AuthorityRevision, BindingRevision, BusinessKey, ChannelId,
        CompletionFingerprint, ConfigurationRevision, DeviceId, IntentFingerprint, OperationId,
        RouteConfigurationFingerprint,
    },
};
use serde::{Deserialize, Serialize, Serializer};
use serde_json::Value;
use std::sync::Arc;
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

/// The live app contributes its own identity and policy. The broker cannot
/// select the caller, revision or retention limits by changing the payload.
#[derive(Clone, Debug)]
pub struct BrokerDelivery {
    pub app: AppId,
    pub revision: AppRevision,
    pub record: BrokerRecord,
    pub issued_at: Option<DateTime<Utc>>,
    pub limits: BrokerLimits,
}

impl BrokerDelivery {
    /// Only a previously registered intent may be recovered beyond this window.
    pub fn timely(&self, now: DateTime<Utc>) -> bool {
        self.issued_at.is_some_and(|issued| {
            let delta = i128::from(now.timestamp_millis()) - i128::from(issued.timestamp_millis());
            (-i128::from(self.limits.future_skew_ms)..=i128::from(self.limits.maximum_age_ms))
                .contains(&delta)
        })
    }

    /// Original broker strings and the shared allocation travel with their operation.
    pub fn backing(&self) -> usize {
        size_of::<Self>() + 2 * size_of::<usize>() + self.record.position.backing()
    }
}

/// Authenticated, resolved input. Only client identity fields determine idempotency.
#[derive(Debug, Clone)]
pub struct ControlRegistration {
    pub broker: Option<Arc<BrokerDelivery>>,
    pub session: Option<ControlRegistrationSession>,
    pub operation_id: OperationId,
    pub principal: String,
    pub scope: String,
    pub idempotency_key: BusinessKey,
    pub client_request: OriginalIntent,
    pub target_snapshot: Arc<Resolution>,
    pub channel_id: ChannelId,
    pub device_id: DeviceId,
    pub authority_binding_revision: BindingRevision,
    pub binding: ControlBinding,
    pub configuration_revision: ConfigurationRevision,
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
    pub operation_id: OperationId,
    pub principal: String,
    pub scope: String,
    pub idempotency_key: BusinessKey,
    pub client_request: OriginalIntent,
    pub fingerprint: IntentFingerprint,
    /// Set once after the owned driver invocation produces its final report.
    pub completion_fingerprint: Option<CompletionFingerprint>,
    /// Immutable operator request; confirmation remains a separate protocol event.
    pub cancellation: Option<ControlCancellation>,
    pub target_snapshot: RegisteredTarget,
    pub channel_id: ChannelId,
    pub device_id: DeviceId,
    pub authority_binding_revision: BindingRevision,
    pub binding: ControlBinding,
    pub configuration_revision: ConfigurationRevision,
    pub deadline: DateTime<Utc>,
    pub state: ControlOperationState,
    pub phase: Option<ControlSendPhase>,
    pub phase_mask: u8,
    #[serde(serialize_with = "decimal_revision")]
    pub event_count: u64,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

/// Scalar projection of a committed operation. The immutable resolution,
/// client intent and physical claim graph remain with their original owners.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OperationStage {
    pub cancellation_requested: bool,
    pub operation_id: OperationId,
    pub state: ControlOperationState,
    pub phase: Option<ControlSendPhase>,
    pub phase_mask: u8,
    pub event_count: u64,
    pub completion_fingerprint: Option<CompletionFingerprint>,
    pub requires_release: bool,
    pub requires_termination: bool,
    pub updated_at: DateTime<Utc>,
}

impl From<&ControlOperation> for OperationStage {
    fn from(value: &ControlOperation) -> Self {
        Self {
            operation_id: value.operation_id,
            cancellation_requested: value.cancellation.is_some(),
            state: value.state,
            phase: value.phase,
            phase_mask: value.phase_mask,
            event_count: value.event_count,
            completion_fingerprint: value.completion_fingerprint,
            requires_release: value.binding.requires_release,
            requires_termination: value.binding.requires_termination,
            updated_at: value.updated_at,
        }
    }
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
    pub idempotency_key: BusinessKey,
    /// Exact operator reason; it is not protocol confirmation.
    pub reason: String,
    /// Accepted intent time, bounded by the original absolute send deadline.
    pub requested_at: DateTime<Utc>,
}

/// Borrowed decimal wire text avoids a temporary String while preserving option framing.
struct DecimalRevision<'a>(&'a u64);

impl Serialize for DecimalRevision<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_str(self.0)
    }
}

fn decimal_revision<S: Serializer>(value: &u64, serializer: S) -> Result<S::Ok, S::Error> {
    DecimalRevision(value).serialize(serializer)
}

/// Append-only state/phase evidence. The original Indeterminate event remains after resolution.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ControlOperationEvent {
    pub operation_id: OperationId,
    #[serde(serialize_with = "decimal_revision")]
    pub sequence: u64,
    /// Non-null only for the single state-preserving driver completion evidence event.
    pub completion_fingerprint: Option<CompletionFingerprint>,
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

impl ControlOperationEvent {
    /// Exact retained reason used to budget the independently fingerprinted completion.
    pub const COMPLETION_REASON: &'static str =
        "Owned driver invocation completed; evidence does not alter the durable outcome";
}

/// Verification is explicit evidence, never inferred from a name or IP address.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum ControlVerificationState {
    Unverified,
    Verified,
}

/// A stable engineering identity, independent from all mutable network routes.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ControlAuthority {
    pub authority_id: PhysicalAuthorityId,
    pub label: String,
    pub state: ControlVerificationState,
    pub revision: AuthorityRevision,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

/// An explicit route candidate; creating or editing it always removes verification.
#[derive(Debug, Clone)]
pub struct ControlRouteProposal {
    pub authority_id: PhysicalAuthorityId,
    pub channel_id: ChannelId,
    pub device_id: DeviceId,
    pub expected_revision: Option<BindingRevision>,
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
    pub channel_id: ChannelId,
    pub device_id: DeviceId,
    pub revision: BindingRevision,
    pub authority_revision: Option<AuthorityRevision>,
    pub state: ControlVerificationState,
    pub route_snapshot: Value,
    pub configuration_fingerprint: RouteConfigurationFingerprint,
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
    pub device_id: Option<DeviceId>,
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
#[path = "../../../tests/unit/domain/control/decimal.rs"]
mod decimal_tests;
