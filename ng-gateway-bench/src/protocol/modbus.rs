use crate::{
    ingress::ReadBenchmarkIngress,
    protocol::{ChannelRuntime, PointsByDevice},
};
use ng_driver_modbus::{
    connector::ModbusConnector,
    types::{
        Endianness, ModbusChannel, ModbusChannelConfig, ModbusConnection, ModbusDevice,
        ModbusFunctionCode, ModbusPoint,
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
    southward::{
        concurrency::CollectorConcurrencyProfile,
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

/// Arguments for `build_modbus_channel_runtime`.
///
/// # Design
/// This struct exists to keep the benchmark harness readable and to satisfy
/// `clippy::too_many_arguments` when clippy is run with `-D warnings`.
#[derive(Debug, Clone)]
pub struct ModbusChannelRuntimeArgs {
    /// Channel index in the benchmark scenario (0-based).
    pub channel_idx: usize,
    /// Device count per channel.
    pub devices_per_channel: usize,
    /// Point count per device.
    pub points_per_device: usize,
    /// Collection period in milliseconds.
    pub period_ms: u32,
    /// Modbus TCP host.
    pub host: String,
    /// Modbus TCP port.
    pub port: u16,
    /// Base slave id (unit id).
    ///
    /// This is the start of the slave id range. For typical simulators you may set:
    /// - base = 1
    /// - max  = 10
    pub slave_id_base: u8,
    /// Maximum slave id (unit id).
    ///
    /// Devices will be assigned a slave id in `[slave_id_base, slave_id_max]` in a round-robin
    /// fashion using a global device index across channels.
    pub slave_id_max: u8,
    /// Base register address.
    pub address_base: u16,
    /// Address step per point (register units).
    pub address_step: u16,
    /// TCP pool size per channel.
    pub tcp_pool_size: u16,
}

/// Create a Modbus channel runtime for benchmarks.
///
/// # Assumptions
/// - `points_per_device` points are mapped to Modbus holding registers.
/// - Float32 points use `quantity = 2` registers.
/// - Address pattern is `base + i * address_step`.
pub async fn build_modbus_channel_runtime(
    args: ModbusChannelRuntimeArgs,
) -> DriverResult<ChannelRuntime> {
    let runtime_channel: Arc<ModbusChannel> = Arc::new(ModbusChannel {
        id: (1000 + args.channel_idx) as i32,
        name: format!("bench-modbus-ch-{}", args.channel_idx),
        driver_id: 0,
        collection_type: CollectionType::Collection,
        report_type: ReportType::Always,
        period: Some(args.period_ms),
        status: Status::Enabled,
        connection_policy: ConnectionPolicy::default(),
        config: ModbusChannelConfig {
            connection: ModbusConnection::Tcp {
                host: args.host,
                port: args.port,
            },
            byte_order: Endianness::BigEndian,
            word_order: Endianness::BigEndian,
            max_batch_registers: 120,
            max_gap_registers: 1,
            max_batch_bits: 2000,
            max_gap_bits: 500,
            max_planning_inputs: 4096,
            max_planning_references: 65536,
            max_collection_bytes: 16 * 1024 * 1024,
            max_pending_operations: 32,
            max_pending_bytes: 32 * 1024 * 1024,
        },
    });

    let ingress = Arc::new(ReadBenchmarkIngress::new());
    let observer = ingress.observer();

    let mut devices: Vec<Arc<dyn RuntimeDevice>> = Vec::with_capacity(args.devices_per_channel);
    let mut points_by_device: HashMap<i32, Vec<Arc<dyn RuntimePoint>>> =
        HashMap::with_capacity(args.devices_per_channel);

    // Build devices and points.
    for dev_idx in 0..args.devices_per_channel {
        // Assign slave id per device (global across channels).
        let slave_id = assign_modbus_slave_id(
            args.channel_idx,
            args.devices_per_channel,
            dev_idx,
            args.slave_id_base,
            args.slave_id_max,
        );

        // Keep ids within i32 range even for high scenario fan-out.
        let dev_id = (1_000_000i32)
            .saturating_add((args.channel_idx as i32).saturating_mul(10_000))
            .saturating_add(dev_idx as i32);
        let dev = Arc::new(ModbusDevice {
            id: dev_id,
            channel_id: runtime_channel.id,
            device_name: format!("bench-modbus-dev-{}-{}", args.channel_idx, dev_idx),
            device_type: "bench-modbus".to_string(),
            status: Status::Enabled,
            slave_id,
        }) as Arc<dyn RuntimeDevice>;

        let mut pts: Vec<Arc<dyn RuntimePoint>> = Vec::with_capacity(args.points_per_device);
        for i in 0..args.points_per_device {
            let addr = args
                .address_base
                .saturating_add((i as u16).saturating_mul(args.address_step));
            let point = ModbusPoint {
                id: (2_000_000i32)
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
                function_code: ModbusFunctionCode::ReadHoldingRegisters,
                address: addr,
                // Float32 consumes 2 registers.
                quantity: 2,
            };
            pts.push(Arc::new(point) as Arc<dyn RuntimePoint>);
        }

        points_by_device.insert(dev_id, pts);
        devices.push(dev);
    }

    // Convert points_by_device into driver expected shape.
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
        PreparedShared::<SupervisedDriver<ModbusConnector>>::try_new(&ctx.allocation_budget)
            .map_err(|error| {
                DriverError::ExecutionError(format!(
                    "benchmark driver output admission refused: {error}"
                ))
            })?;
    let supervisor_ingress = Arc::clone(&ctx.ingress);
    let connector = <ModbusConnector as Connector>::new(ctx).await?;
    let (loop_, _state_rx) = SupervisorLoop::new_with_span(
        connector,
        SupervisorParams::default(),
        observer,
        Span::current(),
        Some(supervisor_ingress),
    );
    let driver: SupervisedDriver<ModbusConnector> = SupervisedDriver::new_with_concurrency_profile(
        loop_,
        CollectorConcurrencyProfile::concurrent(args.tcp_pool_size as usize),
    );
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

/// Assign a Modbus slave id for a device in a benchmark topology.
///
/// # Behavior
/// - Builds a global device index across channels: `channel_idx * devices_per_channel + dev_idx`.
/// - Maps that index into a configured slave id range: `[base, max]` (inclusive).
/// - Clamps the final value to `[1, 247]` (driver validation range).
fn assign_modbus_slave_id(
    channel_idx: usize,
    devices_per_channel: usize,
    dev_idx: usize,
    base: u8,
    max: u8,
) -> u8 {
    let base_u16 = u16::from(base).clamp(1, 247);
    let max_u16 = u16::from(max).clamp(1, 247);
    let max_u16 = max_u16.max(base_u16);

    let range = max_u16 - base_u16 + 1;
    let global_index_1based: u16 = (channel_idx as u16)
        .saturating_mul(devices_per_channel as u16)
        .saturating_add(dev_idx as u16)
        .saturating_add(1);

    let offset = (global_index_1based - 1) % range;
    let slave_id = base_u16 + offset;
    slave_id as u8
}
