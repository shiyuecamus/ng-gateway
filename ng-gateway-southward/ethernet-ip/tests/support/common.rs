use ng_driver_ethernet_ip::types::{
    EthernetIpChannel, EthernetIpChannelConfig, EthernetIpDevice, EthernetIpPoint,
};
use ng_gateway_models::value::data_type::DataType;
use ng_gateway_sdk::{
    ingress::{IngressError, IngressGeneration, IngressReceipt, PointPatch, SampleIngress},
    northward::NorthwardData,
    southward::{
        model::{ConnectionPolicy, SouthwardInitContext},
        transport::noop::NoopSouthwardTransportMeter,
        types::{AccessMode, CollectionType, DataPointType, ReportType, Status},
        RuntimeChannel, RuntimeDevice, RuntimePoint,
    },
    supervision::{observer::NoopObserverFactory, state::ConnectionState},
    transform::Transform,
};
use std::{
    collections::HashMap,
    sync::{Arc, Once},
    time::Duration,
};
use tracing::Level;

/// Simple no-op northward ingress used only for testing.
///
/// This implementation discards all published data but ensures that the driver
/// can be wired with a valid ingress without blocking.
#[derive(Debug)]
pub struct TestIngress;

impl SampleIngress for TestIngress {
    fn retire_generation(&self, _: IngressGeneration) -> Result<(), IngressError> {
        // This observation-only fixture has no authoritative withdrawal owner.
        Err(IngressError::RetirementUnconfirmed)
    }

    fn generation(&self) -> Result<IngressGeneration, IngressError> {
        Ok(IngressGeneration {
            config_epoch: 1,
            session_epoch: 1,
        })
    }
    fn accept(
        &self,
        _: IngressGeneration,
        _: &[NorthwardData],
    ) -> Result<IngressReceipt, IngressError> {
        Ok(IngressReceipt {
            accepted_samples: 0,
            changed_samples: 0,
        })
    }
    fn accept_before(
        &self,
        _: IngressGeneration,
        _: &[NorthwardData],
        _: std::time::Instant,
    ) -> Result<ng_gateway_sdk::ingress::TimedIngressReceipt, IngressError> {
        Err(IngressError::UnsupportedEnvelope)
    }
    fn accept_with_work(
        &self,
        generation: ng_gateway_sdk::ingress::IngressGeneration,
        data: &[ng_gateway_sdk::northward::NorthwardData],
        deadline: Option<std::time::Instant>,
        _work: &mut ng_gateway_sdk::ingress::IngressWork,
    ) -> Result<ng_gateway_sdk::ingress::TimedIngressReceipt, ng_gateway_sdk::ingress::IngressError>
    {
        // This observation double has no authoritative Core preparation workspace.
        match deadline {
            Some(deadline) => self.accept_before(generation, data, deadline),
            None => self.accept(generation, data).map(|receipt| {
                ng_gateway_sdk::ingress::TimedIngressReceipt {
                    receipt,
                    admitted_no_later_than: std::time::Instant::now(),
                }
            }),
        }
    }

    fn accept_patches(
        &self,
        _: IngressGeneration,
        _: &[PointPatch],
    ) -> Result<IngressReceipt, IngressError> {
        Err(IngressError::UnsupportedEnvelope)
    }
}

/// Global one-time tracing initialization guard for Ethernet/IP integration tests.
static INIT_TRACING: Once = Once::new();

/// Initialize structured `tracing` subscriber for Ethernet/IP tests.
///
/// The configuration:
/// - Uses `DEBUG` as the maximum log level to make reconnect and timeouts visible.
/// - Disables targets and timestamps to keep output compact in test runs.
pub fn init_tracing() {
    INIT_TRACING.call_once(|| {
        let _ = tracing_subscriber::fmt()
            .with_max_level(Level::DEBUG)
            .with_target(false)
            .without_time()
            .try_init();
    });
}

