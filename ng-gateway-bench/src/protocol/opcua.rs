use crate::{
    ingress::ReadBenchmarkIngress,
    protocol::{ChannelRuntime, PointsByDevice},
};
use ng_driver_opcua::{
    connector::OpcUaConnector,
    types::{
        OpcUaChannel, OpcUaChannelConfig, OpcUaDevice, OpcUaPoint, SecurityMode, SecurityPolicy,
    },
};
use ng_gateway_models::value::data_type::DataType;
use ng_gateway_sdk::{
    admission::ByteBudget,
    allocation::{PreparedShared, Shared},
    error::{DriverError, DriverResult},
    ingress::SampleIngress,
    installation::InstallationRoot,
    revocation,
    southward::opcua_client::Authentication,
    southward::{
        model::{ConnectionPolicy, SouthwardInitContext},
        supervised::SupervisedDriver,
        transport::{ethernet::EthernetCaptureRegistry, noop::NoopSouthwardTransportMeter},
        types::{AccessMode, CollectionType, DataPointType, ReportType, Status},
        Driver, RuntimeChannel, RuntimeDevice, RuntimePoint,
    },
    supervision::{
        observer::NoopObserverFactory,
        protocol::Connector,
        r#loop::{SupervisorLoop, SupervisorParams},
    },
    transform::Transform,
};
use std::{collections::HashMap, env, sync::Arc};
use tracing::Span;

/// Arguments for `build_opcua_channel_runtime`.
///
/// # Design
/// This struct exists to keep the benchmark harness readable and to satisfy
/// `clippy::too_many_arguments` when clippy is run with `-D warnings`.
#[derive(Debug, Clone)]
pub struct OpcuaChannelRuntimeArgs {
    /// Channel index in the benchmark scenario (0-based).
    pub channel_idx: usize,
    /// Device count per channel.
    pub devices_per_channel: usize,
    /// Point count per device.
    pub points_per_device: usize,
    /// Collection period in milliseconds.
    pub period_ms: u32,
    /// OPC UA endpoint url.
    pub endpoint_url: String,
    /// Application name.
    pub application_name: String,
    /// Application uri.
    pub application_uri: String,
    /// NodeId start for `ns=3;i=...`.
    pub node_id_start: u32,
    /// Explicit engineering namespace identity, never a session-local numeric index.
    pub namespace_uri: String,
}

