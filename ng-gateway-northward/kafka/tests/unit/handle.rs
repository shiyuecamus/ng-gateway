//! No host or broker is supplied: actual handle admission must precede mapping work.
use super::*;
use crate::config::KafkaPluginConfig;
use ::tokio_util::sync::CancellationToken;
use ng_gateway_northward_codec::payload::{
    compiled::{CompiledUplinkPlan, UplinkRouteSpec, UplinkRoutesSpec},
    ExprDialect, UplinkEventKind, UplinkPayloadConfig,
};
use ng_gateway_sdk::{
    admission::ByteBudget as SdkByteBudget,
    cancellation::Cancellation as CancellationCancellation,
    delivery::DeliveryFencing,
    error::{NorthwardError, NorthwardResult},
    northward::{
        model::{DeviceConnectedData, PointSnapshot},
        runtime_api::{PointChanges, PointList, ScopeChanges},
        NorthwardData,
    },
};

use std::{
    error::Error,
    io::ErrorKind as StdErrorKind,
    time::{Duration, Instant},
};
use tokio::sync::mpsc;

/// No metadata provider or native client is involved in mailbox admission.
struct NoHost;
impl NorthwardRuntimeApi for NoHost {
    fn get_point_meta(&self, _: i32) -> NorthwardResult<Option<PointSnapshot>> {
        Ok(None)
    }
    fn get_point_meta_by_path(
        &self,
        _: &str,
        _: &str,
        _: &str,
    ) -> NorthwardResult<Option<PointSnapshot>> {
        Ok(None)
    }
    fn subscribe_point_changes(&self) -> NorthwardResult<PointChanges> {
        Err(NorthwardError::NotConnected)
    }
    fn list_point_meta(&self) -> NorthwardResult<PointList> {
        Ok(PointList::Local(Vec::new()))
    }
    fn subscribe_scope_changes(&self) -> NorthwardResult<ScopeChanges> {
        Err(NorthwardError::NotConnected)
    }
}

fn compile_plan(
    app_id: i32,
    app_name: &str,
    config: &KafkaPluginConfig,
) -> NorthwardResult<Arc<CompiledUplinkPlan>> {
    let budget =
        SdkByteBudget::try_new(1024 * 1024).map_err(|_| NorthwardError::out_of_memory())?;
    CompiledUplinkPlan::compile(
        app_id,
        app_name,
        "kafka",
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
        &budget,
    )
}

#[tokio::test]
async fn disabled_uplink_excludes_events_before_queue_and_native_admission(
) -> Result<(), Box<dyn Error>> {
    let id = "00000000-0000-4000-8000-000000000196".parse()?;
    for (uplink_enabled, mapping_enabled) in [(true, false), (false, true)] {
        let mut config: KafkaPluginConfig = serde_json::from_value(
            serde_json::json!({"connection":{"bootstrapServers":"127.0.0.1:1"}}),
        )?;
        config.uplink.enabled = uplink_enabled;
        config.uplink.device_connected.enabled = mapping_enabled;
        let plan = compile_plan(196, "fixture", &config)?;
        let (tx, mut rx) = mpsc::channel(1);
        let original = ByteBudget::try_new(65536)?;
        let baseline = original.used_bytes();
        let handle = KafkaHandle::new(
            plan,
            196,
            "fixture".into(),
            Arc::new(NoHost),
            tx.clone(),
            Cancellation::from(&CancellationToken::new()),
            original.clone(),
        );
        let ticket = handle
            .submit_delivery(DeliveryRequest {
                delivery_id: id,
                data: Arc::new(NorthwardData::DeviceConnected(DeviceConnectedData {
                    device_id: 1,
                    device_name: "device".into(),
                    device_type: "fixture".into(),
                }))
                .into(),
                deadline: Instant::now() + Duration::from_secs(5),
                max_payload_bytes: 16384,
                fencing: DeliveryFencing::initial(0),
            })
            .await?;
        let receipt = ticket.wait().await?;
        assert_eq!(receipt.delivery_id, id);
        assert_eq!(receipt.confirmation, DeliveryConfirmation::NotApplicable);
        assert_eq!(tx.capacity(), 1);
        assert!(rx.try_recv().is_err());
        assert_eq!(original.used_bytes(), baseline);
    }
    Ok(())
}

