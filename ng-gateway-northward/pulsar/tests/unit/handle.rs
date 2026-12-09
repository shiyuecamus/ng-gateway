//! Disabled routes complete locally without masking enabled-route transport failures.

use super::{OutboundPublish, PulsarHandle};
use crate::{config::PulsarPluginConfig, test_runtime::NoMetadataRuntime};
use ng_gateway_northward_codec::payload::{
    compiled::{CompiledUplinkPlan, UplinkRouteSpec, UplinkRoutesSpec},
    UplinkEventKind,
};
use ng_gateway_plugin_runtime::budget::native_budget;
use ng_gateway_sdk::{
    admission::ByteBudget,
    cancellation::Cancellation,
    delivery::{DeliveryConfirmation, DeliveryFencing, DeliveryRequest},
    error::NorthwardError,
    northward::{
        model::{AttributeData, DeviceConnectedData, DeviceDisconnectedData, TelemetryData},
        supervised::NorthwardHandle,
        NorthwardData,
    },
};
use std::{
    error::Error as StdError,
    sync::Arc,
    time::{Duration, Instant},
};
use tokio::{sync::mpsc, time};

type TestResult = Result<(), Box<dyn StdError + Send + Sync>>;

/// Global or event-specific disablement cannot acquire or depend on a native queue slot.
#[tokio::test]
async fn disabled_routes_complete_as_not_applicable_with_closed_native_queue() -> TestResult {
    for uplink_enabled in [false, true] {
        let mut config: PulsarPluginConfig = serde_json::from_value(serde_json::json!({
            "connection": {"serviceUrl": "pulsar://127.0.0.1:1"}
        }))?;
        config.uplink.enabled = uplink_enabled;
        config.uplink.device_connected.enabled = !uplink_enabled;
        config.uplink.device_disconnected.enabled = !uplink_enabled;
        config.uplink.telemetry.enabled = !uplink_enabled;
        config.uplink.attributes.enabled = !uplink_enabled;
        let original = ByteBudget::try_new(1024 * 1024)?;
        let budget = native_budget(&original)?;
        let plan = CompiledUplinkPlan::compile(
            1,
            "owned-disabled-routes",
            "pulsar",
            UplinkRoutesSpec {
                enabled: config.uplink.enabled,
                device_connected: UplinkRouteSpec {
                    enabled: config.uplink.device_connected.enabled,
                    event_kind: UplinkEventKind::DeviceConnected,
                    topic: config.uplink.device_connected.topic.as_str(),
                    key: config.uplink.device_connected.key.as_str(),
                    payload: &config.uplink.device_connected.payload,
                },
                device_disconnected: UplinkRouteSpec {
                    enabled: config.uplink.device_disconnected.enabled,
                    event_kind: UplinkEventKind::DeviceDisconnected,
                    topic: config.uplink.device_disconnected.topic.as_str(),
                    key: config.uplink.device_disconnected.key.as_str(),
                    payload: &config.uplink.device_disconnected.payload,
                },
                telemetry: UplinkRouteSpec {
                    enabled: config.uplink.telemetry.enabled,
                    event_kind: UplinkEventKind::Telemetry,
                    topic: config.uplink.telemetry.topic.as_str(),
                    key: config.uplink.telemetry.key.as_str(),
                    payload: &config.uplink.telemetry.payload,
                },
                attributes: UplinkRouteSpec {
                    enabled: config.uplink.attributes.enabled,
                    event_kind: UplinkEventKind::Attributes,
                    topic: config.uplink.attributes.topic.as_str(),
                    key: config.uplink.attributes.key.as_str(),
                    payload: &config.uplink.attributes.payload,
                },
            },
            &original,
        )?;
        let cancellation = Cancellation::scope(None, original)?;
        let (outbound_tx, outbound_rx) = mpsc::channel::<OutboundPublish>(1);
        drop(outbound_rx);
        let handle = PulsarHandle::new(
            plan,
            1,
            "owned-disabled-routes".into(),
            Arc::new(NoMetadataRuntime),
            outbound_tx,
            cancellation,
            budget.clone(),
        );
        let before = budget.used_bytes();
        let events = [
            NorthwardData::DeviceConnected(DeviceConnectedData {
                device_id: 1,
                device_name: "device".into(),
                device_type: "fixture".into(),
            }),
            NorthwardData::DeviceDisconnected(DeviceDisconnectedData {
                device_id: 1,
                device_name: "device".into(),
                device_type: "fixture".into(),
            }),
            NorthwardData::Telemetry(TelemetryData::new(1, "device", Vec::new())),
            NorthwardData::Attributes(AttributeData::new_client_attributes(
                1,
                "device",
                Vec::new(),
            )),
        ];
        for event in events {
            let ticket = handle
                .submit_delivery(DeliveryRequest {
                    delivery_id: Default::default(),
                    data: Arc::new(event).into(),
                    deadline: Instant::now() + Duration::from_secs(1),
                    max_payload_bytes: 16384,
                    fencing: DeliveryFencing::initial(0),
                })
                .await?;
            let outcome = time::timeout(Duration::from_secs(1), ticket.wait()).await?;
            assert!(
                matches!(outcome, Ok(ref receipt) if receipt.confirmation == DeliveryConfirmation::NotApplicable),
                "disabled route did not complete locally: {outcome:?}"
            );
            assert_eq!(budget.used_bytes(), before);
        }
    }
    Ok(())
}

