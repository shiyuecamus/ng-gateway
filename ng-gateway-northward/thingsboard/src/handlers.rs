//! ThingsBoard MQTT message handlers
//!
//! This module contains handlers for processing incoming MQTT messages
//! from ThingsBoard platform, including RPC requests, attribute updates, etc.

use crate::types::{
    TbAttributeChanged, TbControlIntent, TbGatewayRpcRequest, TbPointControlIntent,
    TbSubDeviceRpcRequest,
};
use chrono::Utc;
use ng_gateway_sdk::{
    error::NorthwardError,
    mqtt::router::HandlerResult,
    northward::{
        model::{Command, POINT_WRITE_RPC_METHOD},
        types::TargetType,
        NorthwardEvent,
    },
};
use serde_json::json;
use tokio::sync::mpsc;
use tracing::{debug, info, warn};

/// Handle sub-device shared attributes changed (Gateway API).
///
/// Topic: `v1/gateway/attributes`
///
/// Payload shape (ThingsBoard docs):
/// `{ "device": "<TB device name>", "data": { "k1": "v1", ... } }`
#[inline]
pub async fn handle_sub_device_attributes(payload: &[u8]) -> HandlerResult {
    let attributes: TbAttributeChanged =
        serde_json::from_slice(payload).map_err(|error| NorthwardError::InvalidMessageFormat {
            reason: format!("Failed to parse sub-device attributes changed: {error}"),
        })?;
    warn!(attribute_count=attributes.data.len(), device_name_length=attributes.device.len(),
        "Shared attributes are observational configuration updates, not field control; no write was emitted. Use action RPC params={{idempotencyKey,parameters}} or ng.point.write params={{idempotencyKey,pointKey,value}} with a caller-owned business key");
    Ok(())
}

/// Handle gateway device attributes changed (Device API).
///
/// Topic: `v1/devices/me/attributes`
///
/// Notes:
/// - This topic reflects shared attributes updates for the gateway device itself.
/// - Payload is typically a plain JSON object (key-value map), NOT the `{device,data}` wrapper.
/// - Current best practice for ng-gateway: keep it read-only (observability only) unless
///   a dedicated gateway-level control surface is defined.
#[inline]
pub async fn handle_gateway_device_attributes(payload: &[u8]) -> HandlerResult {
    let attributes: serde_json::Map<String, serde_json::Value> = serde_json::from_slice(payload)
        .map_err(|error| NorthwardError::InvalidMessageFormat {
            reason: format!("Failed to parse gateway shared attributes: {error}"),
        })?;
    info!(
        attribute_count = attributes.len(),
        "Gateway shared attributes are observational configuration updates; no field control was emitted"
    );
    Ok(())
}

/// Handle device RPC request
///
/// Topic: `v1/devices/me/rpc/request/+`
#[inline]
pub async fn handle_device_rpc_request(
    topic: &str,
    payload: &[u8],
    events_tx: &mpsc::Sender<NorthwardEvent>,
) -> HandlerResult {
    debug!("Handling device RPC request on topic: {topic}");

    // Extract request ID from topic
    let request_id = topic
        .split('/')
        .next_back()
        .ok_or(NorthwardError::InvalidMessageFormat {
            reason: "Request ID not found in topic".to_string(),
        })?
        .to_string();

    // Parse RPC request
    let rpc_request: TbGatewayRpcRequest =
        serde_json::from_slice(payload).map_err(|e| NorthwardError::InvalidMessageFormat {
            reason: format!("Failed to parse device RPC request: {e}"),
        })?;

    // Send internal event
    events_tx
        .send(NorthwardEvent::CommandReceived(Command {
            received_at: std::time::Instant::now(),
            correlation_id: request_id,
            idempotency_key: None,
            key: rpc_request.method,
            target_type: TargetType::Gateway,
            device_id: None,
            device_name: Some("gateway".to_string()),
            params: rpc_request.params,
            timeout_ms: None,
            timestamp: Utc::now(),
        }))
        .await
        .map_err(|_| NorthwardError::NotConnected)?;

    Ok(())
}