/// Build a minimal Ethernet/IP channel, device and points for integration testing.
///
/// Parameters:
/// - `channel_config`: complete explicit endpoint, service contract, identity and limits.
/// - `tags`: exact native wire names and types, without an implicit dynamic cast.
pub fn build_test_topology(
    channel_config: EthernetIpChannelConfig,
    tags: &[(String, DataType)],
    access_mode: AccessMode,
) -> ng_gateway_sdk::error::DriverResult<(EthernetIpChannel, EthernetIpDevice, Vec<EthernetIpPoint>)>
{
    let connection_policy = ConnectionPolicy::default();

    let channel = EthernetIpChannel {
        id: 1,
        name: "test-channel".to_string(),
        driver_id: 1,
        collection_type: CollectionType::Collection,
        report_type: ReportType::Change,
        period: Some(1000),
        status: Status::Enabled,
        connection_policy,
        config: channel_config,
    };

    let device = EthernetIpDevice {
        id: 1,
        channel_id: channel.id,
        device_name: "test-plc".to_string(),
        device_type: "ethernet-ip-simulator".to_string(),
        status: Status::Enabled,
    };

    let points: Vec<EthernetIpPoint> = tags
        .iter()
        .enumerate()
        .map(|(idx, (tag, data_type))| {
            EthernetIpPoint::try_from(ng_gateway_sdk::southward::model::PointModel {
                id: (idx + 1) as i32,
                device_id: device.id,
                name: format!("point_{idx}"),
                key: tag.clone(),
                r#type: DataPointType::Telemetry,
                data_type: *data_type,
                access_mode,
                unit: None,
                min_value: None,
                max_value: None,
                transform: Transform::default(),
                driver_config: serde_json::json!({"tagName":tag,"addressKind":"scalar"}),
            })
        })
        .collect::<ng_gateway_sdk::error::DriverResult<_>>()?;

    Ok((channel, device, points))
}

/// Bundle type for convenience in integration tests.
pub type InitContextBundle = (
    SouthwardInitContext,
    Arc<dyn RuntimeDevice>,
    Arc<[Arc<dyn RuntimePoint>]>,
);

