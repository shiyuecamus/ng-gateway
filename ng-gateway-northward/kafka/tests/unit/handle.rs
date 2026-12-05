//! No host or broker is supplied: actual handle admission must precede mapping work.
use super::*;
use ::tokio_util::sync::CancellationToken;
use ng_gateway_northward_codec::payload::UplinkPayloadConfig;
use ng_gateway_sdk::{
    cancellation::Cancellation as CancellationCancellation,
    error::{NorthwardError, NorthwardResult},
    northward::{
        model::{DeviceConnectedData, PointSnapshot},
        runtime_api::{PointChanges, PointList, ScopeChanges},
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
        let (tx, mut rx) = mpsc::channel(1);
        let original = ByteBudget::try_new(65536)?;
        let baseline = original.used_bytes();
        let handle = KafkaHandle::new(
            Arc::new(config),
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

/// A full/closed mailbox rejects before a deliberately invalid mapping can execute.
#[tokio::test]
async fn full_mailbox_refuses_before_mapping_and_returns_slot_after_encoding_failure(
) -> Result<(), Box<dyn Error>> {
    let mut config: KafkaPluginConfig = serde_json::from_value(serde_json::json!({
        "connection": {"bootstrapServers": "127.0.0.1:1"}, "downlink": {"enabled": false}
    }))?;
    config.uplink.device_connected.enabled = true;
    config.uplink.device_connected.topic = "fixed".into();
    config.uplink.device_connected.key = "device".into();
    config.uplink.device_connected.payload = UplinkPayloadConfig::MappedJson {
        limits: Default::default(),
        config: [("value".into(), "[".into())].into_iter().collect(),
    };
    let (tx, mut rx) = mpsc::channel(1);
    let original = ByteBudget::try_new(65536)?;
    let (_unused, completion) = DeliveryTicket::pair(Default::default());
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
        Arc::new(config),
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
    let (tx, mut rx) = mpsc::channel(1);
    let token = CancellationToken::new();
    let handle = KafkaHandle::new(
        Arc::new(config),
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
    let (tx, mut rx) = mpsc::channel(1);
    let original = ByteBudget::try_new(65536)?;
    let baseline = original.used_bytes();
    let handle = KafkaHandle::new(
        Arc::new(config),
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
    assert_eq!(tx.capacity(), 1);
    assert!(rx.try_recv().is_err());
    drop(other);
    assert_eq!(original.used_bytes(), baseline);
    Ok(())
}
