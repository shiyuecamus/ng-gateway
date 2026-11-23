//! Authenticated control inputs and operator-facing operation details.

use super::control::{ControlOperation, ControlOperationEvent};
use chrono::{DateTime, Utc};
use ng_gateway_error::{NGError, NGResult};
use ng_gateway_runtime::admission::DataLease;
use ng_gateway_sdk::{
    control_binding::PhysicalAuthorityId, control_operation::ControlOperationState,
    sample::PointSample, value::NGValue,
};
use serde::{
    ser::{Error, SerializeMap},
    Serialize, Serializer,
};
use serde_json::Value;
use std::time::Instant;
use uuid::Uuid;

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
        point_id: i32,
        value: ControlValue,
    },
    DevicePointWrite {
        device_id: Option<i32>,
        device_name: String,
        point_key: String,
        value: ControlValue,
    },
    Action {
        action_id: i32,
        params: Value,
    },
    DeviceAction {
        device_id: Option<i32>,
        device_name: Option<String>,
        command: String,
        params: Option<Value>,
    },
}

/// Authority is built by an authenticated entry point and cannot be deserialized from HTTP.
#[derive(Debug, Clone)]
pub struct ControlCaller {
    /// Present only for an authenticated human entry point; never deserialized.
    pub user: Option<crate::authentication::AuthenticatedPrincipal>,
    pub principal: String,
    pub scope: String,
    pub idempotency_key: String,
    pub timeout_ms: Option<u64>,
    pub expected_configuration_revision: Option<u64>,
    pub expected_target: ControlTargetExpectation,
    pub received_at: Instant,
}

/// Persisted execution evidence and current field observation remain separate.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ControlOperationDetails {
    /// Server-projected eligibility for this live original owner; never a client grant.
    pub can_cancel: bool,
    pub operation: ControlOperation,
    pub events: Vec<ControlOperationEvent>,
    pub current_observation: Option<PointSample>,
}

/// Operator intent addresses an existing immutable operation, not a newly resolved route.
#[derive(Debug, Clone, serde::Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct CancelControlRequest {
    /// A separate business identity cannot replay an already requested cancellation.
    pub idempotency_key: String,
    /// The exact original operation reviewed by the operator.
    pub expected_fingerprint: String,
    /// Explicit bounded reason, retained in the original audit.
    pub reason: String,
}

impl CancelControlRequest {
    /// Reject ambiguous identities and empty operator reasons before admission.
    pub fn validate(&self) -> Result<(), ng_gateway_error::NGError> {
        if self.idempotency_key.is_empty()
            || self.idempotency_key.len() > 256
            || self.idempotency_key.chars().any(char::is_control)
            || self.expected_fingerprint.len() != 64
            || !self
                .expected_fingerprint
                .bytes()
                .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
            || self.reason.trim().is_empty()
            || self.reason.len() > 512
            || self.reason.chars().any(char::is_control)
        {
            return Err(ng_gateway_error::NGError::ConfigurationError("Cancellation requires a bounded identity, original fingerprint and operator reason".into()));
        }
        Ok(())
    }
}

/// Bounded discovery data; the original request and protocol evidence stay on the detail route.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ControlOperationSummary {
    pub record_sequence: String,
    pub operation_id: Uuid,
    pub principal: String,
    pub scope: String,
    pub channel_id: i32,
    pub device_id: i32,
    pub authority_id: PhysicalAuthorityId,
    pub state: ControlOperationState,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

/// SQLite's explicit, retained insertion order is independent from wall-clock changes.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ControlOperationCursor {
    pub sequence: String,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ControlOperationPage {
    pub items: Vec<ControlOperationSummary>,
    pub next_cursor: Option<ControlOperationCursor>,
}

/// Evidence for a human reconciliation; the original unknown fact remains immutable.
#[derive(Debug, serde::Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ReconcileControlRequest {
    pub expected_fingerprint: String,
    pub reason: String,
    pub evidence: Value,
}

/// Create a physical identity independently of mutable route names and IP addresses.
#[derive(Debug, serde::Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct CreateControlAuthority {
    pub authority_id: ng_gateway_sdk::control_binding::PhysicalAuthorityId,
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
    pub authority_id: ng_gateway_sdk::control_binding::PhysicalAuthorityId,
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
    /// The original receiving owner retains any newly copied bootstrap diagnostic.
    pub fn apply_credential_readiness(
        &mut self,
        credential_ready: bool,
        receiving: &DataLease,
    ) -> NGResult<()> {
        if !credential_ready {
            self.available = false;
            if self.fault.is_none() {
                self.fault = Some(
                    receiving
                        .format(format_args!("An enabled administrator must finish credential setup before new controls can be admitted"))
                        .map_err(|_| NGError::DataAdmission)?,
                );
            }
        }
        Ok(())
    }
}

/// Optional context that the client actually displayed; IDs are checked together with the revision.
#[derive(Debug, Clone, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ControlTargetExpectation {
    pub channel_id: Option<i32>,
    pub device_id: Option<i32>,
}

/// Identity-only lookup never uses the current form or current device configuration.
#[derive(Debug, serde::Deserialize, validator::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ControlIdentityQuery {
    pub idempotency_key: String,
}

#[cfg(test)]
#[path = "../../tests/unit/domain/control_request/status.rs"]
mod status_tests;
