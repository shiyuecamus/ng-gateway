use ng_driver_cjt188::types::{
    Cjt188Channel, Cjt188ChannelConfig, Cjt188Connection, Cjt188Device, Cjt188Point, Cjt188Profile,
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
use ng_proto_cjt188::identity::MeterType;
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

/// Build a minimal CJ/T 188 channel, device and points for integration testing.
pub fn build_profile_topology(
    profile: Cjt188Profile,
    host: &str,
    port: u16,
    device_address: &str,
    point_dis: &[&str],
) -> (Cjt188Channel, Cjt188Device, Vec<Cjt188Point>) {
    let connection_policy = ConnectionPolicy::default();

    let channel_config = Cjt188ChannelConfig {
        profile,
        connection: Cjt188Connection::Tcp {
            host: host.to_string(),
            port,
        },
        wakeup_preamble: vec![0xFE, 0xFE, 0xFE, 0xFE],
        idle_ms: 30,
        max_pending_requests: 32,
        max_noise_bytes: 1024,
        source_utc_offset_minutes: None,
    };

    let channel = Cjt188Channel {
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

    let device = Cjt188Device {
        id: 1,
        channel_id: channel.id,
        device_name: "test-meter".to_string(),
        device_type: "cjt188-simulator".to_string(),
        status: Status::Enabled,
        meter_type: MeterType::COLD_WATER,
        address: device_address.parse().expect("valid meter address"),
    };

    let points: Vec<Cjt188Point> = point_dis
        .iter()
        .enumerate()
        .map(|(idx, di_str)| {
            let di_val = u16::from_str_radix(di_str, 16).unwrap_or_else(|_| {
                panic!("invalid DI in test topology, expected hex chars: {di_str}");
            });

            Cjt188Point {
                id: (idx + 1) as i32,
                device_id: device.id,
                name: format!("point_{idx}"),
                key: format!("point_{idx}"),
                r#type: DataPointType::Telemetry,
                data_type: DataType::Float64,
                access_mode: AccessMode::Read,
                unit: Some("m3".to_string()),
                min_value: None,
                max_value: None,
                transform: Transform::default(),
                di: di_val,
                field_key: "current_flow".to_string(), // Default field key for testing
            }
        })
        .collect();

    (channel, device, points)
}

/// Return bundle for `build_init_context`.
///
/// Clippy considers deeply nested tuples of trait objects in signatures as
/// overly complex; we keep the structure but factor it into a type alias.
pub type InitContextBundle = (
    SouthwardInitContext,
    Arc<dyn RuntimeDevice>,
    Arc<[Arc<dyn RuntimePoint>]>,
);

pub fn build_init_context(
    channel: Cjt188Channel,
    device: Cjt188Device,
    points: Vec<Cjt188Point>,
) -> InitContextBundle {
    let channel_id = channel.id;
    let device_id = device.id;

    // Move owned test models into trait objects; avoid cloning the entire models.
    let runtime_channel: Arc<dyn RuntimeChannel> = Arc::new(channel);
    let device_arc: Arc<dyn RuntimeDevice> = Arc::new(device);
    let runtime_points_vec: Vec<Arc<dyn RuntimePoint>> = points
        .into_iter()
        .map(|p| Arc::new(p) as Arc<dyn RuntimePoint>)
        .collect();
    // `Arc<[T]>` is used by call sites for convenient slice sharing; we keep the Vec for the
    // context map and create the slice by cloning only the Arcs (cheap refcount bumps).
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
