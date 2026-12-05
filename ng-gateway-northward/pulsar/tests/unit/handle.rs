//! Disabled routes complete locally without masking enabled-route transport failures.

use super::{OutboundPublish, PulsarHandle};
use crate::{config::PulsarPluginConfig, test_runtime::NoMetadataRuntime};
use ng_gateway_plugin_runtime::budget::native_budget;
use ng_gateway_sdk::{
    admission::ByteBudget,
    cancellation::Cancellation,
    delivery::{DeliveryConfirmation, DeliveryRequest},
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
        let cancellation = Cancellation::scope(None, original)?;
        let (outbound_tx, outbound_rx) = mpsc::channel::<OutboundPublish>(1);
        drop(outbound_rx);
        let handle = PulsarHandle::new(
            Arc::new(config),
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
    let cancellation = Cancellation::scope(None, original)?;
    let (outbound_tx, outbound_rx) = mpsc::channel::<OutboundPublish>(1);
    drop(outbound_rx);
    let handle = PulsarHandle::new(
        Arc::new(config),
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
            })
            .await;
        assert!(matches!(outcome, Err(NorthwardError::NotConnected)));
    }
    Ok(())
}