/// Filtering does not turn an enabled route's closed native queue into a successful receipt.
#[tokio::test]
async fn enabled_route_keeps_disconnection_and_cancelled_attempt_errors() -> TestResult {
    let mut config: PulsarPluginConfig = serde_json::from_value(serde_json::json!({
        "connection": {"serviceUrl": "pulsar://127.0.0.1:1"}
    }))?;
    config.uplink.enabled = true;
    config.uplink.device_connected.enabled = true;
    let original = ByteBudget::try_new(1024 * 1024)?;
    let budget = native_budget(&original)?;
    let plan = CompiledUplinkPlan::compile(
        1,
        "owned-enabled-route",
        "pulsar",
        UplinkRoutesSpec {
            enabled: config.uplink.enabled,
            device_connected: UplinkRouteSpec {
                enabled: config.uplink.device_connected.enabled,
                event_kind: UplinkEventKind::DeviceConnected,
                topic: config.uplink.device_connected.topic.as_str(),
                key: config.uplink.device_connected.key.as_str(),
                payload: &config.uplink.device_connected.payload,
            },
            device_disconnected: UplinkRouteSpec {
                enabled: config.uplink.device_disconnected.enabled,
                event_kind: UplinkEventKind::DeviceDisconnected,
                topic: config.uplink.device_disconnected.topic.as_str(),
                key: config.uplink.device_disconnected.key.as_str(),
                payload: &config.uplink.device_disconnected.payload,
            },
            telemetry: UplinkRouteSpec {
                enabled: config.uplink.telemetry.enabled,
                event_kind: UplinkEventKind::Telemetry,
                topic: config.uplink.telemetry.topic.as_str(),
                key: config.uplink.telemetry.key.as_str(),
                payload: &config.uplink.telemetry.payload,
            },
            attributes: UplinkRouteSpec {
                enabled: config.uplink.attributes.enabled,
                event_kind: UplinkEventKind::Attributes,
                topic: config.uplink.attributes.topic.as_str(),
                key: config.uplink.attributes.key.as_str(),
                payload: &config.uplink.attributes.payload,
            },
        },
        &original,
    )?;
    let cancellation = Cancellation::scope(None, original)?;
    let (outbound_tx, outbound_rx) = mpsc::channel::<OutboundPublish>(1);
    drop(outbound_rx);
    let handle = PulsarHandle::new(
        plan,
        1,
        "owned-enabled-route".into(),
        Arc::new(NoMetadataRuntime),
        outbound_tx,
        cancellation,
        budget,
    );
    for cancelled in [false, true] {
        if cancelled {
            handle.cancellation.cancel();
        }
        let outcome = handle
            .submit_delivery(DeliveryRequest {
                delivery_id: Default::default(),
                data: Arc::new(NorthwardData::DeviceConnected(DeviceConnectedData {
                    device_id: 1,
                    device_name: "device".into(),
                    device_type: "fixture".into(),
                }))
                .into(),
                deadline: Instant::now() + Duration::from_secs(1),
                max_payload_bytes: 16384,
                fencing: DeliveryFencing::initial(0),
            })
            .await;
        assert!(matches!(outcome, Err(NorthwardError::NotConnected)));
    }
    Ok(())
}
