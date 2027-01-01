//! Authenticated control inputs and operator-facing operation details.

use super::control::{feedback::Evidence, BrokerDelivery, ControlOperation, ControlOperationEvent};
use crate::{authentication::AuthenticatedPrincipal, error::NGError};
use ng_gateway_models::{
    control::binding::PhysicalAuthorityId,
    identity::{
        ActionId, BusinessKey, ChannelId, ConfigurationRevision, DeviceId, IntentFingerprint,
        PointId,
    },
    sample::PointSample,
    value::NGValue,
};
use serde::{
    ser::{Error, SerializeMap},
    Serialize, Serializer,
};
use serde_json::Value;
use std::{sync::Arc, time::Instant};

/// Typed protocol input retains its type when the original client intent is fingerprinted.
#[derive(Debug, Clone)]
pub enum ControlValue {
    Json(Value),
    Typed(NGValue),
}

impl Serialize for ControlValue {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut map = serializer.serialize_map(None)?;
        match self {
            Self::Json(value) => {
                map.serialize_entry("encoding", "json")?;
                map.serialize_entry("value", value)?;
            }
            Self::Typed(value) => {
                if matches!(value, NGValue::Float32(value) if !value.is_finite())
                    || matches!(value, NGValue::Float64(value) if !value.is_finite())
                {
                    return Err(S::Error::custom("Non-finite control input is forbidden"));
                }
                map.serialize_entry("encoding", "typed")?;
                map.serialize_entry("valueType", &value.data_type())?;
                map.serialize_entry("value", value)?;
            }
        }
        map.end()
    }
}

/// The client intent is fingerprinted before resolving the current runtime configuration.
#[derive(Debug, Clone, Serialize)]
#[serde(
    tag = "kind",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
pub enum ControlRequest {
    PointWrite {
        point_id: PointId,
        value: ControlValue,
    },
    DevicePointWrite {
        device_id: Option<DeviceId>,
        device_name: String,
        point_key: String,
        value: ControlValue,
    },
    Action {
        action_id: ActionId,
        params: Value,
    },
    DeviceAction {
        device_id: Option<DeviceId>,
        device_name: Option<String>,
        command: String,
        params: Option<Value>,
    },
}

/// Authority is built by an authenticated entry point and cannot be deserialized from HTTP.
#[derive(Debug, Clone)]
pub struct ControlCaller {
    pub broker: Option<Arc<BrokerDelivery>>,
    /// Present only for an authenticated human entry point; never deserialized.
    pub user: Option<AuthenticatedPrincipal>,
    pub principal: String,
    pub scope: String,
    pub idempotency_key: BusinessKey,
    pub timeout_ms: Option<u64>,
    pub expected_configuration_revision: Option<ConfigurationRevision>,
    pub expected_target: ControlTargetExpectation,
    pub received_at: Instant,
}

/// Persisted execution evidence and current field observation remain separate.
#[derive(Debug, Clone)]
pub struct ControlOperationDetails {
    /// Server-projected eligibility for this live original owner; never a client grant.
    pub can_cancel: bool,
    pub operation: ControlOperation,
    pub events: Vec<ControlOperationEvent>,
    pub current_observation: Option<PointSample>,
    /// Historical feedback is not replaced by the current observation.
    pub feedback: Vec<Evidence>,
}

/// Operator intent addresses an existing immutable operation, not a newly resolved route.
#[derive(Debug, Clone)]
pub struct CancelControlRequest {
    /// A separate business identity cannot replay an already requested cancellation.
    pub idempotency_key: BusinessKey,
    /// The exact original operation reviewed by the operator.
    pub expected_fingerprint: IntentFingerprint,
    /// Explicit bounded reason, retained in the original audit.
    pub reason: String,
}

impl CancelControlRequest {
    /// Reject ambiguous identities and empty operator reasons before admission.
    pub fn validate(&self) -> Result<(), NGError> {
        if self.reason.trim().is_empty()
            || self.reason.len() > 512
            || self.reason.chars().any(char::is_control)
        {
            return Err(NGError::ConfigurationError("Cancellation requires a bounded identity, original fingerprint and operator reason".into()));
        }
        Ok(())
    }
}

/// Evidence for a human reconciliation; the original unknown fact remains immutable.
#[derive(Debug)]
pub struct ReconcileControlRequest {
    pub expected_fingerprint: IntentFingerprint,
    pub reason: String,
    pub evidence: Value,
}

/// Create a physical identity independently of mutable route names and IP addresses.
#[derive(Debug, serde::Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct CreateControlAuthority {
    pub authority_id: PhysicalAuthorityId,
    pub label: String,
}

/// Verification is bound to the exact revision displayed to the operator.
#[derive(Debug, serde::Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct VerifyControlAuthority {
    pub expected_revision: String,
    pub reason: String,
    pub evidence: Value,
}

/// Declare the engineering route, followed by a separate evidence-backed verification.
#[derive(Debug, serde::Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ProposeControlRoute {
    pub authority_id: PhysicalAuthorityId,
    pub channel_id: i32,
    pub expected_revision: Option<String>,
    pub route_snapshot: Value,
    pub reason: String,
}

/// Server-calculated permissions for the actual control routes.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ControlCapabilities {
    pub can_write_point: bool,
    pub can_execute_action: bool,
    pub can_read_all: bool,
    pub can_reconcile: bool,
    pub can_engineer: bool,
}

/// Operational control availability; reading historical evidence remains available when blocked.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ControlServiceStatus {
    pub available: bool,
    pub fault: Option<String>,
    pub active_operations: usize,
    pub maximum_active_operations: usize,
}

impl ControlServiceStatus {
    /// Apply credential readiness without replacing an earlier operational fault.
    /// Return the bootstrap diagnostic for admission by the receiving caller.
    pub fn apply_credential_readiness(&mut self, credential_ready: bool) -> Option<&'static str> {
        if credential_ready {
            return None;
        }
        self.available = false;
        self.fault.is_none().then_some(
            "An enabled administrator must finish credential setup before new controls can be admitted",
        )
    }
}

/// Optional context that the client actually displayed; IDs are checked together with the revision.
#[derive(Debug, Clone, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ControlTargetExpectation {
    pub channel_id: Option<ChannelId>,
    pub device_id: Option<DeviceId>,
}

#[cfg(test)]
#[path = "../../../tests/unit/domain/control_request/status.rs"]
mod status_tests;
