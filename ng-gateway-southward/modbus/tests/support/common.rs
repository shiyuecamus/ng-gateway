use ng_driver_modbus::types::{
    Endianness, ModbusChannel, ModbusChannelConfig, ModbusConnection, ModbusDevice,
    ModbusFunctionCode, ModbusPoint,
};
use ng_gateway_models::{
    generation::{ConfigEpoch, SessionEpoch},
    value::data_type::DataType,
};
use ng_gateway_sdk::{
    admission::ByteBudget,
    ingress::{
        IngressError, IngressGeneration, IngressReceipt, IngressWork, PointPatch, SampleIngress,
        TimedIngressReceipt,
    },
    installation::InstallationRoot,
    northward::NorthwardData,
    revocation,
    southward::{
        model::{ConnectionPolicy, SouthwardInitContext},
        transport::{ethernet::EthernetCaptureRegistry, noop::NoopSouthwardTransportMeter},
        types::{AccessMode, CollectionType, DataPointType, ReportType, Status},
        RuntimeChannel, RuntimeDevice, RuntimePoint,
    },
    supervision::observer::NoopObserverFactory,
    transform::Transform,
};
use std::{
    collections::HashMap,
    env,
    sync::{Arc, Once},
    time::Instant,
};
use tracing::Level;

/// Simple no-op northward ingress used only for testing.
#[derive(Debug)]
pub struct TestIngress;

impl SampleIngress for TestIngress {
    fn retire_generation(&self, _: IngressGeneration) -> Result<(), IngressError> {
        // This observation-only fixture has no authoritative withdrawal owner.
        Err(IngressError::RetirementUnconfirmed)
    }

