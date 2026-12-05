// ThingsBoard Gateway API message types

use ng_gateway_sdk::error::NorthwardError;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::HashMap;

/// ThingsBoard attribute update notification
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TbAttributeChanged {
    pub device: String,
    pub data: HashMap<String, Value>,
}

/// ThingsBoard gateway RPC request
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TbGatewayRpcRequest {
    pub method: String,
    pub params: Option<Value>,
}

/// ThingsBoard sub-device RPC request
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TbSubDeviceRpcRequest {
    pub device: String,
    pub data: TbRpcData,
}

/// ThingsBoard RPC data structure
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TbRpcData {
    pub id: i32,
    pub method: String,
    pub params: Option<Value>,
}

/// The sole effectful sub-device intent format, carried inside ThingsBoard RPC params.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct TbControlIntent {
    pub idempotency_key: String,
    pub parameters: Value,
}

/// One exact point target under the ThingsBoard sub-device identity.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct TbPointControlIntent {
    pub idempotency_key: String,
    pub point_key: String,
    pub value: Value,
}

fn validate_business_key(key: &str) -> Result<(), NorthwardError> {
    if key.trim().is_empty() || key.len() > 256 || key.chars().any(char::is_control) {
        return Err(NorthwardError::InvalidMessageFormat {
            reason: "idempotencyKey requires 1..=256 UTF-8 bytes without control characters".into(),
        });
    }
    Ok(())
}

impl TryFrom<Option<Value>> for TbControlIntent {
    type Error = NorthwardError;
    fn try_from(value: Option<Value>) -> Result<Self, Self::Error> {
        let invalid = |reason: String| NorthwardError::InvalidMessageFormat { reason };
        let value = value.ok_or_else(|| {
            invalid("Sub-device RPC requires params={idempotencyKey,parameters}".into())
        })?;
        let intent: Self = serde_json::from_value(value).map_err(|error| {
            invalid(format!(
                "Sub-device RPC params must be exactly {{idempotencyKey,parameters}}: {error}"
            ))
        })?;
        validate_business_key(&intent.idempotency_key)?;
        Ok(intent)
    }
}

impl TryFrom<Option<Value>> for TbPointControlIntent {
    type Error = NorthwardError;

    fn try_from(value: Option<Value>) -> Result<Self, Self::Error> {
        let invalid = |reason: String| NorthwardError::InvalidMessageFormat { reason };
        let value = value.ok_or_else(|| {
            invalid("Point RPC requires params={idempotencyKey,pointKey,value}".into())
        })?;
        let intent: Self = serde_json::from_value(value).map_err(|error| {
            invalid(format!(
                "Point RPC params must be exactly {{idempotencyKey,pointKey,value}}: {error}"
            ))
        })?;
        validate_business_key(&intent.idempotency_key)?;
        if intent.point_key.trim().is_empty() || intent.point_key.chars().any(char::is_control) {
            return Err(invalid(
                "pointKey must identify one configured point without control characters".into(),
            ));
        }
        if !matches!(
            intent.value,
            Value::Bool(_) | Value::Number(_) | Value::String(_)
        ) {
            return Err(invalid("Point RPC value must be a JSON scalar".into()));
        }
        Ok(intent)
    }
}
