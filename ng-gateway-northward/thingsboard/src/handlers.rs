//! ThingsBoard MQTT message handlers
//!
//! This module contains handlers for processing incoming MQTT messages
//! from ThingsBoard platform, including RPC requests, attribute updates, etc.

use crate::{
    incoming::MessageInput,
    types::{
        ReceivedReply, TbControlIntent, TbGatewayRpcRequest, TbPointControlIntent,
        TbSubDeviceRpcRequest,
    },
};
use chrono::{DateTime, Utc};
use ng_gateway_models::{
    broker::{BrokerPosition, IngressReceipt, Refusal},
    identity::BusinessKey,
};
use ng_gateway_sdk::{
    error::NorthwardError,
    mqtt::router::HandlerResult,
    northward::event_ingress::NorthwardEventSender,
    northward::{
        model::{Command, POINT_WRITE_RPC_METHOD},
        types::TargetType,
        NorthwardEvent, NorthwardInput,
    },
};

use serde_json::{Map, Value};
use tracing::{debug, info};

/// Handle sub-device shared attributes changed (Gateway API).
///
/// Topic: `v1/gateway/attributes`
///
/// Payload shape (ThingsBoard docs):
/// `{ "device": "<TB device name>", "data": { "k1": "v1", ... } }`
pub async fn handle_sub_device_attributes(input: MessageInput) -> HandlerResult {
    let attributes: Map<String, Value> =
        serde_json::from_slice(&input.payload).map_err(|error| {
            NorthwardError::InvalidMessageFormat {
                reason: format!("Invalid gateway attributes: {error}"),
            }
        })?;
    // A broker may deliver both directions of the shared topic. Neither a
    // notification nor a device-keyed upload has any write authority.
    if matches!((attributes.get("device"),attributes.get("data")),
        (Some(Value::String(device)),Some(Value::Object(_))) if !device.is_empty())
    {
        debug!("Received observational shared attributes");
        return Ok(());
    }
    if !attributes.is_empty()
        && attributes
            .iter()
            .all(|(device, data)| !device.is_empty() && data.is_object())
    {
        debug!(
            devices = attributes.len(),
            "Observed gateway attribute publication"
        );
        return Ok(());
    }
    Err(NorthwardError::InvalidMessageFormat {
        reason: "Invalid gateway attribute envelope".into(),
    })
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
    let attributes: Map<String, Value> =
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
    let receipt = events_tx
        .forward(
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
                timestamp: None,
                receiving: Some(input.receiving.clone()),
            })
            .into(),
        )
        .await?;
    match receipt {
        IngressReceipt::Queued => Ok(()),
        _ => Err(NorthwardError::NotConnected),
    }
}

fn parameters(rpc: &TbSubDeviceRpcRequest<'_>) -> Option<(BusinessKey, DateTime<Utc>, Value)> {
    let source = rpc.data.params?.get();
    if rpc.data.method == POINT_WRITE_RPC_METHOD {
        let intent: TbPointControlIntent = serde_json::from_str(source).ok()?;
        if intent.point_key.trim().is_empty()
            || intent.point_key.chars().any(char::is_control)
            || !matches!(
                intent.value,
                Value::Bool(_) | Value::Number(_) | Value::String(_)
            )
        {
            return None;
        }
        let value = Value::Object(Map::from_iter([
            ("pointKey".into(), Value::String(intent.point_key)),
            ("value".into(), intent.value),
        ]));
        Some((intent.idempotency_key, intent.issued_at, value))
    } else {
        let intent: TbControlIntent = serde_json::from_str(source).ok()?;
        Some((intent.idempotency_key, intent.issued_at, intent.parameters))
    }
}