    fn generation(&self) -> Result<IngressGeneration, IngressError> {
        Ok(IngressGeneration {
            config_epoch: ConfigEpoch::initial(),
            session_epoch: SessionEpoch::initial(),
        })
    }
    fn accept(
        &self,
        _: IngressGeneration,
        data: &[NorthwardData],
    ) -> Result<IngressReceipt, IngressError> {
        // In a real test, you might want to send this to a channel to verify assertions.
        // For now, we just log it.
        for datum in data {
            match datum {
                NorthwardData::Telemetry(t) => {
                    tracing::info!(target: "modbus::test", "Published Telemetry: {:?}", t.values);
                }
                NorthwardData::Attributes(a) => {
                    tracing::info!(target: "modbus::test", "Published Attributes (Client): {:?}", a.client_attributes);
                    tracing::info!(target: "modbus::test", "Published Attributes (Shared): {:?}", a.shared_attributes);
                    tracing::info!(target: "modbus::test", "Published Attributes (Server): {:?}", a.server_attributes);
                }
                _ => {}
            }
        }
        Ok(IngressReceipt {
            accepted_samples: 0,
            changed_samples: 0,
        })
    }
    fn accept_before(
        &self,
        _: IngressGeneration,
        _: &[NorthwardData],
        _: Instant,
    ) -> Result<TimedIngressReceipt, IngressError> {
        Err(IngressError::UnsupportedEnvelope)
    }
    fn accept_with_work(
        &self,
        generation: IngressGeneration,
        data: &[NorthwardData],
        deadline: Option<Instant>,
        _work: &mut IngressWork,
    ) -> Result<TimedIngressReceipt, IngressError> {
        // This observation double has no authoritative Core preparation workspace.
        match deadline {
            Some(deadline) => self.accept_before(generation, data, deadline),
            None => self
                .accept(generation, data)
                .map(|receipt| TimedIngressReceipt {
                    receipt,
                    admitted_no_later_than: Instant::now(),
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

static INIT_TRACING: Once = Once::new();

pub fn init_tracing() {
    INIT_TRACING.call_once(|| {
        let _ = tracing_subscriber::fmt()
            .with_max_level(Level::DEBUG)
            .with_target(false)
            .without_time()
            .try_init();
    });
}

pub struct TestPointConfig {
    pub name: String,
    pub address: u16,
    pub quantity: u16,
    pub function_code: ModbusFunctionCode,
    pub data_type: DataType,
    pub access_mode: AccessMode,
}

/// Build a Modbus TCP channel, device and points for integration testing.
pub fn build_modbus_tcp_topology(
    host: &str,
    port: u16,
    slave_id: u8,
    point_configs: Vec<TestPointConfig>,
) -> (ModbusChannel, ModbusDevice, Vec<ModbusPoint>) {
    let connection_policy = ConnectionPolicy {
        read_timeout_ms: 2000,
        write_timeout_ms: 2000,
        ..Default::default()
    };

    let channel_config = ModbusChannelConfig {
        connection: ModbusConnection::Tcp {
            host: host.to_string(),
            port,
        },
        byte_order: Endianness::BigEndian, // Standard Modbus is Big Endian
        word_order: Endianness::BigEndian,
        // Use the new split batching semantics (registers vs bits).
        max_batch_registers: 120,
        max_gap_registers: 1,
        max_batch_bits: 512,
        max_gap_bits: 16,
        max_planning_inputs: 4096,
        max_planning_references: 65536,
        max_collection_bytes: 16 * 1024 * 1024,
        max_pending_operations: 32,
        max_pending_bytes: 32 * 1024 * 1024,
    };

    let channel = ModbusChannel {
        id: 1,
        name: "test-modbus-tcp".to_string(),
        driver_id: 1,
        collection_type: CollectionType::Collection,
        report_type: ReportType::Change,
        period: Some(1000),
        status: Status::Enabled,
        connection_policy,
        config: channel_config,
    };

    let device = ModbusDevice {
        id: 1,
        channel_id: channel.id,
        device_name: "test-device".to_string(),
        device_type: "modbus-tcp-slave".to_string(),
        status: Status::Enabled,
        slave_id,
    };

    let points: Vec<ModbusPoint> = point_configs
        .into_iter()
        .enumerate()
        .map(|(idx, cfg)| ModbusPoint {
            id: (idx + 1) as i32,
            device_id: device.id,
            name: cfg.name.clone(),
            key: cfg.name,
            r#type: DataPointType::Telemetry,
            data_type: cfg.data_type,
            access_mode: cfg.access_mode,
            unit: None,
            min_value: None,
            max_value: None,
            transform: Transform::default(),
            function_code: cfg.function_code,
            address: cfg.address,
            quantity: cfg.quantity,
        })
        .collect();

    (channel, device, points)
}

pub type InitContextBundle = (
    SouthwardInitContext,
    Arc<dyn RuntimeDevice>,
    Arc<[Arc<dyn RuntimePoint>]>,
);

pub fn build_init_context(
    channel: ModbusChannel,
    device: ModbusDevice,
    points: Vec<ModbusPoint>,
) -> InitContextBundle {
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

    let ctx = {
        let allocation_budget = {
            let root = ByteBudget::control_bytes().expect("test root layout");
            ByteBudget::try_new(
                root.checked_add(256 * 1024 * 1024)
                    .expect("test quota total"),
            )
            .expect("test budget admission")
        };
        SouthwardInitContext {
            installation_root: InstallationRoot::new(
                &env::current_dir().expect("test launch directory"),
                &allocation_budget,
            )
            .expect("admitted test installation root"),
            model_budget: allocation_budget.clone(),
            allocation_budget,
            pending_ingress: {
                let root = ByteBudget::control_bytes().expect("test root layout");
                ByteBudget::try_new(
                    root.checked_add(64 * 1024 * 1024)
                        .expect("test quota total"),
                )
                .expect("test budget admission")
            },
            prepared: None,
            revocations: Arc::new(revocation::Unavailable),
            ethernet_captures: EthernetCaptureRegistry::new(16, 64 * 1024 * 1024)
                .expect("valid test Ethernet interface registry"),
            devices: vec![Arc::clone(&device_arc)],
            points_by_device,
            runtime_channel,
            ingress: Arc::new(TestIngress),
            channel_id,
            transport_meter: Arc::new(NoopSouthwardTransportMeter),
            observer_factory: Arc::new(NoopObserverFactory),
        }
    };

    (ctx, device_arc, runtime_points)
}
