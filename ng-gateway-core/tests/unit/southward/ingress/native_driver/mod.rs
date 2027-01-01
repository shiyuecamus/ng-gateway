//! The host installs the original channel services into a separately compiled Modbus image.

use super::{topology_input, ChannelSampleIngress, Fixture};
use crate::{
    collector::NGCollector,
    native_operation::ComponentBackend,
    revocation::Revocations,
    southward::{
        bus::SouthwardDataBus, loader::SouthwardLoader, observer::ChannelBoundTransportMeter,
        NGSouthwardManager,
    },
};
use dashmap::DashMap;
use ng_gateway_common::{log::control::LogControlRuntime, metrics::NGMetricsHub};
use ng_gateway_domain::{
    domain::{
        driver::DriverArtifactIdentity,
        native_artifact::{NativeImageError, NativeImageLimits, PluginKind},
        revocation::RevocationLimits,
    },
    enums::common::SourceType,
    lifecycle::installation::RuntimePaths,
    settings::{Collector, LoggingControl, Southward},
};
use ng_gateway_models::{
    collection::{CollectionPlanCacheKey, SessionCapabilities},
    control::{
        binding::{ControlFootprint, PhysicalAuthorityId},
        method::ActionTarget,
    },
    generation::SessionGeneration,
    sample::Freshness,
    value::{data_type::DataType, NGValue},
};
use ng_gateway_native::{
    budget::HostBudgetProvider,
    ethernet_capture::EthernetCaptureProvider,
    factory::{DriverConfiguration, FactoryError, NativeFactory},
    observer::ObserverProvider,
    operation::{
        collection_plan::NativeCollectionPlan, LifecycleAction, NativeObject, NativeOperation,
    },
    plugin_identity::resident::{ExpectedImage, NativeImageRegistry},
    revocation::RevocationProvider,
    sample_batch::SampleBatchProvider,
    sample_generation::SampleGenerationProvider,
    southward_control::{ControlAuthority, ControlInvocation, ControlRequest},
    southward_instance::{SouthwardDeviceObjects, SouthwardServices, SouthwardTopology},
    transport_meter::TransportMeterProvider,
};
use ng_gateway_repository::installation::SqliteRepository;
use ng_gateway_runtime::{
    admission::{ByteBudget, ByteLease, DataLease},
    allocation::{Buffer, Shared},
    execution::ProcessMemory,
};
use ng_gateway_sdk::{
    collection::plan::{CollectionPlan, CollectionPointSpec},
    engineering,
    ffi::abi::{
        NgOperationKey, NG_OBJECT_SOUTHWARD_INSTANCE, NG_STATUS_CANCELLED, NG_STATUS_CONFIGURATION,
        NG_STATUS_EXPIRED, NG_STATUS_INVALID_BUFFER, NG_STATUS_OK, NG_STATUS_RESOURCE_RETIRED,
        NG_STATUS_SAMPLE_UNAVAILABLE,
    },
    ingress::{IngressError, SampleIngress},
    revocation,
    southward::{
        model::{ActionModel, ChannelModel, ConnectionPolicy, DeviceModel, Parameter, PointModel},
        types::{AccessMode, CollectionType, DataPointType, ReportType, Status},
        CollectionGroupKey,
    },
    transform::Transform,
};
use ng_gateway_test_support::{native_logging, sqlite::InstalledSqlite};
use sea_orm::DatabaseConnection;
use serde_json::json;
use std::{
    env,
    error::Error as StdError,
    fs,
    io::{Error as IoError, Result as StdResult},
    path::PathBuf,
    sync::Arc,
    time::{Duration, Instant},
};
use tempfile::TempDir;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    runtime::Handle,
    task,
    time::{self, timeout, Instant as TimeInstant},
};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

#[path = "../native_control_execution.rs"]
mod control_execution;

#[path = "../native_material.rs"]
pub(crate) mod native_material;

mod projection;

fn operation(id: u64) -> NgOperationKey {
    NgOperationKey { id, generation: 1 }
}

struct InstalledSouthward {
    services: Shared<SouthwardServices>,
    authority: Arc<Revocations>,
    database: SqliteRepository,
    db: DatabaseConnection,
    _directory: TempDir,
}