/// Handle gateway RPC (subdevice RPC)
///
/// Topic: `v1/gateway/rpc`
#[inline]
pub async fn handle_gateway_rpc(
    payload: &[u8],
    events_tx: &mpsc::Sender<NorthwardEvent>,
) -> HandlerResult {
    debug!("Handling gateway RPC (subdevice RPC)");

    let received_at = std::time::Instant::now();
    let rpc_request: TbSubDeviceRpcRequest =
        serde_json::from_slice(payload).map_err(|e| NorthwardError::InvalidMessageFormat {
            reason: format!("Failed to parse gateway RPC request: {e}"),
        })?;

    let intent = if rpc_request.data.method == POINT_WRITE_RPC_METHOD {
        TbPointControlIntent::try_from(rpc_request.data.params).map(|intent| {
            (
                intent.idempotency_key,
                json!({"pointKey":intent.point_key,"value":intent.value}),
            )
        })
    } else {
        TbControlIntent::try_from(rpc_request.data.params)
            .map(|intent| (intent.idempotency_key, intent.parameters))
    };
    let (idempotency_key, parameters) = match intent {
        Ok((key, parameters)) => (Some(key), Some(parameters)),
        Err(error) => {
            // Keep correlation so the host's existing response owner can reject explicitly.
            // Missing identity never substitutes a sequence number or an empty parameter object.
            warn!(correlation_id=rpc_request.data.id, %error, "RPC control intent rejected before target resolution");
            (None, None)
        }
    };
    events_tx
        .send(NorthwardEvent::CommandReceived(Command {
            received_at,
            correlation_id: rpc_request.data.id.to_string(),
            idempotency_key,
            key: rpc_request.data.method,
            target_type: TargetType::SubDevice,
            device_id: None,
            device_name: Some(rpc_request.device),
            params: parameters,
            timeout_ms: None,
            timestamp: chrono::Utc::now(),
        }))
        .await
        .map_err(|_| NorthwardError::NotConnected)?;

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        config::{CommunicationConfig, ConnectionConfig, ThingsBoardPluginConfig},
        handle::ThingsBoardHandle,
    };
    use ng_gateway_sdk::{
        delivery::DeliveryRequest,
        northward::{model::ClientRpcResponse, supervised::NorthwardHandle, NorthwardData},
    };
    use rumqttc::{AsyncClient, MqttOptions};
    use serde_json::{json, Value};
    use std::{
        sync::Arc,
        time::{Duration, Instant},
    };
    use uuid::Uuid;

    type TestResult = Result<(), Box<dyn std::error::Error>>;

    async fn decode_control(
        device: &str,
        id: i32,
        params: Value,
    ) -> Result<Command, Box<dyn std::error::Error>> {
        let (tx, mut rx) = mpsc::channel(1);
        handle_gateway_rpc(
            &serde_json::to_vec(&json!({
                "device": device, "data": {"id": id, "method": "setOutput", "params": params}
            }))?,
            &tx,
        )
        .await?;
        match rx.recv().await {
            Some(NorthwardEvent::CommandReceived(command)) => Ok(command),
            event => Err(format!("expected one correlated command, received {event:?}").into()),
        }
    }

    async fn decode_point_control(
        device: &str,
        id: i32,
        params: Value,
    ) -> Result<Command, Box<dyn std::error::Error>> {
        let (tx, mut rx) = mpsc::channel(1);
        handle_gateway_rpc(
            &serde_json::to_vec(&json!({
                "device": device, "data": {"id": id, "method": "ng.point.write", "params": params}
            }))?,
            &tx,
        )
        .await?;
        match rx.recv().await {
            Some(NorthwardEvent::CommandReceived(command)) => Ok(command),
            event => {
                Err(format!("expected one correlated point command, received {event:?}").into())
            }
        }
    }

    #[tokio::test]
    async fn point_rpc_preserves_the_business_key_and_exact_point_target() -> TestResult {
        let request = decode_point_control(
            "IED A",
            17,
            json!({"idempotencyKey":"operator-trip-17","pointKey":"trip","value":true}),
        )
        .await?;
        assert_eq!(request.correlation_id, "17");
        assert_eq!(request.idempotency_key.as_deref(), Some("operator-trip-17"));
        assert_eq!(request.device_name.as_deref(), Some("IED A"));
        assert_eq!(request.key, "ng.point.write");
        assert_eq!(
            request.params,
            Some(json!({"pointKey":"trip","value":true}))
        );
        let replay = decode_point_control(
            "IED A",
            99,
            json!({"idempotencyKey":"operator-trip-17","pointKey":"trip","value":true}),
        )
        .await?;
        assert_ne!(request.correlation_id, replay.correlation_id);
        assert_eq!(request.idempotency_key, replay.idempotency_key);
        assert_eq!(request.params, replay.params);
        for params in [
            json!({"pointKey":"trip","value":true}),
            json!({"idempotencyKey":"operator-trip-17","pointKey":"trip","value":true,"extra":1}),
            json!({"idempotencyKey":"operator-trip-17","pointKey":"","value":true}),
            json!({"idempotencyKey":"operator-trip-17","pointKey":"trip\n","value":true}),
            json!({"idempotencyKey":"operator-trip-17","pointKey":"trip","value":{"bad":true}}),
            json!({"idempotencyKey":"operator-trip-17","parameters":{"value":true}}),
        ] {
            let rejected = decode_point_control("IED A", 100, params).await?;
            assert_eq!(rejected.correlation_id, "100");
            assert!(rejected.idempotency_key.is_none());
            assert!(rejected.params.is_none());
        }
        Ok(())
    }

    #[tokio::test]
    async fn correlation_sequence_never_becomes_business_identity() -> TestResult {
        let original = decode_control("device-a", 1, json!({"idempotencyKey":"operator-intent-a", "parameters":{"value":"18446744073709551615"}})).await?;
        let retry = decode_control("device-a", 17, json!({"idempotencyKey":"operator-intent-a", "parameters":{"value":"18446744073709551615"}})).await?;
        let other = decode_control(
            "device-b",
            1,
            json!({"idempotencyKey":"operator-intent-b", "parameters":{"value":false}}),
        )
        .await?;
        assert_eq!(original.correlation_id, "1");
        assert_eq!(retry.correlation_id, "17");
        assert_eq!(other.correlation_id, "1");
        assert_eq!(
            original.idempotency_key.as_deref(),
            Some("operator-intent-a")
        );
        assert_eq!(original.idempotency_key, retry.idempotency_key);
        assert_ne!(original.idempotency_key, other.idempotency_key);
        assert_eq!(
            original.params,
            Some(json!({"value":"18446744073709551615"}))
        );
        assert_eq!(original.params, retry.params);
        Ok(())
    }

    #[tokio::test]
    async fn malformed_control_intents_preserve_reply_owner_but_grant_no_identity() -> TestResult {
        for params in [
            Value::Null,
            json!({"value":true}),
            json!({"idempotencyKey":"intent"}),
            json!({"idempotencyKey":"intent","parameters":{},"extra":1}),
            json!({"idempotencyKey":"","parameters":{}}),
            json!({"idempotencyKey":" \t","parameters":{}}),
            json!({"idempotencyKey":"a\nb","parameters":{}}),
            json!({"idempotencyKey":"x".repeat(257),"parameters":{}}),
            json!({"idempotencyKey":1,"parameters":{}}),
        ] {
            let command = decode_control("device-a", 1, params.clone()).await?;
            assert_eq!(command.correlation_id, "1");
            assert_eq!(command.device_name.as_deref(), Some("device-a"));
            assert!(
                command.idempotency_key.is_none(),
                "invalid intent granted an identity: {params}"
            );
            assert!(
                command.params.is_none(),
                "invalid intent acquired default parameters: {params}"
            );
        }
        Ok(())
    }

    #[tokio::test]
    async fn shared_attributes_only_validate_notifications_and_never_produce_control() -> TestResult
    {
        // The notification handlers deliberately have neither an event sender nor a runtime writer.
        handle_sub_device_attributes(br#"{"device":"device-a","data":{"output":true}}"#).await?;
        handle_gateway_device_attributes(br#"{"output":true}"#).await?;
        assert!(handle_sub_device_attributes(br#"{"output":true}"#)
            .await
            .is_err());
        assert!(handle_gateway_device_attributes(b"invalid-json")
            .await
            .is_err());
        Ok(())
    }

    #[tokio::test]
    async fn gateway_management_allows_no_business_key_and_closed_host_is_reported() -> TestResult {
        let (tx, mut rx) = mpsc::channel(1);
        handle_device_rpc_request(
            "v1/devices/me/rpc/request/23",
            br#"{"method":"getStatus","params":{}}"#,
            &tx,
        )
        .await?;
        let Some(NorthwardEvent::CommandReceived(command)) = rx.recv().await else {
            return Err("missing management command".into());
        };
        assert_eq!(command.correlation_id, "23");
        assert!(command.idempotency_key.is_none());
        assert!(matches!(command.target_type, TargetType::Gateway));
        drop(rx);
        assert!(matches!(
            handle_gateway_rpc(
                br#"{"device":"a","data":{"id":1,"method":"setOutput"}}"#,
                &tx
            )
            .await,
            Err(NorthwardError::NotConnected)
        ));
        Ok(())
    }

    #[tokio::test]
    async fn rejection_reply_retains_original_numeric_correlation() -> TestResult {
        let command = decode_control("device-a", i32::MAX, json!({"value":true})).await?;
        assert!(command.idempotency_key.is_none());
        let config = Arc::new(ThingsBoardPluginConfig {
            connection: ConnectionConfig::None {
                host: "127.0.0.1".into(),
                port: 1883,
                client_id: Some("identity-test".into()),
            },
            communication: CommunicationConfig {
                qos: 1,
                ..CommunicationConfig::default()
            },
        });
        // No event-loop polling or socket connection: inspect the real encoder's native queue.
        let (client, event_loop) =
            AsyncClient::new(MqttOptions::new("identity-test", "127.0.0.1", 1883), 1);
        let (outbound, mut queued) = mpsc::channel(1);
        let handle = ThingsBoardHandle::new(config, client, outbound);
        let response = ClientRpcResponse::error(
            command.correlation_id,
            command.target_type,
            0,
            command.device_name,
            "missing explicit business identity".into(),
        );
        let delivery_id = Uuid::new_v4();
        let ticket = handle
            .submit_delivery(DeliveryRequest {
                delivery_id,
                data: Arc::new(NorthwardData::RpcResponse(response)),
                deadline: Instant::now() + Duration::from_secs(1),
                max_payload_bytes: 4096,
            })
            .await?;
        assert_eq!(ticket.delivery_id, delivery_id);
        let mut delivery = queued.recv().await.ok_or("missing encoded response")?;
        let message = delivery
            .messages
            .pop_front()
            .ok_or("missing MQTT message")?;
        assert_eq!(message.topic, "v1/gateway/rpc");
        let wire: Value = serde_json::from_slice(&message.payload)?;
        assert_eq!(wire["id"], i32::MAX);
        assert_eq!(wire["device"], "device-a");
        assert_eq!(wire["data"]["accepted"], false);
        assert!(wire.get("idempotencyKey").is_none());
        assert!(delivery.messages.is_empty());
        drop(event_loop);
        Ok(())
    }
}