/// Invalid mapping syntax fails at activation, while a full/closed mailbox rejects before
/// runtime mapping evaluation and returns its slot after an evaluation failure.
#[tokio::test]
async fn full_mailbox_refuses_before_mapping_and_returns_slot_after_encoding_failure(
) -> Result<(), Box<dyn Error>> {
    let mut bad_syntax: KafkaPluginConfig = serde_json::from_value(serde_json::json!({
        "connection": {"bootstrapServers": "127.0.0.1:1"}, "downlink": {"enabled": false}
    }))?;
    bad_syntax.uplink.device_connected.enabled = true;
    bad_syntax.uplink.device_connected.topic = "fixed".into();
    bad_syntax.uplink.device_connected.key = "device".into();
    bad_syntax.uplink.device_connected.payload = UplinkPayloadConfig::MappedJson {
        expr_dialect: ExprDialect::JqV1,
        limits: Default::default(),
        config: [("value".into(), "[".into())].into_iter().collect(),
    };
    assert!(compile_plan(194, "fixture", &bad_syntax).is_err());

    let mut config: KafkaPluginConfig = serde_json::from_value(serde_json::json!({
        "connection": {"bootstrapServers": "127.0.0.1:1"}, "downlink": {"enabled": false}
    }))?;
    config.uplink.device_connected.enabled = true;
    config.uplink.device_connected.topic = "fixed".into();
    config.uplink.device_connected.key = "device".into();
    config.uplink.device_connected.payload = UplinkPayloadConfig::MappedJson {
        expr_dialect: ExprDialect::JqV1,
        limits: Default::default(),
        config: [("value".into(), "empty".into())].into_iter().collect(),
    };
    let plan = compile_plan(194, "fixture", &config)?;
    assert_eq!(plan.device_connected.compile_count(), 1);
    let (tx, mut rx) = mpsc::channel(1);
    let original = ByteBudget::try_new(65536)?;
    let (_unused, completion) = DeliveryTicket::pair(Default::default(), None);
    tx.try_send(
        OutboundMessage {
            topic: "already-queued".into(),
            payload: Vec::new(),
            key: "device".into(),
            headers: HashMap::new(),
            ts_ms: None,
        }
        .admit(
            &original,
            completion,
            Instant::now() + Duration::from_secs(5),
        )?,
    )?;
    let handle = KafkaHandle::new(
        plan,
        194,
        "fixture".into(),
        Arc::new(NoHost),
        tx.clone(),
        CancellationCancellation::from(CancellationToken::new()),
        original,
    );
    let request = || DeliveryRequest {
        delivery_id: Default::default(),
        data: Arc::new(NorthwardData::DeviceConnected(DeviceConnectedData {
            device_id: 1,
            device_name: "device".into(),
            device_type: "fixture".into(),
        }))
        .into(),
        deadline: Instant::now() + Duration::from_secs(5),
        max_payload_bytes: 16384,
        fencing: DeliveryFencing::initial(0),
    };
    assert!(matches!(
        handle.submit_delivery(request()).await,
        Err(NorthwardError::QueueFull)
    ));
    drop(rx.recv().await.ok_or("dummy queue entry missing")?);
    assert!(matches!(
        handle.submit_delivery(request()).await,
        Err(NorthwardError::SerializationError { .. })
    ));
    assert_eq!(tx.capacity(), 1);
    drop(rx);
    assert!(matches!(
        handle.submit_delivery(request()).await,
        Err(NorthwardError::NotConnected)
    ));
    Ok(())
}

