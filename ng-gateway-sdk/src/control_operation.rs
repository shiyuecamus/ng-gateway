//! Public control protocol receipt.

use ng_gateway_models::{
    control::{phase::ControlSendPhase, state::ControlOperationState},
    identity::OperationId,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;

/// Durable protocol evidence returned to a control client; never an observed field value.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ControlReceipt {
    pub operation_id: OperationId,
    pub state: ControlOperationState,
    pub phase: Option<ControlSendPhase>,
    pub reason: String,
    pub evidence: Option<Value>,
}
