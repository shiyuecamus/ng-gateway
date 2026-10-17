// ThingsBoard Gateway API message types

use serde::{Deserialize, Serialize};
use std::collections::HashMap;

/// ThingsBoard attribute update notification
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TbAttributeChanged {
    pub device: String,
    pub data: HashMap<String, serde_json::Value>,
}

/// ThingsBoard gateway RPC request
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TbGatewayRpcRequest {
    pub method: String,
    pub params: Option<serde_json::Value>,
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
    pub params: Option<serde_json::Value>,
}

/// The sole effectful sub-device intent format, carried inside ThingsBoard RPC params.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct TbControlIntent {
    pub idempotency_key: String,
    pub parameters: serde_json::Value,
}

/// One exact point target under the ThingsBoard sub-device identity.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct TbPointControlIntent {
    pub idempotency_key: String,
    pub point_key: String,
    pub value: serde_json::Value,
}

fn validate_business_key(key: &str) -> Result<(), ng_gateway_sdk::error::NorthwardError> {
    if key.trim().is_empty() || key.len() > 256 || key.chars().any(char::is_control) {
        return Err(
            ng_gateway_sdk::error::NorthwardError::InvalidMessageFormat {
                reason: "idempotencyKey requires 1..=256 UTF-8 bytes without control characters"
                    .into(),
            },
        );
    }
    Ok(())
}

impl TryFrom<Option<serde_json::Value>> for TbControlIntent {
    type Error = ng_gateway_sdk::error::NorthwardError;
    fn try_from(value: Option<serde_json::Value>) -> Result<Self, Self::Error> {
        let invalid =
            |reason: String| ng_gateway_sdk::error::NorthwardError::InvalidMessageFormat { reason };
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

impl TryFrom<Option<serde_json::Value>> for TbPointControlIntent {
    type Error = ng_gateway_sdk::error::NorthwardError;

    fn try_from(value: Option<serde_json::Value>) -> Result<Self, Self::Error> {
        let invalid =
            |reason: String| ng_gateway_sdk::error::NorthwardError::InvalidMessageFormat { reason };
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
            serde_json::Value::Bool(_)
                | serde_json::Value::Number(_)
                | serde_json::Value::String(_)
        ) {
            return Err(invalid("Point RPC value must be a JSON scalar".into()));
        }
        Ok(intent)
    }
}