/// Original attempt revocation wins even while the bounded mailbox receiver is still alive.
#[tokio::test]
async fn original_attempt_revocation_refuses_before_cpu_encoding() -> Result<(), Box<dyn Error>> {
    let mut config: KafkaPluginConfig = serde_json::from_value(
        serde_json::json!({"connection":{"bootstrapServers":"127.0.0.1:1"}}),
    )?;
    config.uplink.device_connected.enabled = true;
    let plan = compile_plan(196, "fixture", &config)?;
    let (tx, mut rx) = mpsc::channel(1);
    let token = CancellationToken::new();
    let handle = KafkaHandle::new(
        plan,
        196,
        "fixture".into(),
        Arc::new(NoHost),
        tx.clone(),
        Cancellation::from(&token),
        ByteBudget::try_new(65536)?,
    );
    token.cancel();
    let request = DeliveryRequest {
        delivery_id: Default::default(),
        data: Arc::new(NorthwardData::DeviceConnected(DeviceConnectedData {
            device_id: 1,
            device_name: "device".into(),
            device_type: "fixture".into(),
        }))
        .into(),
        deadline: Instant::now() + Duration::from_secs(5),
        max_payload_bytes: 16384,
        fencing: DeliveryFencing::initial(0),
    };
    assert!(matches!(
        handle.submit_delivery(request).await,
        Err(NorthwardError::NotConnected)
    ));
    assert_eq!(tx.capacity(), 1);
    assert!(rx.try_recv().is_err());
    Ok(())
}

#[tokio::test]
async fn original_domain_reserves_both_backings_before_mailbox_admission(
) -> Result<(), Box<dyn Error>> {
    let mut config: KafkaPluginConfig = serde_json::from_value(
        serde_json::json!({"connection":{"bootstrapServers":"127.0.0.1:1"}}),
    )?;
    config.uplink.device_connected.enabled = true;
    config.uplink.device_connected.topic = "fixed".into();
    config.uplink.device_connected.key = "device".into();
    let plan = compile_plan(196, "fixture", &config)?;
    let (tx, mut rx) = mpsc::channel(1);
    let original = ByteBudget::try_new(65536)?;
    let baseline = original.used_bytes();
    let handle = KafkaHandle::new(
        plan,
        196,
        "fixture".into(),
        Arc::new(NoHost),
        tx.clone(),
        Cancellation::from(&CancellationToken::new()),
        original.clone(),
    );
    let request = || DeliveryRequest {
        delivery_id: Default::default(),
        data: Arc::new(NorthwardData::DeviceConnected(DeviceConnectedData {
            device_id: 1,
            device_name: "device".into(),
            device_type: "fixture".into(),
        }))
        .into(),
        deadline: Instant::now() + Duration::from_secs(5),
        max_payload_bytes: 16384,
        fencing: DeliveryFencing::initial(0),
    };
    let ticket = handle.submit_delivery(request()).await?;
    let queued = rx.try_recv()?;
    assert!(!queued.message.payload.is_empty() && !queued.message.headers.is_empty());
    assert!(queued.queued.is_admitted_by(&original) && queued.native.is_admitted_by(&original));
    let retained = queued.queued.bytes() + queued.native.bytes();
    assert_eq!(original.used_bytes(), baseline + retained);
    drop(ticket);
    assert_eq!(original.used_bytes(), baseline + retained);
    drop(queued);
    assert_eq!(original.used_bytes(), baseline);
    let other = original
        .reserve(original.limit() - baseline - retained + 1)
        .ok_or("could not stage competing retained bytes")?;
    assert!(matches!(
        handle.submit_delivery(request()).await,
        Err(NorthwardError::MemoryAdmission {
            kind: StdErrorKind::OutOfMemory
        })
    ));
    drop(other);
    assert_eq!(original.used_bytes(), baseline);
    Ok(())
}
