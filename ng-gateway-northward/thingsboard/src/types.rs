// ThingsBoard Gateway API message types

use chrono::{DateTime, Utc};
use ng_gateway_models::identity::BusinessKey;
use serde::{Deserialize, Serialize};
use serde_json::{value::RawValue, Value};
use uuid::Uuid;

/// Only the outbound response has a top-level correlation. The broker may
/// return our own publications on the same topic as commands.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct ReceivedReply {
    device: String,
    #[serde(rename = "id")]
    _id: i32,
    data: Receipt,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Receipt {
    accepted: bool,
    operation: Option<Accepted>,
    error: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Accepted {
    operation_id: Uuid,
    state: String,
}

impl ReceivedReply {
    pub(super) fn complete(&self) -> bool {
        !self.device.is_empty()
            && match (&self.data.operation, &self.data.error) {
                (Some(operation), None) => {
                    self.data.accepted
                        && !operation.operation_id.is_nil()
                        && !operation.state.is_empty()
                }
                (None, Some(reason)) => !self.data.accepted && !reason.is_empty(),
                _ => false,
            }
    }
}

/// ThingsBoard gateway RPC request
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TbGatewayRpcRequest {
    pub method: String,
    pub params: Option<Value>,
}

/// Hold the original parameter token until the method selects its format.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TbSubDeviceRpcRequest<'a> {
    pub device: String,
    #[serde(borrow)]
    pub data: TbRpcData<'a>,
}

#[derive(Debug, Deserialize)]
pub struct TbRpcData<'a> {
    pub id: i32,
    pub method: String,
    #[serde(borrow)]
    pub params: Option<&'a RawValue>,
}

/// The sole effectful sub-device intent format, carried inside ThingsBoard RPC params.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct TbControlIntent {
    pub idempotency_key: BusinessKey,
    pub issued_at: DateTime<Utc>,
    pub parameters: Value,
}

/// One exact point target under the ThingsBoard sub-device identity.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct TbPointControlIntent {
    pub idempotency_key: BusinessKey,
    pub issued_at: DateTime<Utc>,
    pub point_key: String,
    pub value: Value,
}