/// Create an OPC UA channel runtime for benchmarks.
///
/// # Assumptions
/// - Node identities use the supplied namespace URI and a checked numeric range.
/// - All points are Float32.
pub async fn build_opcua_channel_runtime(
    args: OpcuaChannelRuntimeArgs,
) -> DriverResult<ChannelRuntime> {
    let runtime_channel: Arc<OpcUaChannel> = Arc::new(OpcUaChannel {
        id: (2000 + args.channel_idx) as i32,
        name: format!("bench-opcua-ch-{}", args.channel_idx),
        driver_id: 0,
        collection_type: CollectionType::Collection,
        report_type: ReportType::Always,
        period: Some(args.period_ms),
        status: Status::Enabled,
        connection_policy: ConnectionPolicy::default(),
        // Decode the driver-owned configuration contract so optional defaults
        // remain owned by the driver rather than a native-library dependency.
        config: serde_json::from_value::<OpcUaChannelConfig>(serde_json::json!({
            "applicationName": args.application_name,
            "applicationUri": args.application_uri,
            "url": args.endpoint_url,
            "auth": Authentication::Anonymous,
            "securityPolicy": SecurityPolicy::None,
            "securityMode": SecurityMode::None,
            "trustedServerCerts": [],
            "sessionTimeout": 30_000,
            "keepAliveInterval": 30_000,
            "maxFailedKeepAliveCount": 3,
            "subscribeBatchSize": 256,
            "maxConcurrentReads": 4,
            "maxTimeouts": 3,
        }))
        .map_err(|error| {
            DriverError::ConfigurationError(format!(
                "OPC UA benchmark configuration is invalid: {error}"
            ))
        })?,
    });

    let ingress = Arc::new(ReadBenchmarkIngress::new());
    let observer = ingress.observer();

    let mut devices: Vec<Arc<dyn RuntimeDevice>> = Vec::with_capacity(args.devices_per_channel);
    let mut points_by_device: HashMap<i32, Vec<Arc<dyn RuntimePoint>>> =
        HashMap::with_capacity(args.devices_per_channel);

    for dev_idx in 0..args.devices_per_channel {
        // Keep ids within i32 range even for high scenario fan-out.
        let dev_id = (11_000_000i32)
            .saturating_add((args.channel_idx as i32).saturating_mul(10_000))
            .saturating_add(dev_idx as i32);
        let dev = Arc::new(OpcUaDevice {
            id: dev_id,
            channel_id: runtime_channel.id,
            device_name: format!("bench-opcua-dev-{}-{}", args.channel_idx, dev_idx),
            device_type: "bench-opcua".to_string(),
            status: Status::Enabled,
        }) as Arc<dyn RuntimeDevice>;

        let mut pts: Vec<Arc<dyn RuntimePoint>> = Vec::with_capacity(args.points_per_device);
        for i in 0..args.points_per_device {
            let offset = u32::try_from(i).map_err(|_| {
                DriverError::ValidationError("OPC UA point count exceeds u32".into())
            })?;
            let nid = args.node_id_start.checked_add(offset).ok_or_else(|| {
                DriverError::ValidationError("OPC UA node identifier range overflows".into())
            })?;
            let escaped_uri = args.namespace_uri.replace('%', "%25").replace(';', "%3B");
            let node_id = format!("nsu={escaped_uri};i={nid}").parse()?;
            let point = OpcUaPoint {
                id: (12_000_000i32)
                    .saturating_add((args.channel_idx as i32).saturating_mul(1_000_000))
                    .saturating_add((dev_idx as i32).saturating_mul(10_000))
                    .saturating_add(i as i32),
                device_id: dev_id,
                name: format!("p{}", i),
                key: format!("dev{}_p{}", dev_idx, i),
                r#type: DataPointType::Telemetry,
                data_type: DataType::Float32,
                access_mode: AccessMode::ReadWrite,
                unit: None,
                min_value: None,
                max_value: None,
                transform: Transform::default(),
                node_id,
            };
            pts.push(Arc::new(point) as Arc<dyn RuntimePoint>);
        }
        points_by_device.insert(dev_id, pts);
        devices.push(dev);
    }

    let mut collect_items: PointsByDevice = Vec::with_capacity(devices.len());

    for dev in devices.iter() {
        let dev_id = dev.id();
        let pts = points_by_device.get(&dev_id).cloned().unwrap_or_default();
        let pts_arc: Arc<[Arc<dyn RuntimePoint>]> = Arc::from(pts.into_boxed_slice());

        collect_items.push((Arc::clone(dev), pts_arc));
    }

    let channel_id = runtime_channel.id();

    let ctx = {
        let allocation_budget =
            ByteBudget::try_new(256 * 1024 * 1024).map_err(|_| DriverError::ServiceUnavailable)?;
        SouthwardInitContext {
            installation_root: InstallationRoot::new(
                &env::current_dir()
                    .map_err(|err| DriverError::ConfigurationError(err.to_string()))?,
                &allocation_budget,
            )
            .map_err(|err| DriverError::ConfigurationError(err.to_string()))?,
            model_budget: allocation_budget.clone(),
            allocation_budget,
            pending_ingress: ByteBudget::try_new(64 * 1024 * 1024)
                .map_err(|_| DriverError::ServiceUnavailable)?,
            prepared: None,
            revocations: Arc::new(revocation::Unavailable),
            ethernet_captures: EthernetCaptureRegistry::new(16, 64 * 1024 * 1024)?,
            devices: devices.clone(),
            points_by_device: collect_items
                .iter()
                .map(|(d, pts)| (d.id(), pts.to_vec()))
                .collect(),
            runtime_channel: runtime_channel as Arc<dyn RuntimeChannel>,
            ingress: Arc::clone(&ingress) as Arc<dyn SampleIngress>,
            channel_id,
            transport_meter: Arc::new(NoopSouthwardTransportMeter),
            observer_factory: Arc::new(NoopObserverFactory),
        }
    };

    let output_storage =
        PreparedShared::<SupervisedDriver<OpcUaConnector>>::try_new(&ctx.allocation_budget)
            .map_err(|error| {
                DriverError::ExecutionError(format!(
                    "benchmark driver output admission refused: {error}"
                ))
            })?;
    let supervisor_ingress = Arc::clone(&ctx.ingress);
    let connector = <OpcUaConnector as Connector>::new(ctx).await?;
    let (loop_, _state_rx) = SupervisorLoop::new_with_span(
        connector,
        SupervisorParams::default(),
        observer,
        Span::current(),
        Some(supervisor_ingress),
    );
    let driver: SupervisedDriver<OpcUaConnector> = SupervisedDriver::new(loop_);
    let driver: Shared<dyn Driver> = output_storage
        .initialize(driver)
        .map_err(|error| {
            DriverError::ExecutionError(format!("driver output initialization failed: {error}"))
        })?
        .map(|value| value as &dyn Driver);

    Ok(ChannelRuntime::new(
        args.channel_idx,
        driver,
        ingress,
        devices,
        collect_items,
    ))
}
