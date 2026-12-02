//! ThingsBoard MQTT message handlers
//!
//! This module contains handlers for processing incoming MQTT messages
//! from ThingsBoard platform, including RPC requests, attribute updates, etc.

use crate::{
    incoming::MessageInput,
    types::{
        TbAttributeChanged, TbControlIntent, TbGatewayRpcRequest, TbPointControlIntent,
        TbSubDeviceRpcRequest,
    },
};
use chrono::Utc;
use ng_gateway_sdk::{
    error::NorthwardError,
    mqtt::router::HandlerResult,
    northward::event_ingress::NorthwardEventSender,
    northward::{
        model::{Command, POINT_WRITE_RPC_METHOD},
        types::TargetType,
        NorthwardEvent,
    },
};

use serde_json::json;
use tracing::{debug, info, warn};

/// Handle sub-device shared attributes changed (Gateway API).
///
/// Topic: `v1/gateway/attributes`
///
/// Payload shape (ThingsBoard docs):
/// `{ "device": "<TB device name>", "data": { "k1": "v1", ... } }`
pub async fn handle_sub_device_attributes(input: MessageInput) -> HandlerResult {
    let attributes: TbAttributeChanged =
        serde_json::from_slice(&input.payload).map_err(|error| {
            NorthwardError::InvalidMessageFormat {
                reason: format!("Failed to parse sub-device attributes changed: {error}"),
            }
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
pub async fn handle_gateway_device_attributes(input: MessageInput) -> HandlerResult {
    let attributes: serde_json::Map<String, serde_json::Value> =
        serde_json::from_slice(&input.payload).map_err(|error| {
            NorthwardError::InvalidMessageFormat {
                reason: format!("Failed to parse gateway shared attributes: {error}"),
            }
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
pub async fn handle_device_rpc_request(
    input: MessageInput,
    events_tx: &NorthwardEventSender,
) -> HandlerResult {
    let topic = &input.topic;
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
    let rpc_request: TbGatewayRpcRequest = serde_json::from_slice(&input.payload).map_err(|e| {
        NorthwardError::InvalidMessageFormat {
            reason: format!("Failed to parse device RPC request: {e}"),
        }
    })?;

    // Send internal event
    events_tx
        .send(
            NorthwardEvent::CommandReceived(Command {
                received_at: input.received_at,
                correlation_id: request_id,
                idempotency_key: None,
                key: rpc_request.method,
                target_type: TargetType::Gateway,
                device_id: None,
                device_name: Some("gateway".to_string()),
                params: rpc_request.params,
                timeout_ms: None,
                timestamp: Utc::now(),
                receiving: Some(input.receiving.clone()),
            })
            .into(),
        )
        .await
        .map_err(|_| NorthwardError::NotConnected)?;

    Ok(())
}

/// Handle gateway RPC (subdevice RPC)
///
/// Topic: `v1/gateway/rpc`
pub async fn handle_gateway_rpc(
    input: MessageInput,
    events_tx: &NorthwardEventSender,
) -> HandlerResult {
    debug!("Handling gateway RPC (subdevice RPC)");

    let received_at = input.received_at;
    let rpc_request: TbSubDeviceRpcRequest =
        serde_json::from_slice(&input.payload).map_err(|e| {
            NorthwardError::InvalidMessageFormat {
                reason: format!("Failed to parse gateway RPC request: {e}"),
            }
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
        .send(
            NorthwardEvent::CommandReceived(Command {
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
                receiving: Some(input.receiving.clone()),
            })
            .into(),
        )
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
    use serde_json::{json, Value};
    use std::{
        sync::Arc,
        time::{Duration, Instant},
    };
    use tokio::sync::mpsc;
    use uuid::Uuid;

    type TestResult = Result<(), Box<dyn std::error::Error>>;

    /// One explicit isolated fixture domain; production always receives the host's original domain.
    fn input(topic: &str, bytes: &[u8]) -> Result<MessageInput, Box<dyn std::error::Error>> {
        let original = ng_gateway_sdk::admission::ByteBudget::try_new(16 * 1024 * 1024)?;
        Ok(MessageInput::new(
            MessageInput::reserve(&original, topic, bytes, 1024 * 1024)?,
            topic,
            bytes,
        )?)
    }

    async fn decode_control(
        device: &str,
        id: i32,
        params: Value,
    ) -> Result<Command, Box<dyn std::error::Error>> {
        let (tx, mut rx) = mpsc::channel(1);
        let tx = NorthwardEventSender::from(tx);
        handle_gateway_rpc(
            input(
                "v1/gateway/rpc",
                &serde_json::to_vec(&json!({
                    "device": device, "data": {"id": id, "method": "setOutput", "params": params}
                }))?,
            )?,
            &tx,
        )
        .await?;
        match rx.recv().await.map(|ingress| ingress.into_parts().0) {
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
        let tx = NorthwardEventSender::from(tx);
        handle_gateway_rpc(input("v1/gateway/rpc", &serde_json::to_vec(&json!({
                "device": device, "data": {"id": id, "method": "ng.point.write", "params": params}
            }))?)?, &tx)
        .await?;
        match rx.recv().await.map(|ingress| ingress.into_parts().0) {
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
        handle_sub_device_attributes(input(
            "attributes",
            br#"{"device":"device-a","data":{"output":true}}"#,
        )?)
        .await?;
        handle_gateway_device_attributes(input("attributes", br#"{"output":true}"#)?).await?;
        assert!(
            handle_sub_device_attributes(input("attributes", br#"{"output":true}"#)?)
                .await
                .is_err()
        );
        assert!(
            handle_gateway_device_attributes(input("attributes", b"invalid-json")?)
                .await
                .is_err()
        );
        Ok(())
    }

    #[tokio::test]
    async fn gateway_management_allows_no_business_key_and_closed_host_is_reported() -> TestResult {
        let (tx, mut rx) = mpsc::channel(1);
        let tx = NorthwardEventSender::from(tx);
        handle_device_rpc_request(
            input(
                "v1/devices/me/rpc/request/23",
                br#"{"method":"getStatus","params":{}}"#,
            )?,
            &tx,
        )
        .await?;
        let Some(NorthwardEvent::CommandReceived(command)) =
            rx.recv().await.map(|ingress| ingress.into_parts().0)
        else {
            return Err("missing management command".into());
        };
        assert_eq!(command.correlation_id, "23");
        assert!(command.idempotency_key.is_none());
        assert!(matches!(command.target_type, TargetType::Gateway));
        drop(rx);
        assert!(matches!(
            handle_gateway_rpc(
                input(
                    "v1/gateway/rpc",
                    br#"{"device":"a","data":{"id":1,"method":"setOutput"}}"#
                )?,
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
        // Inspect bounded host admission without constructing any native client or socket.
        let (outbound, mut queued) = mpsc::channel(
            crate::config::PublishLimits::try_from(&config.communication)?.host_queue,
        );
        let handle = ThingsBoardHandle::new(
            config,
            ng_gateway_sdk::admission::ByteBudget::try_new(1024 * 1024)?,
            outbound,
        )?;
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
                data: Arc::new(NorthwardData::RpcResponse(response)).into(),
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
        Ok(())
    }

    /// The queued command retains its original decoded capacity after raw handler input is gone.
    #[tokio::test]
    async fn received_command_and_reply_retain_original_capacity_across_queue_and_wire_round_trip(
    ) -> TestResult {
        let original = ng_gateway_sdk::admission::ByteBudget::try_new(4 * 1024 * 1024)?;
        let baseline = original.used_bytes();
        let payload=br#"{"device":"meter","data":{"id":17,"method":"setOutput","params":{"idempotencyKey":"operator-a","parameters":{"value":true}}}}"#;
        let context = MessageInput::reserve(&original, "v1/gateway/rpc", payload, 16384)?;
        let ingress = context.received_at;
        let input = MessageInput::new(context, "v1/gateway/rpc", payload)?;
        let (sender, mut receiver) = mpsc::channel(1);
        let sender = NorthwardEventSender::from(sender);
        handle_gateway_rpc(input, &sender).await?;
        let held = original.used_bytes();
        assert!(held > baseline);
        let Some(NorthwardEvent::CommandReceived(command)) =
            receiver.recv().await.map(|ingress| ingress.into_parts().0)
        else {
            return Err("missing admitted command".into());
        };
        assert_eq!(command.received_at, ingress);
        let receiving = command
            .receiving
            .clone()
            .ok_or("missing original receiving receipt")?;
        assert!(receiving.is_admitted_by(&original));
        assert!(
            !receiving.is_admitted_by(&ng_gateway_sdk::admission::ByteBudget::try_new(
                original.limit()
            )?)
        );
        let wire = serde_json::to_vec(&command)?;
        let decoded: Command = serde_json::from_slice(&wire)?;
        assert!(
            decoded.receiving.is_none(),
            "wire data cannot mint original local budget authority"
        );
        assert_eq!(decoded.idempotency_key, command.idempotency_key);
        assert_eq!(original.used_bytes(), held);
        let reply = {
            let command = command;
            let result = ClientRpcResponse::error(
                command.correlation_id,
                command.target_type,
                0,
                command.device_name,
                "synthetic rejection".into(),
            );
            result.with_receiving(Some(receiving), None)
        };
        assert_eq!(
            original.used_bytes(),
            held,
            "original input survives in queued reply data"
        );
        let wire = serde_json::to_vec(&reply)?;
        let decoded: ClientRpcResponse = serde_json::from_slice(&wire)?;
        assert_eq!(decoded.request_id, reply.request_id);
        drop(decoded);
        let queued = Arc::new(NorthwardData::RpcResponse(reply));
        let alias = Arc::clone(&queued);
        drop(queued);
        assert_eq!(original.used_bytes(), held);
        drop(alias);
        assert_eq!(original.used_bytes(), baseline);
        Ok(())
    }

    /// Cancelling a blocked send retires only its own parsed input, not an earlier queued command.
    #[tokio::test]
    async fn cancelled_handler_send_releases_only_its_original_input_capacity() -> TestResult {
        let original = ng_gateway_sdk::admission::ByteBudget::try_new(4 * 1024 * 1024)?;
        let baseline = original.used_bytes();
        let payload = br#"{"method":"getStatus","params":{}}"#;
        let topic = "v1/devices/me/rpc/request/17";
        let (sender, receiver) = mpsc::channel(1);
        let sender = NorthwardEventSender::from(sender);
        let first = MessageInput::new(
            MessageInput::reserve(&original, topic, payload, 16384)?,
            topic,
            payload,
        )?;
        handle_device_rpc_request(first, &sender).await?;
        let first_held = original.used_bytes();
        let second = MessageInput::new(
            MessageInput::reserve(&original, topic, payload, 16384)?,
            topic,
            payload,
        )?;
        let mut pending = Box::pin(handle_device_rpc_request(second, &sender));
        assert!(
            tokio::time::timeout(Duration::from_millis(20), &mut pending)
                .await
                .is_err()
        );
        assert!(original.used_bytes() > first_held);
        drop(pending);
        assert_eq!(original.used_bytes(), first_held);
        drop(receiver);
        assert_eq!(original.used_bytes(), baseline);
        Ok(())
    }

    /// Admission is before serde; when admitted, the original typed parser keeps first-error order.
    #[tokio::test]
    async fn received_quota_refusal_precedes_parse_and_original_parse_error_is_preserved(
    ) -> TestResult {
        let original = ng_gateway_sdk::admission::ByteBudget::try_new(4 * 1024 * 1024)?;
        let baseline = original.used_bytes();
        let malformed = br#"{"device":null,"data":{"id":17,"method":"setOutput","params":broken}"#;
        let pressure = original
            .reserve(original.limit() - baseline)
            .ok_or("input pressure")?;
        assert!(matches!(
            MessageInput::reserve(&original, "v1/gateway/rpc", malformed, 16384),
            Err(NorthwardError::MemoryAdmission {
                kind: std::io::ErrorKind::OutOfMemory
            })
        ));
        drop(pressure);
        let expected = serde_json::from_slice::<TbSubDeviceRpcRequest>(malformed)
            .err()
            .ok_or("expected native parse failure")?
            .to_string();
        let message = MessageInput::new(
            MessageInput::reserve(&original, "v1/gateway/rpc", malformed, 16384)?,
            "v1/gateway/rpc",
            malformed,
        )?;
        let (sender, mut receiver) = mpsc::channel(1);
        let sender = NorthwardEventSender::from(sender);
        assert!(
            matches!(handle_gateway_rpc(message,&sender).await,Err(NorthwardError::InvalidMessageFormat {reason}) if reason==format!("Failed to parse gateway RPC request: {expected}"))
        );
        assert!(matches!(
            receiver.try_recv(),
            Err(mpsc::error::TryRecvError::Empty)
        ));
        assert_eq!(original.used_bytes(), baseline);
        Ok(())
    }
}