/// Build a `SouthwardInitContext` and runtime device/points from the test topology.
pub async fn build_init_context(
    channel: EthernetIpChannel,
    device: EthernetIpDevice,
    points: Vec<EthernetIpPoint>,
) -> ng_gateway_sdk::error::DriverResult<InitContextBundle> {
    let channel_id = channel.id;
    let device_id = device.id;

    let runtime_channel: Arc<dyn RuntimeChannel> = Arc::new(channel);
    let device_arc: Arc<dyn RuntimeDevice> = Arc::new(device);

    let runtime_points_vec: Vec<Arc<dyn RuntimePoint>> = points
        .into_iter()
        .map(|p| Arc::new(p) as Arc<dyn RuntimePoint>)
        .collect();
    let runtime_points: Arc<[Arc<dyn RuntimePoint>]> = Arc::from(runtime_points_vec.as_slice());

    let mut points_by_device: HashMap<i32, Vec<Arc<dyn RuntimePoint>>> = HashMap::new();
    points_by_device.insert(device_id, runtime_points_vec);

    let bytes = <ng_driver_ethernet_ip::connector::EthernetIpConnector as ng_gateway_sdk::supervision::protocol::Connector>::preparation_bytes(runtime_channel.as_ref())?;
    let capacity = Arc::new(tokio::sync::Semaphore::new(bytes))
        .try_acquire_many_owned(u32::try_from(bytes).map_err(|_| {
            ng_gateway_sdk::error::DriverError::ConfigurationError(
                "fixture capacity overflow".into(),
            )
        })?)
        .map_err(|_| ng_gateway_sdk::error::DriverError::ResourceExhausted {
            resource: "fixture catalog quota".into(),
        })?;
    let resources = <ng_driver_ethernet_ip::connector::EthernetIpConnector as ng_gateway_sdk::supervision::protocol::Connector>::prepare_configuration(
        ng_gateway_sdk::southward::preparation::Context {
            channel: Arc::clone(&runtime_channel),
            originals: Arc::new(ng_gateway_sdk::engineering::Unavailable),
            revocations: Arc::new(ng_gateway_sdk::revocation::Unavailable),
            deadline: std::time::Instant::now() + Duration::from_secs(5),
            cancel: tokio_util::sync::CancellationToken::new(),
        }).await?.ok_or_else(|| ng_gateway_sdk::error::DriverError::ConfigurationError("fixture compiler returned no catalog quota".into()))?;
    let prepared =
        ng_gateway_sdk::southward::preparation::Prepared::new(resources, Arc::new(capacity));
    let ctx = SouthwardInitContext {
        allocation_budget: {
            let root =
                ng_gateway_sdk::admission::ByteBudget::control_bytes().expect("test root layout");
            ng_gateway_sdk::admission::ByteBudget::try_new(
                root.checked_add(256 * 1024 * 1024)
                    .expect("test quota total"),
            )
            .expect("test budget admission")
        },
        pending_ingress: {
            let root =
                ng_gateway_sdk::admission::ByteBudget::control_bytes().expect("test root layout");
            ng_gateway_sdk::admission::ByteBudget::try_new(
                root.checked_add(64 * 1024 * 1024)
                    .expect("test quota total"),
            )
            .expect("test budget admission")
        },
        prepared: Some(prepared),
        revocations: Arc::new(ng_gateway_sdk::revocation::Unavailable),
        ethernet_captures:
            ng_gateway_sdk::southward::transport::ethernet::EthernetCaptureRegistry::new(
                16,
                64 * 1024 * 1024,
            )
            .expect("valid test Ethernet interface registry"),
        devices: vec![Arc::clone(&device_arc)],
        points_by_device,
        runtime_channel,
        ingress: Arc::new(TestIngress),
        channel_id,
        transport_meter: Arc::new(NoopSouthwardTransportMeter),
        observer_factory: Arc::new(NoopObserverFactory),
    };

    Ok((ctx, device_arc, runtime_points))
}

/// Wait until connection state becomes `Connected` or timeout.
pub async fn wait_connected(
    mut conn_rx: tokio::sync::watch::Receiver<Arc<ConnectionState>>,
    timeout_dur: Duration,
) -> anyhow::Result<()> {
    let res = tokio::time::timeout(timeout_dur, async move {
        loop {
            let state = conn_rx.borrow().clone();
            if state.phase.is_connected() {
                return Ok(());
            }
            if conn_rx.changed().await.is_err() {
                return Err(anyhow::anyhow!(
                    "connection state channel closed before becoming Connected"
                ));
            }
        }
    })
    .await;

    match res {
        Ok(inner) => inner,
        Err(_) => Err(anyhow::anyhow!(
            "timeout waiting for Ethernet/IP driver to connect; please check PLC/simulator endpoint"
        )),
    }
}

/// Load an explicitly supplied manual-device configuration. There is no lab
/// identity or LAN endpoint fallback. Set NG_EIP_TEST_CHANNEL_CONFIG to the full
/// channel driver JSON, including controllerProfile and controllerIdentity.
pub fn manual_channel_config() -> ng_gateway_sdk::error::DriverResult<EthernetIpChannelConfig> {
    let raw = std::env::var("NG_EIP_TEST_CHANNEL_CONFIG").map_err(|_| {
        ng_gateway_sdk::error::DriverError::ConfigurationError(
            "Set NG_EIP_TEST_CHANNEL_CONFIG to a complete explicit manual-device channel JSON"
                .into(),
        )
    })?;
    serde_json::from_str(&raw).map_err(|error| {
        ng_gateway_sdk::error::DriverError::ConfigurationError(format!(
            "Invalid manual-device channel JSON: {error}"
        ))
    })
}