async fn installed(fixture: &Fixture) -> Result<InstalledSouthward, Box<dyn StdError>> {
    let original = &fixture.manager.allocation_budget;
    let directory = tempfile::tempdir()?;
    let sqlite = directory.path().join("native-southward-revocations.sqlite");
    let (database, db) = InstalledSqlite::open_at_with_pool(&sqlite).await?;
    let authority = Revocations::new(
        database.revocation_store(),
        RevocationLimits::default(),
        Handle::current(),
    )
    .await?;
    let pending = &fixture.manager.runtime.pending_ingress;
    let meter = fixture
        .manager
        .metrics_hub
        .register_southward_channel_metrics(1, Arc::from("test"))?;
    let services = SouthwardServices {
        pending_ingress: HostBudgetProvider::new(pending.host())?,
        revocations: RevocationProvider::new(
            original,
            Handle::current(),
            Arc::<Revocations>::clone(&authority),
        )?,
        ethernet: EthernetCaptureProvider::new(
            original,
            Arc::clone(&fixture.manager.runtime.ethernet_captures),
        )?,
        generations: SampleGenerationProvider::new(
            original,
            Arc::<ChannelSampleIngress>::clone(&fixture.ingress),
        )?,
        samples: SampleBatchProvider::new(
            original,
            pending.clone(),
            Arc::<ChannelSampleIngress>::clone(&fixture.ingress),
        )?,
        transport: TransportMeterProvider::new(
            original,
            Arc::new(ChannelBoundTransportMeter::new(meter)),
        )?,
        observer: ObserverProvider::new(original, Arc::clone(&fixture.observer))?,
    };
    let services = Shared::try_new(original, || services)?;
    Ok(InstalledSouthward {
        services,
        authority,
        database,
        db,
        _directory: directory,
    })
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires the exact candidate's independently built Modbus image"]
async fn actual_modbus_lifecycle_joins_independent_tcp_peer() -> Result<(), Box<dyn StdError>> {
    let fixture = Fixture::new(DataType::UInt16, Southward::default())?;
    let path = PathBuf::from(
        env::var_os("NG_TEST_MODBUS_IMAGE").ok_or("missing the actual Modbus image")?,
    );
    let size = path.metadata()?.len();
    let original = &fixture.manager.allocation_budget;
    let images = NativeImageRegistry::process(
        NativeImageLimits {
            max_images: 1,
            max_total_bytes: size,
            max_image_bytes: size,
            max_concurrent_loads: 1,
        },
        &ProcessMemory::from(original.clone()),
        Default::default(),
        &RuntimePaths::capture(".").expect("absolute test installation root"),
    )?;
    let image = images.with_image(&path, None, Ok).await?;
    let expected = ExpectedImage::try_from((image.checksum(), i64::try_from(size)?))?;
    let original_for_factory = original.clone();
    let owner = Arc::clone(&images);
    let (factory, provider) = images
        .with_image(&path, Some(expected), move |image| {
            let provider = HostBudgetProvider::new(&original_for_factory)
                .map_err(|error| NativeImageError::Resource(error.kind()))?;
            let mut factory = None;
            owner.initialize(
                &image,
                PluginKind::Southward,
                SourceType::BuiltIn,
                1,
                |grant, _| {
                    let callbacks = grant.log_callbacks()?;
                    // SAFETY: This fixture retains the original verified image and a static sink.
                    unsafe { native_logging::install_counting_sink(callbacks.set_log_sink) }
                        .map_err(|status| {
                            NativeImageError::Initialization(format!(
                                "test log sink rejected by original image: {status}"
                            ))
                        })?;
                    factory = Some(
                        NativeFactory::create(grant, &provider, false)
                            .map_err(|error| NativeImageError::Initialization(error.to_string()))?,
                    );
                    Ok(())
                },
            )?;
            let factory = factory.ok_or_else(|| {
                NativeImageError::Owner("fixture reused an already issued factory".into())
            })?;
            Ok((factory, provider))
        })
        .await?;

    let listener = TcpListener::bind(("127.0.0.1", 0)).await?;
    let channel_model = ChannelModel {
        id: 1,
        driver_id: 1,
        name: "native-modbus".into(),
        collection_type: CollectionType::Collection,
        period: Some(100),
        report_type: ReportType::Change,
        status: Status::Enabled,
        connection_policy: ConnectionPolicy::default(),
        driver_config: json!({
            "connection": {"kind": "tcp", "host": "127.0.0.1", "port": listener.local_addr()?.port()},
            "byteOrder": 0, "wordOrder": 0,
        }),
    };
    let device_model = DeviceModel {
        id: 10,
        channel_id: 1,
        device_name: "device".into(),
        device_type: "fixture".into(),
        status: Status::Enabled,
        driver_config: Some(json!({"slaveId": 1})),
    };
    let point_model = PointModel {
        id: 7,
        device_id: 10,
        name: "point".into(),
        key: "point-7".into(),
        r#type: DataPointType::Telemetry,
        data_type: DataType::UInt16,
        access_mode: AccessMode::Read,
        unit: None,
        min_value: None,
        max_value: None,
        transform: Transform::default(),
        driver_config: json!({"functionCode": 3, "address": 125, "quantity": 1}),
    };
    let mut converted = Vec::new();
    for model in [
        DriverConfiguration::Channel(&channel_model),
        DriverConfiguration::Device(&device_model),
        DriverConfiguration::Point(&point_model),
    ]
    .into_iter()
    {
        let outcome = factory.convert_driver_model(model)?;
        assert_eq!(outcome.status, NG_STATUS_OK, "{outcome:?}");
        converted.push(outcome.object.ok_or("missing actual converted model")?);
    }
    let [channel, device, point] = converted.try_into().map_err(|_| "missing model trio")?;
    let topology = |device| -> StdResult<SouthwardTopology> {
        let points = Buffer::try_new(original, 1, |_| point.clone())?;
        let mut devices = Buffer::try_with_capacity(original, 1)?;
        devices.try_push_with(|| SouthwardDeviceObjects { device, points })?;
        Ok(SouthwardTopology {
            channel: channel.clone(),
            devices,
        })
    };

    let InstalledSouthward {
        services,
        authority,
        database,
        _directory,
        ..
    } = installed(&fixture).await?;
    assert!(matches!(
        factory.create_southward_instance(
            operation(4),
            topology(point.clone())?,
            services.clone(),
            None
        ),
        Err(FactoryError::Status(NG_STATUS_INVALID_BUFFER))
    ));
    let creation = factory.create_southward_instance(
        operation(5),
        topology(device.clone())?,
        services.clone(),
        None,
    )?;
    let outcome = timeout(Duration::from_secs(8), creation.outcome()).await?;
    assert_eq!(outcome.status, NG_STATUS_OK, "{outcome:?}");
    let instance = outcome
        .object
        .ok_or("missing actual unstarted Modbus driver")?;
    assert_eq!(instance.kind(), NG_OBJECT_SOUTHWARD_INSTANCE);
    let foreign_model = DeviceModel {
        id: 11,
        channel_id: 2,
        ..device_model
    };
    let foreign = factory.convert_driver_model(DriverConfiguration::Device(&foreign_model))?;
    assert_eq!(foreign.status, NG_STATUS_OK, "{foreign:?}");
    let foreign = foreign.object.ok_or("missing other-channel device")?;
    let writable_model = PointModel {
        id: 16,
        access_mode: AccessMode::ReadWrite,
        ..point_model
    };
    let action_model = ActionModel {
        target: ActionTarget::Parameters,
        id: 17,
        device_id: 10,
        name: "write-registers".into(),
        command: "write-registers".into(),
        inputs: [("primary", 125), ("secondary", 127)]
            .into_iter()
            .map(|(key, address)| Parameter {
                name: key.into(),
                key: key.into(),
                data_type: DataType::UInt16,
                required: true,
                default_value: None,
                max_value: None,
                min_value: None,
                transform: Transform::default(),
                driver_config: json!({"functionCode": 6, "address": address, "quantity": 1}),
            })
            .collect(),
    };
    let write_result = factory.convert_driver_model(DriverConfiguration::Point(&writable_model))?;
    assert_eq!(write_result.status, NG_STATUS_OK, "{write_result:?}");
    let writable = write_result.object.ok_or("missing writable native point")?;
    let action_result = factory.convert_driver_model(DriverConfiguration::Action(&action_model))?;
    assert_eq!(action_result.status, NG_STATUS_OK, "{action_result:?}");
    let action = action_result.object.ok_or("missing native action")?;
    let collection = topology(device.clone())?;
    drop(creation);
    drop(channel);
    factory.retire()?;
    assert!(!provider.drained());
    assert!(!services.pending_ingress.drained());
    let (profile, group) = instance.southward_collection_schedule(1, None)?;
    assert_eq!(profile.get(), 8);
    assert!(group.is_none());
    let (profile, group) = instance.southward_collection_schedule(1, Some(&device))?;
    assert_eq!(profile.get(), 8);
    assert!(group.is_none());
    assert!(matches!(
        instance.southward_collection_schedule(2, Some(&device)),
        Err(FactoryError::Status(NG_STATUS_RESOURCE_RETIRED))
    ));
    for invalid in [&point, &foreign] {
        assert!(matches!(
            instance.southward_collection_schedule(1, Some(invalid)),
            Err(FactoryError::Status(NG_STATUS_INVALID_BUFFER))
        ));
    }
    drop(foreign);
    assert!(timeout(Duration::from_millis(100), listener.accept())
        .await
        .is_err());
    // SAFETY: The fixture retains the installed driver through its successful joined stop.
    let stale = unsafe {
        NativeOperation::southward_lifecycle(
            instance.clone(),
            NgOperationKey {
                id: 6,
                generation: 2,
            },
            LifecycleAction::Start,
        )
    };
    assert!(matches!(
        stale,
        Err(FactoryError::Status(NG_STATUS_RESOURCE_RETIRED))
    ));
    // SAFETY: This fixture keeps the same original driver through completion and joined stop.
    let start = unsafe {
        NativeOperation::southward_lifecycle(instance.clone(), operation(7), LifecycleAction::Start)
    }?;
    let started = timeout(Duration::from_secs(8), start.outcome()).await?;
    drop(start);
    let observed: Result<TcpStream, Box<dyn StdError>> = async {
        if started.status != NG_STATUS_OK {
            return Err(format!("actual Modbus start failed: {started:?}").into());
        }
        let (mut peer, _) = timeout(Duration::from_secs(8), listener.accept()).await??;
        timeout(Duration::from_secs(8), async {
            while !fixture
                .manager
                .get_channel(1)
                .is_some_and(|channel| channel.state.phase.is_connected())
            {
                time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await?;
        let (profile, group) = instance.southward_collection_schedule(1, Some(&device))?;
        assert_eq!(profile.get(), 8);
        assert!(group == Some(CollectionGroupKey::from_u64(0x4D4F_4442, 1)));
        verify_control_binding(&instance, &device, [&point, &writable, &action], &mut peer).await?;
        control_execution::verify(
            &fixture,
            &instance,
            &device,
            [&writable, &action],
            (&writable_model, &action_model),
            &image,
            &mut peer,
        )
        .await?;
        verify_collection(&fixture, &instance, &collection.devices, &mut peer).await?;
        Ok(peer)
    }
    .await;
    // SAFETY: The original channel is still installed and owns this driver.
    let stop = unsafe {
        NativeOperation::southward_lifecycle(instance.clone(), operation(8), LifecycleAction::Stop)
    }?;
    let stopped = timeout(Duration::from_secs(8), stop.outcome()).await?;
    assert_eq!(stopped.status, NG_STATUS_OK, "{stopped:?}");
    drop(stop);
    let mut peer = observed?;
    assert_eq!(
        timeout(Duration::from_secs(3), peer.read(&mut [0_u8; 1])).await??,
        0
    );
    // SAFETY: The original driver owner remains retained for repeated stop confirmation.
    let repeat = unsafe {
        NativeOperation::southward_lifecycle(instance.clone(), operation(9), LifecycleAction::Stop)
    }?;
    let repeated = timeout(Duration::from_secs(2), repeat.outcome()).await?;
    assert_eq!(repeated.status, NG_STATUS_OK, "{repeated:?}");
    drop(repeat);
    let (profile, group) = instance.southward_collection_schedule(1, Some(&device))?;
    assert_eq!(profile.get(), 8);
    assert!(group.is_none());
    drop(collection);
    drop(device);
    drop(point);
    drop(writable);
    drop(action);
    drop(instance);
    let deadline = Instant::now() + Duration::from_secs(3);
    images.retire_log_producers(deadline.into()).await?;
    time::timeout_at(deadline.into(), async {
        while !provider.drained() || !services.pending_ingress.drained() {
            task::yield_now().await;
        }
    })
    .await?;
    drop(services);
    authority.shutdown().await?;
    database.close().await?;
    println!("OBSERVED_NATIVE_SOUTHWARD_LIFECYCLE\t{}\tunstarted-socket\tstale-generation-refused\tconnected-through-original-observer\ttcp-eof-after-stop\trepeated-stop\toriginal-credit-drained", image.checksum());
    println!("OBSERVED_NATIVE_SOUTHWARD_SCHEDULE\t{}\tmax-concurrency-8\tconnected-slave-1\tabsent-before-start-and-after-stop\twrong-role-channel-and-generation-refused", image.checksum());
    println!("OBSERVED_NATIVE_SOUTHWARD_COLLECTION\t{}\tunit-1-function-3-address-125\taccepted-u16-23235\tstale-result-rejected\tcancelled-after-wire\toriginal-output-credit-returned", image.checksum());
    println!("OBSERVED_NATIVE_SOUTHWARD_CONTROL_BINDING\t{}\tsingle-range-125-126\tordered-action-ranges-125-126-and-127-128\twrong-generation-read-only-wire-type-order-and-count-refused\tno-tcp-write\toriginal-control-credit-returned", image.checksum());
    Ok(())
}

async fn verify_control_binding(
    driver: &NativeObject,
    device: &NativeObject,
    [read_only, writable, action]: [&NativeObject; 3],
    peer: &mut TcpStream,
) -> Result<(), Box<dyn StdError>> {
    // Observe the caller's receiving credits without the live transport's concurrent charges.
    let budget = ByteBudget::try_new(64 * 1024)?;
    let receiving = DataLease::from(ByteLease::new(budget.clone()));
    let authority = ControlAuthority {
        id: PhysicalAuthorityId::try_from(Uuid::from_u128(
            0x4e47_434f_4e54_524f_4c50_524f_4245_0001,
        ))?,
        max_footprints: 2,
        max_binding_bytes: 16 * 1024,
    };
    let point = |generation, point, value| ControlRequest {
        generation,
        device,
        invocation: ControlInvocation::Point { point, value },
    };
    let native_value = NGValue::UInt16(0xD00D);
    let wrong_type = NGValue::UInt32(0xD00D);
    let before = budget.used_bytes();
    let result = driver.resolve_control_binding(
        &point(1, writable, &native_value),
        authority,
        &receiving,
    )?;
    let claim = |start| ControlFootprint::Range {
        space: "modbus:unit:1:holding-registers".into(),
        start,
        end_exclusive: start + 1,
    };
    assert_eq!(result.authority_id, authority.id);
    assert_eq!(result.footprints, [claim(125)]);
    assert!(!result.requires_release && !result.requires_termination);
    assert!(result.retained().is_admitted_by(&budget));
    assert!(result.retained().bytes() > 0);
    assert_eq!(budget.used_bytes(), before + result.retained().bytes());
    drop(result);
    assert_eq!(budget.used_bytes(), before);

    assert!(matches!(
        driver.resolve_control_binding(&point(2, writable, &native_value), authority, &receiving),
        Err(FactoryError::Status(NG_STATUS_RESOURCE_RETIRED))
    ));
    let rejection =
        driver.resolve_control_binding(&point(1, read_only, &native_value), authority, &receiving);
    let Err(FactoryError::BindingDiagnostic(message)) = rejection else {
        return Err(format!("Read-only point did not retain its diagnostic: {rejection:?}").into());
    };
    assert_eq!(message.as_str(), "Modbus control: point is not writeable");
    assert!(message.retained().is_admitted_by(&budget));
    assert_eq!(budget.used_bytes(), before + message.retained().bytes());
    drop(message);
    assert_eq!(budget.used_bytes(), before);
    assert!(matches!(
        driver.resolve_control_binding(&point(1, writable, &wrong_type), authority, &receiving),
        Err(FactoryError::Status(NG_STATUS_CONFIGURATION))
    ));
    let action_request = |parameters| ControlRequest {
        generation: 1,
        device,
        invocation: ControlInvocation::Action { action, parameters },
    };
    let ordered = [
        ("primary", &native_value),
        ("secondary", &NGValue::UInt16(0x5AC3)),
    ];
    let reversed = [ordered[1], ordered[0]];
    let result =
        driver.resolve_control_binding(&action_request(&ordered), authority, &receiving)?;
    assert_eq!(result.footprints, [claim(125), claim(127)]);
    assert_eq!(result.authority_id, authority.id);
    assert!(!result.requires_release && !result.requires_termination);
    assert!(result.retained().is_admitted_by(&budget));
    assert_eq!(budget.used_bytes(), before + result.retained().bytes());
    drop(result);
    assert!(matches!(
        driver.resolve_control_binding(&action_request(&reversed), authority, &receiving),
        Err(FactoryError::Status(NG_STATUS_CONFIGURATION))
    ));
    assert!(matches!(
        driver.resolve_control_binding(
            &action_request(&ordered),
            ControlAuthority {
                max_footprints: 1,
                ..authority
            },
            &receiving,
        ),
        Err(FactoryError::Status(NG_STATUS_CONFIGURATION))
    ));
    assert_eq!(budget.used_bytes(), before);
    assert!(timeout(Duration::from_millis(50), peer.read(&mut [0; 1]))
        .await
        .is_err());
    Ok(())
}

async fn verify_collection(
    fixture: &Fixture,
    instance: &Shared<NativeObject>,
    devices: &[SouthwardDeviceObjects],
    peer: &mut TcpStream,
) -> Result<(), Box<dyn StdError>> {
    let pending = fixture.manager.runtime.pending_ingress.sdk();
    let point = fixture
        .manager
        .runtime
        .index
        .point_entries_by_id
        .get(&7)
        .ok_or("original Core point missing")?;
    let store = fixture.ingress.require_state_store()?;
    let version = store.load_full();
    let slot_meta = version
        .topology
        .point_by_id(7)
        .ok_or("original Core point slot missing")?;
    let spec = CollectionPointSpec {
        device_id: point.meta.device_id,
        point_id: point.meta.point_id,
        key: slot_meta.key,
        scope: slot_meta.fixed_scope(),
        point_key: point.meta.point_key.as_ref(),
        kind: point.meta.point_type,
    };
    let expected = CollectionPlan::new([spec].into_iter(), pending.clone())?;
    let wrong = CollectionPlan::new(
        [CollectionPointSpec {
            point_key: "not-the-original-key",
            ..spec
        }]
        .into_iter(),
        pending.clone(),
    )?;
    drop(point);
    let ingress_generation = fixture.ingress.generation()?;
    let capabilities = instance
        .southward_session_capabilities(1, ingress_generation)?
        .ok_or("missing negotiated Modbus capabilities")?;
    let (profile, _) = instance.southward_collection_schedule(1, None)?;
    let plan_key = CollectionPlanCacheKey {
        activation_generation: version.activation_generation,
        session_generation: SessionGeneration::from_raw(ingress_generation.session_epoch.get())
            .ok_or("invalid connected Modbus session generation")?,
        capabilities,
        concurrency_profile: u16::try_from(profile.get())?,
    };
    let stale_capabilities = SessionCapabilities::static_default();
    assert_ne!(capabilities, stale_capabilities);
    let prepare = |key, plan| {
        let invoke = || {
            NativeCollectionPlan::prepare(
                instance.clone(),
                1,
                ingress_generation,
                key,
                devices,
                plan,
            )
        };
        #[cfg(ng_measurement)]
        {
            let (result, trace) =
                ng_gateway_native::collection_observation::Preparation::observe(invoke);
            assert_eq!(trace.map(|event| event.calls), Some(1));
            result
        }
        #[cfg(not(ng_measurement))]
        invoke()
    };
    // On the actual driver a stale session and a foreign point key have
    // distinct wire statuses. Only the original binding can be executed.
    assert!(matches!(
        prepare(
            CollectionPlanCacheKey {
                capabilities: stale_capabilities,
                ..plan_key
            },
            Arc::clone(&expected),
        ),
        Err(FactoryError::Status(NG_STATUS_SAMPLE_UNAVAILABLE))
    ));
    assert!(matches!(
        prepare(plan_key, wrong),
        Err(FactoryError::Status(NG_STATUS_CONFIGURATION))
    ));
    let plan = prepare(plan_key, Arc::clone(&expected))?;
    let expiry = Duration::from_secs(6);
    let expected = fixture.ingress.bind_collection(expected)?;
    let expired = fixture.ingress.begin_collection(
        fixture.ingress.generation()?,
        Arc::clone(&expected),
        Instant::now(),
        CancellationToken::new(),
    )?;
    assert!(matches!(
        NativeOperation::collect_southward(&plan, operation(11), expired.context()),
        Err(FactoryError::Status(NG_STATUS_EXPIRED))
    ));
    drop(expired);

    let first = fixture.ingress.begin_collection(
        fixture.ingress.generation()?,
        Arc::clone(&expected),
        Instant::now() + expiry,
        CancellationToken::new(),
    )?;
    assert!(matches!(
        NativeOperation::collect_southward(
            &plan,
            NgOperationKey {
                id: 12,
                generation: 2
            },
            first.context(),
        ),
        Err(FactoryError::Status(NG_STATUS_RESOURCE_RETIRED))
    ));
    let collect = NativeOperation::collect_southward(&plan, operation(13), first.context())?;
    let transaction = read_register_request(peer).await?;
    reply_register(peer, transaction, 0x5AC3).await?;
    let observed = timeout(expiry, collect.outcome()).await?;
    assert_eq!(observed.status, NG_STATUS_OK, "{observed:?}");
    let result = observed
        .object
        .ok_or("missing retained collection result")?;
    drop(collect);
    assert!(fixture
        .manager
        .get_device_snapshot(10)
        .is_none_or(|sample| !sample.telemetry_entries().contains_key(&7)));
    let receipt = first.finish_native(&result)?;
    assert_eq!((receipt.accepted_samples, receipt.failed_points), (1, 0));
    let while_retained = pending.used_bytes();
    drop(result);
    assert!(pending.used_bytes() < while_retained);
    assert_register(fixture, Freshness::Current)?;

    let old = fixture.ingress.begin_collection(
        fixture.ingress.generation()?,
        Arc::clone(&expected),
        Instant::now() + expiry,
        CancellationToken::new(),
    )?;
    let collect = NativeOperation::collect_southward(&plan, operation(14), old.context())?;
    let second = read_register_request(peer).await?;
    assert_ne!(second, transaction);
    reply_register(peer, second, 0xBEEF).await?;
    let observed = timeout(expiry, collect.outcome()).await?;
    assert_eq!(observed.status, NG_STATUS_OK, "{observed:?}");
    let result = observed
        .object
        .ok_or("missing second retained collection result")?;
    drop(collect);

    let next = fixture.ingress.begin_collection(
        fixture.ingress.generation()?,
        expected,
        Instant::now() + expiry,
        CancellationToken::new(),
    )?;
    assert!(matches!(
        old.finish_native(&result),
        Err(IngressError::ObsoleteCollection)
    ));
    drop(result);
    assert_register(fixture, Freshness::Current)?;

    let pending = NativeOperation::collect_southward(&plan, operation(15), next.context())?;
    let third = read_register_request(peer).await?;
    assert_ne!(third, second);
    assert!(matches!(
        pending.cancel(NgOperationKey {
            id: 15,
            generation: 2
        }),
        Err(FactoryError::Status(NG_STATUS_RESOURCE_RETIRED))
    ));
    assert!(timeout(Duration::from_millis(25), pending.outcome())
        .await
        .is_err());
    pending.cancel(operation(15))?;
    let cancelled = timeout(expiry, pending.outcome()).await?;
    assert_eq!(cancelled.status, NG_STATUS_CANCELLED, "{cancelled:?}");
    assert!(cancelled.object.is_none());
    drop(pending);
    drop(next);
    assert_register(fixture, Freshness::Stale)?;
    println!("OBSERVED_MODBUS_READ_TRANSACTIONS\t{transaction}\t{second}\t{third}");
    Ok(())
}

async fn read_register_request(peer: &mut TcpStream) -> Result<u16, Box<dyn StdError>> {
    let mut packet = [0_u8; 12];
    timeout(Duration::from_secs(4), peer.read_exact(&mut packet)).await??;
    assert_eq!(&packet[2..], &[0, 0, 0, 6, 1, 3, 0, 125, 0, 1]);
    Ok(u16::from_be_bytes([packet[0], packet[1]]))
}

async fn reply_register(
    peer: &mut TcpStream,
    transaction: u16,
    register: u16,
) -> Result<(), Box<dyn StdError>> {
    let [high, low] = transaction.to_be_bytes();
    let [register_high, register_low] = register.to_be_bytes();
    peer.write_all(&[high, low, 0, 0, 0, 5, 1, 3, 2, register_high, register_low])
        .await?;
    Ok(())
}

fn assert_register(fixture: &Fixture, freshness: Freshness) -> Result<(), Box<dyn StdError>> {
    let snapshot = fixture
        .manager
        .get_device_snapshot(10)
        .ok_or("missing real host snapshot")?;
    let observation = snapshot
        .telemetry_entries()
        .remove(&7)
        .ok_or("missing actual register value")?
        .sample;
    assert_eq!(observation.value, Some(NGValue::UInt16(0x5AC3)));
    assert_eq!(observation.freshness, freshness);
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires the separately built Modbus image"]
async fn actual_core_southward_collector_owns_native_channel_and_transported_value(
) -> Result<(), Box<dyn StdError>> {
    let path = PathBuf::from(
        env::var_os("NG_TEST_MODBUS_IMAGE").ok_or("missing the actual Modbus image")?,
    );
    let size = path.metadata()?.len();
    let original = ByteBudget::try_new(256 * 1024 * 1024)?;
    let host = Handle::current();
    let images = NativeImageRegistry::process(
        NativeImageLimits {
            max_images: 1,
            max_total_bytes: size,
            max_image_bytes: size,
            max_concurrent_loads: 1,
        },
        &ProcessMemory::from(original.clone()),
        Default::default(),
        &RuntimePaths::capture(".").expect("absolute test installation root"),
    )?;
    let probe = images.probe_driver(&path, SourceType::BuiltIn).await?;
    let identity = DriverArtifactIdentity {
        checksum: probe.checksum,
        driver_type: probe.driver_type,
        version: probe.version,
        boot_contract: probe.boot_contract,
        sdk_version: probe.sdk_version,
        os_type: probe.os_type.into(),
        os_arch: probe.os_arch.into(),
        size: probe.size,
    };
    let drivers = Arc::new(DashMap::new());
    let loader = SouthwardLoader::new(
        Arc::clone(&drivers),
        images,
        host.clone(),
        LogControlRuntime::new(LoggingControl::default().into()),
    );
    assert_eq!(
        loader
            .load_driver_library(&path, 1, SourceType::BuiltIn, &identity)
            .await?
            .checksum,
        identity.checksum
    );
    let metrics = Arc::new(NGMetricsHub::new()?);
    let manager = Arc::new(NGSouthwardManager::new(
        drivers,
        Arc::clone(&metrics),
        Arc::new(Southward::default()),
        Arc::new(revocation::Unavailable),
        Arc::new(engineering::Unavailable),
        original.into(),
        host.clone(),
    )?);

    let listener = TcpListener::bind(("127.0.0.1", 0)).await?;
    let (mut channel, mut topology) = super::desired_topology(125, Status::Enabled);
    channel.name = "core-modbus".into();
    channel.collection_type = CollectionType::Collection;
    channel.period = Some(100);
    channel.driver_config = json!({
        "connection": {"kind": "tcp", "host": "127.0.0.1", "port": listener.local_addr()?.port()},
        "byteOrder": 0, "wordOrder": 0
    });
    topology[0].0.driver_config = Some(json!({"slaveId": 1}));
    topology[0].1[0].data_type = DataType::UInt16;
    topology[0].1[0].driver_config = json!({"functionCode": 3, "address": 125, "quantity": 1});
    let bus = Arc::new(SouthwardDataBus::default());
    let configuration = manager.validate_staged_topology(topology_input(&channel, &topology))?;
    let prepared = manager
        .prepare_channel_activation(configuration, 1, &bus)
        .await?;
    let validated = manager
        .validate_install_batch(vec![prepared])
        .map_err(|rejected| rejected.error)?;
    assert_eq!(
        manager
            .install_channel_activations(validated)
            .map_err(|rejected| rejected.error)?,
        [1]
    );
    assert!(manager
        .get_channel(1)
        .is_some_and(|channel| matches!(channel.driver.backend(), ComponentBackend::Native(_))));
    assert!(timeout(Duration::from_millis(40), listener.accept())
        .await
        .is_err());
    manager.start_activated_channel(1, 6000).await?;
    let (mut peer, _) = timeout(Duration::from_secs(6), listener.accept()).await??;
    let collector = NGCollector::new(
        Collector::default(),
        Arc::clone(&manager),
        metrics,
        CancellationToken::new(),
        host,
    );
    let received: Result<u16, Box<dyn StdError>> = async {
        collector.start().await?;
        let transaction =
            timeout(Duration::from_secs(5), read_register_request(&mut peer)).await??;
        reply_register(&mut peer, transaction, 0x5AC3).await?;
        let sample = timeout(Duration::from_secs(5), async {
            loop {
                if let Some(snapshot) = manager.get_device_snapshot(10) {
                    if let Some(point) = snapshot.telemetry_entries().remove(&7) {
                        return point.sample;
                    }
                }
                time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await?;
        assert_eq!(sample.value, Some(NGValue::UInt16(0x5AC3)));
        assert_eq!(sample.freshness, Freshness::Current);
        let channel = manager
            .get_channel_snapshot(1)
            .ok_or("missing native channel")?;
        assert_eq!(channel.driver_name, probe.name);
        Ok(transaction)
    }
    .await;
    collector.stop().await?;
    manager
        .shutdown(TimeInstant::now() + Duration::from_secs(6))
        .await?;
    timeout(Duration::from_secs(3), async {
        while peer.read(&mut [0_u8; 32]).await? != 0 {}
        Ok::<_, IoError>(())
    })
    .await??;
    assert!(manager.get_channel(1).is_none());
    let transaction = received?;
    if let Some(path) = env::var_os("NG_MEASURE_COLLECTION_IMAGE_TSV") {
        let trace = fs::read_to_string(path)?;
        let mut rows = trace.lines();
        assert_eq!(
            rows.next(),
            Some("ng-gateway.foundation.collection-image.v1")
        );
        assert_eq!(rows.next(), Some("ordinal\tallocations\tallocated_bytes"));
        let mut callbacks = 0usize;
        for row in rows {
            let fields = row.split('\t').collect::<Vec<_>>();
            let [ordinal, requests, bytes] = fields.as_slice() else {
                return Err("invalid image allocation observation".into());
            };
            callbacks += 1;
            assert_eq!(ordinal.parse::<usize>()?, callbacks);
            let requests = requests.parse::<u64>()?;
            assert!(requests > 0 && bytes.parse::<u64>()? >= requests);
        }
        assert!(callbacks > 0);
        println!("OBSERVED_NATIVE_IMAGE_ALLOCATIONS\t{callbacks}");
    }
    println!("OBSERVED_CORE_MODBUS_C_ABI\t{}\t{transaction}\tconverted-and-installed-unstarted\tfunction-3-unit-1-address-125\tcurrent-u16-23235\tcollector-and-driver-joined-eof", identity.checksum);
    Ok(())
}
