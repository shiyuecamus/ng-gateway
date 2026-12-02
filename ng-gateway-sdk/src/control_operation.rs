//! Public control protocol receipt.

use ng_gateway_models::control::{phase::ControlSendPhase, state::ControlOperationState};
use serde::{Deserialize, Serialize};

/// Durable protocol evidence returned to a control client; never an observed field value.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ControlReceipt {
    pub operation_id: uuid::Uuid,
    pub state: ControlOperationState,
    pub phase: Option<ControlSendPhase>,
    pub reason: String,
    pub evidence: Option<serde_json::Value>,
}
