//! Encode retained control output without cloning its charged backing.

use ng_gateway_contracts::management::control::{
    ControlBindingView, ControlCancellationView, ControlDetailView, ControlEventView,
    ControlOperationView, FeedbackView,
};
use ng_gateway_domain::domain::{
    control::{
        target::RegisteredTarget, ControlCancellation, ControlOperation, ControlOperationEvent,
    },
    control_request::ControlOperationDetails,
};
use serde::{Serialize, Serializer};

/// Control submit, cancellation and reconciliation share the operation response.
pub(in crate::api::boot) struct ControlOperationResponse(pub(super) ControlOperation);

impl Serialize for ControlOperationResponse {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        operation_view(&self.0).serialize(serializer)
    }
}

/// Keep the operation, ordered events, and sampled observation in their original owner.
pub(super) struct ControlDetailsResponse(pub(super) ControlOperationDetails);

impl Serialize for ControlDetailsResponse {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let details = &self.0;
        ControlDetailView {
            can_cancel: details.can_cancel,
            operation: operation_view(&details.operation),
            events: ControlEvents(&details.events),
            feedback: details
                .feedback
                .iter()
                .map(|entry| FeedbackView {
                    point_id: entry.point_id.into(),
                    verdict: entry.verdict.as_str(),
                    condition: &entry.condition,
                    baseline: entry.baseline.as_deref(),
                    deadline_ms: entry.deadline_ms.as_deref(),
                    observation: entry.observation.as_deref(),
                })
                .collect(),
            current_observation: details.current_observation.as_ref(),
        }
        .serialize(serializer)
    }
}

fn operation_view(operation: &ControlOperation) -> ControlOperationView<'_, RegisteredTarget> {
    ControlOperationView {
        operation_id: operation.operation_id.into(),
        principal: &operation.principal,
        scope: &operation.scope,
        idempotency_key: operation.idempotency_key.as_ref(),
        client_request: operation.client_request.as_ref(),
        fingerprint: operation.fingerprint,
        completion_fingerprint: operation.completion_fingerprint,
        cancellation: operation.cancellation.as_ref().map(cancellation_view),
        target_snapshot: &operation.target_snapshot,
        channel_id: operation.channel_id.into(),
        device_id: operation.device_id.into(),
        authority_binding_revision: operation.authority_binding_revision.into(),
        binding: ControlBindingView::from(&operation.binding),
        configuration_revision: operation.configuration_revision.into(),
        deadline: operation.deadline,
        state: operation.state,
        phase: operation.phase,
        phase_mask: operation.phase_mask,
        event_count: operation.event_count,
        created_at: operation.created_at,
        updated_at: operation.updated_at,
    }
}

fn cancellation_view(cancellation: &ControlCancellation) -> ControlCancellationView<'_> {
    ControlCancellationView {
        request_id: cancellation.request_id,
        principal: &cancellation.principal,
        idempotency_key: cancellation.idempotency_key.as_ref(),
        reason: &cancellation.reason,
        requested_at: cancellation.requested_at,
    }
}

struct ControlEvents<'a>(&'a [ControlOperationEvent]);

impl Serialize for ControlEvents<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_seq(self.0.iter().map(|event| ControlEventView {
            operation_id: event.operation_id.into(),
            sequence: event.sequence,
            completion_fingerprint: event.completion_fingerprint,
            cancellation: event.cancellation.as_ref().map(cancellation_view),
            previous_state: event.previous_state,
            state: event.state,
            phase: event.phase,
            actor: event.actor.as_deref(),
            reason: &event.reason,
            evidence: event.evidence.as_ref(),
            recorded_at: event.recorded_at,
        }))
    }
}