/// Only a persisted registration or original refusal can release the MQTT message.
/// Malformed envelopes have no trustworthy RPC correlation.
pub async fn handle_gateway_rpc(
    input: MessageInput,
    events_tx: &NorthwardEventSender,
) -> HandlerResult {
    let Some(position @ BrokerPosition::ThingsBoard { .. }) = input.position else {
        return Err(NorthwardError::InvalidMessageFormat {
            reason: "sub-device control requires persistent MQTT QoS 1".into(),
        });
    };
    let event = match serde_json::from_slice::<TbSubDeviceRpcRequest>(&input.payload) {
        Ok(_) if input.retained => Err(Refusal::InvalidControl),
        Ok(rpc) => {
            let (idempotency_key, timestamp, params) = match parameters(&rpc) {
                Some((key, issued_at, arguments)) => (Some(key), Some(issued_at), Some(arguments)),
                None => (None, None, None),
            };
            Ok(NorthwardEvent::CommandReceived(Command {
                received_at: input.received_at,
                correlation_id: rpc.data.id.to_string(),
                idempotency_key,
                key: rpc.data.method,
                target_type: TargetType::SubDevice,
                device_id: None,
                device_name: Some(rpc.device),
                params,
                timeout_ms: None,
                timestamp,
                receiving: Some(input.receiving.clone()),
            }))
        }
        Err(_)
            if !input.retained
                && serde_json::from_slice::<ReceivedReply>(&input.payload)
                    .is_ok_and(|reply| reply.complete()) =>
        {
            // A validated reply is an observation, not another attempted command.
            // Unknown or ambiguous payloads still require durable isolation.
            return Ok(());
        }
        Err(_) => Err(Refusal::Malformed),
    };
    let ingress = NorthwardInput::broker(position, &input.payload, event)?;
    match events_tx.forward(ingress).await? {
        IngressReceipt::Registered(_)
        | IngressReceipt::Rejected(_)
        | IngressReceipt::InvalidPayload(_) => Ok(()),
        IngressReceipt::Unavailable => Err(NorthwardError::QueueFull),
        IngressReceipt::Unknown => Err(NorthwardError::NotConnected),
        IngressReceipt::Queued => Err(NorthwardError::RuntimeError {
            reason: "no durable control receipt".into(),
        }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        config::{CommunicationConfig, ConnectionConfig, PublishLimits, ThingsBoardPluginConfig},
        handle::ThingsBoardHandle,
    };
    use ng_gateway_sdk::{
        admission::ByteBudget,
        delivery::{DeliveryFencing, DeliveryRequest},
        northward::{model::ClientRpcResponse, supervised::NorthwardHandle, NorthwardData},
    };
    use serde_json::{json, Value};
    use std::{
        error::Error as StdError,
        io::ErrorKind as StdErrorKind,
        num::NonZeroU16,
        sync::Arc,
        time::{Duration, Instant},
    };
    use tokio::{
        sync::mpsc::{self, error::TryRecvError},
        time,
    };
    use uuid::Uuid;

    type TestResult = Result<(), Box<dyn StdError>>;

    /// One explicit isolated fixture domain; production always receives the host's original domain.
    fn input(topic: &str, bytes: &[u8]) -> Result<MessageInput, Box<dyn StdError>> {
        let original = ByteBudget::try_new(16 * 1024 * 1024)?;
        let mut context = MessageInput::reserve(&original, topic, bytes, 1024 * 1024)?;
        if topic == "v1/gateway/rpc" {
            context.position = Some(packet());
        }
        Ok(MessageInput::new(context, topic, bytes)?)
    }

    fn packet() -> BrokerPosition {
        BrokerPosition::ThingsBoard {
            session: "fixture".into(),
            topic: "v1/gateway/rpc".into(),
            packet_id: NonZeroU16::MIN,
        }
    }

    async fn correlated(input: MessageInput) -> Result<Command, Box<dyn StdError>> {
        let (sender, mut receiver) = mpsc::channel(1);
        let sender = NorthwardEventSender::from(sender);
        let mut waiting = Box::pin(handle_gateway_rpc(input, &sender));
        assert!(futures::poll!(&mut waiting).is_pending());
        let (body, reply, _) = receiver.try_recv()?.into_parts();
        assert_eq!(body.broker.ok_or("missing delivery")?.position, packet());
        let NorthwardEvent::CommandReceived(command) =
            body.event.map_err(|_| "missing correlation")?
        else {
            return Err("expected command".into());
        };
        let proof = if command.idempotency_key.is_some() {
            IngressReceipt::Registered(Uuid::new_v4().try_into()?)
        } else {
            IngressReceipt::Rejected(Uuid::new_v4().try_into()?)
        };
        reply
            .ok_or("no reply slot")?
            .send(proof)
            .map_err(|_| "observer dropped")?;
        waiting.await?;
        Ok(command)
    }

    async fn decode_control(
        device: &str,
        id: i32,
        params: Value,
    ) -> Result<Command, Box<dyn StdError>> {
        correlated(input(
            "v1/gateway/rpc",
            &serde_json::to_vec(
                &json!({"device":device,"data":{"id":id,"method":"setOutput","params":params}}),
            )?,
        )?)
        .await
    }

    async fn decode_point_control(
        device: &str,
        id: i32,
        params: Value,
    ) -> Result<Command, Box<dyn StdError>> {
        correlated(input("v1/gateway/rpc",&serde_json::to_vec(&json!({"device":device,"data":{"id":id,"method":"ng.point.write","params":params}}))?)?).await
    }

    #[tokio::test]
    async fn point_rpc_preserves_the_business_key_and_exact_point_target() -> TestResult {
        let request = decode_point_control(
            "IED A",
            17,
            json!({"issuedAt":"2026-12-27T23:04:05.123Z","idempotencyKey":"operator-trip-17","pointKey":"trip","value":true}),
        )
        .await?;
        assert_eq!(request.correlation_id, "17");
        assert_eq!(request.timestamp, Some("2026-12-27T23:04:05.123Z".parse()?));
        assert_eq!(
            request.idempotency_key.as_ref().map(BusinessKey::as_ref),
            Some("operator-trip-17")
        );
        assert_eq!(request.device_name.as_deref(), Some("IED A"));
        assert_eq!(request.key, "ng.point.write");
        assert_eq!(
            request.params,
            Some(json!({"pointKey":"trip","value":true}))
        );
        let replay = decode_point_control(
            "IED A",
            99,
            json!({"issuedAt":"2026-12-27T23:04:05.123Z","idempotencyKey":"operator-trip-17","pointKey":"trip","value":true}),
        )
        .await?;
        assert_ne!(request.correlation_id, replay.correlation_id);
        assert_eq!(request.idempotency_key, replay.idempotency_key);
        assert_eq!(request.params, replay.params);
        for params in [
            json!({"pointKey":"trip","value":true}),
            json!({"issuedAt":"2026-12-27T23:04:05.123Z","idempotencyKey":"operator-trip-17","pointKey":"trip","value":true,"extra":1}),
            json!({"issuedAt":"2026-12-27T23:04:05.123Z","idempotencyKey":"operator-trip-17","pointKey":"","value":true}),
            json!({"issuedAt":"2026-12-27T23:04:05.123Z","idempotencyKey":"operator-trip-17","pointKey":"trip\n","value":true}),
            json!({"issuedAt":"2026-12-27T23:04:05.123Z","idempotencyKey":"operator-trip-17","pointKey":"trip","value":{"bad":true}}),
            json!({"issuedAt":"2026-12-27T23:04:05.123Z","idempotencyKey":"operator-trip-17","parameters":{"value":true}}),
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
        let original = decode_control("device-a", 1, json!({"issuedAt":"2026-12-27T23:04:05.123Z","idempotencyKey":"operator-intent-a", "parameters":{"value":"18446744073709551615"}})).await?;
        let retry = decode_control("device-a", 17, json!({"issuedAt":"2026-12-27T23:04:05.123Z","idempotencyKey":"operator-intent-a", "parameters":{"value":"18446744073709551615"}})).await?;
        let other = decode_control(
            "device-b",
            1,
            json!({"issuedAt":"2026-12-27T23:04:05.123Z","idempotencyKey":"operator-intent-b", "parameters":{"value":false}}),
        )
        .await?;
        assert_eq!(original.correlation_id, "1");
        assert_eq!(retry.correlation_id, "17");
        assert_eq!(other.correlation_id, "1");
        assert_eq!(
            original.idempotency_key.as_ref().map(BusinessKey::as_ref),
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
            json!({"idempotencyKey":"missing-time","parameters":{}}),
            json!({"idempotencyKey":"bad-time","issuedAt":"tomorrow","parameters":{}}),
            json!({"value":true}),
            json!({"issuedAt":"2026-12-27T23:04:05.123Z","idempotencyKey":"intent"}),
            json!({"issuedAt":"2026-12-27T23:04:05.123Z","idempotencyKey":"intent","parameters":{},"extra":1}),
            json!({"issuedAt":"2026-12-27T23:04:05.123Z","idempotencyKey":"","parameters":{}}),
            json!({"issuedAt":"2026-12-27T23:04:05.123Z","idempotencyKey":" \t","parameters":{}}),
            json!({"issuedAt":"2026-12-27T23:04:05.123Z","idempotencyKey":"a\nb","parameters":{}}),
            json!({"issuedAt":"2026-12-27T23:04:05.123Z","idempotencyKey":"x".repeat(257),"parameters":{}}),
            json!({"issuedAt":"2026-12-27T23:04:05.123Z","idempotencyKey":1,"parameters":{}}),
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
        handle_sub_device_attributes(input(
            "v1/gateway/attributes",
            br#"{"Station":{"switch":true},"device":{"status":1}}"#,
        )?)
        .await?;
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
        let Some(NorthwardEvent::CommandReceived(command)) = rx
            .recv()
            .await
            .and_then(|ingress| ingress.into_parts().0.event.ok())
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
        let (outbound, mut queued) =
            mpsc::channel(PublishLimits::try_from(&config.communication)?.host_queue);
        let handle = ThingsBoardHandle::new(config, ByteBudget::try_new(1024 * 1024)?, outbound)?;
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
                fencing: DeliveryFencing::initial(0),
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
        let original = ByteBudget::try_new(4 * 1024 * 1024)?;
        let baseline = original.used_bytes();
        let payload=br#"{"device":"meter","data":{"id":17,"method":"setOutput","params":{"issuedAt":"2026-12-27T23:04:05.123Z","idempotencyKey":"operator-a","parameters":{"value":true}}}}"#;
        let mut context = MessageInput::reserve(&original, "v1/gateway/rpc", payload, 16384)?;
        context.position = Some(packet());
        let ingress = context.received_at;
        let input = MessageInput::new(context, "v1/gateway/rpc", payload)?;
        let command = correlated(input).await?;
        let held = original.used_bytes();
        assert!(held > baseline);
        assert_eq!(command.received_at, ingress);
        let receiving = command
            .receiving
            .clone()
            .ok_or("missing original receiving receipt")?;
        assert!(receiving.is_admitted_by(&original));
        assert!(!receiving.is_admitted_by(&ByteBudget::try_new(original.limit())?));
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
        let original = ByteBudget::try_new(4 * 1024 * 1024)?;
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
        assert!(time::timeout(Duration::from_millis(20), &mut pending)
            .await
            .is_err());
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
        let original = ByteBudget::try_new(4 * 1024 * 1024)?;
        let baseline = original.used_bytes();
        let malformed = br#"{"device":null,"data":{"id":17,"method":"setOutput","params":broken}"#;
        let pressure = original
            .reserve(original.limit() - baseline)
            .ok_or("input pressure")?;
        assert!(matches!(
            MessageInput::reserve(&original, "v1/gateway/rpc", malformed, 16384),
            Err(NorthwardError::MemoryAdmission {
                kind: StdErrorKind::OutOfMemory
            })
        ));
        drop(pressure);
        assert!(serde_json::from_slice::<TbSubDeviceRpcRequest>(malformed).is_err());
        let mut context = MessageInput::reserve(&original, "v1/gateway/rpc", malformed, 16384)?;
        context.position = Some(packet());
        let message = MessageInput::new(context, "v1/gateway/rpc", malformed)?;
        let (sender, mut receiver) = mpsc::channel(1);
        let sender = NorthwardEventSender::from(sender);
        let mut waiting = Box::pin(handle_gateway_rpc(message, &sender));
        assert!(futures::poll!(&mut waiting).is_pending());
        let (body, reply, _) = receiver.try_recv()?.into_parts();
        assert!(matches!(body.event, Err(Refusal::Malformed)));
        assert_eq!(
            body.broker.ok_or("missing original witness")?.length,
            malformed.len() as u64
        );
        reply
            .ok_or("missing quarantine slot")?
            .send(IngressReceipt::InvalidPayload(Uuid::new_v4().try_into()?))
            .map_err(|_| "no receipt owner")?;
        waiting.await?;
        assert!(matches!(receiver.try_recv(), Err(TryRecvError::Empty)));
        assert_eq!(original.used_bytes(), baseline);
        Ok(())
    }
    #[tokio::test]
    async fn own_replies_do_not_consume_the_command_ledger_but_ambiguous_frames_must_be_isolated(
    ) -> TestResult {
        let (sender, mut rx) = mpsc::channel(1);
        let events = NorthwardEventSender::from(sender);
        for wire in [
            r#"{"device":"D","id":1,"data":{"accepted":false,"error":"invalid"}}"#,
            r#"{"device":"D","id":2,"data":{"accepted":true,"operation":{"operationId":"efb3c72a-70b6-421f-8bde-d0016ced4286","state":"queued"}}}"#,
        ] {
            handle_gateway_rpc(input("v1/gateway/rpc", wire.as_bytes())?, &events).await?;
            assert!(matches!(rx.try_recv(), Err(TryRecvError::Empty)));
        }
        let body=br#"{"device":"D","id":2,"data":{"accepted":false,"method":"ng.point.write","error":"invalid"}}"#;
        let mut future = Box::pin(handle_gateway_rpc(input("v1/gateway/rpc", body)?, &events));
        assert!(futures::poll!(&mut future).is_pending());
        let (attempt, reply, _) = rx.try_recv()?.into_parts();
        assert!(matches!(attempt.event, Err(Refusal::Malformed)));
        drop(reply);
        Ok(())
    }
}
