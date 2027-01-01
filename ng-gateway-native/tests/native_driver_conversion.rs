//! Validate model ownership and callbacks on the selected product factories.

use ng_gateway_domain::{
    domain::native_artifact::{NativeImageError, NativeImageLimits, PluginKind},
    enums::common::SourceType,
    json_bound,
    lifecycle::installation::RuntimePaths,
};
use ng_gateway_models::{
    commissioning::Protocol, control::method::ActionTarget, value::data_type::DataType,
};
use ng_gateway_native::{
    budget::HostBudgetProvider,
    driver_properties::{DriverProperties, Properties},
    factory::{CommissioningCall, DriverConfiguration, FactoryError, NativeFactory},
    plugin_identity::resident::{ExpectedImage, NativeImageRegistry},
};
use ng_gateway_runtime::{
    admission::{ByteBudget, ByteLease},
    allocation::PreparedShared,
    execution::ProcessMemory,
};
use ng_gateway_sdk::{
    ffi::{
        abi::{
            NgDriverModelIdentity, NgOperationKey, NG_OBJECT_COMMISSIONING_SESSION,
            NG_OBJECT_DRIVER_ACTION, NG_OBJECT_DRIVER_CHANNEL, NG_OBJECT_DRIVER_DEVICE,
            NG_OBJECT_DRIVER_POINT, NG_STATUS_CAPABILITY_UNSUPPORTED, NG_STATUS_CONFIGURATION,
            NG_STATUS_INVALID_BUFFER, NG_STATUS_OK, NG_STATUS_RESOURCE_LIMIT,
            NG_STATUS_RESOURCE_RETIRED,
        },
        driver_properties::ParameterDefault,
    },
    southward::{
        commissioning::{Command, Features, IsolatedTarget, Limits, Page, Setup},
        model::{ActionModel, ChannelModel, ConnectionPolicy, DeviceModel, Parameter, PointModel},
        types::{AccessMode, CollectionType, DataPointType, ReportType, Status},
    },
    transform::Transform,
};
use ng_gateway_test_support::native_logging;
use serde_json::{json, Value};
use std::{
    collections::BTreeSet,
    env,
    error::Error as StdError,
    io::ErrorKind as StdErrorKind,
    net::{Ipv4Addr, TcpListener},
    path::PathBuf,
    str,
    sync::Arc,
    time::{Duration, Instant},
};
use tokio::time::timeout_at;
use uuid::Uuid;

#[tokio::test]
#[ignore = "requires the exact candidate's separately compiled Modbus product image"]
async fn modbus_conversion_retains_original_models_and_rejects_invalid_configuration(
) -> Result<(), Box<dyn StdError + Send + Sync>> {
    let path =
        PathBuf::from(env::var_os("NG_TEST_MODBUS_IMAGE").ok_or("missing actual Modbus image")?);
    let size = path.metadata()?.len();
    let process = ProcessMemory::with_limits(64 * 1024 * 1024, 32 * 1024 * 1024)?;
    let original = process.runtime().clone();
    let models = process.models();
    let model_baseline = models.used_bytes();
    let empty_properties = PreparedShared::<DriverProperties>::try_new(models)?;
    let property_record = models.used_bytes() - model_baseline;
    drop(empty_properties);
    assert_eq!(models.used_bytes(), model_baseline);
    let images = NativeImageRegistry::process(
        NativeImageLimits {
            max_images: 1,
            max_total_bytes: size,
            max_image_bytes: size,
            max_concurrent_loads: 1,
        },
        &process,
        Default::default(),
        &RuntimePaths::capture(".").expect("absolute test installation root"),
    )?;
    let mapped = images.with_image(&path, None, Ok).await?;
    let expected = ExpectedImage::try_from((mapped.checksum(), i64::try_from(size)?))?;
    let factory_original = original.clone();
    let owner = Arc::clone(&images);
    let (factory, budget) = images
        .with_image(&path, Some(expected), move |image| {
            let budget = HostBudgetProvider::new(&factory_original)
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
                        NativeFactory::create(grant, &budget, false)
                            .map_err(|error| NativeImageError::Initialization(error.to_string()))?,
                    );
                    Ok(())
                },
            )?;
            let factory = factory.ok_or_else(|| {
                NativeImageError::Owner("fixture reused an already issued factory".into())
            })?;
            Ok((factory, budget))
        })
        .await?;
    let channel = ChannelModel {
        id: 41,
        driver_id: 81,
        name: "native-conversion".into(),
        collection_type: CollectionType::Collection,
        period: Some(100),
        report_type: ReportType::Change,
        status: Status::Enabled,
        connection_policy: ConnectionPolicy::default(),
        driver_config: json!({
            "connection": {"kind": "tcp", "host": "127.0.0.1", "port": 1502},
            "byteOrder": 0, "wordOrder": 0
        }),
    };
    let device = DeviceModel {
        id: 61,
        channel_id: channel.id,
        device_name: "native-unit".into(),
        device_type: "fixture".into(),
        status: Status::Enabled,
        driver_config: Some(json!({"slaveId": 1})),
    };
    let point = PointModel {
        id: 91,
        device_id: device.id,
        name: "holding-register".into(),
        key: "native-point".into(),
        r#type: DataPointType::Telemetry,
        data_type: DataType::UInt16,
        access_mode: AccessMode::ReadWrite,
        unit: None,
        min_value: None,
        max_value: None,
        transform: Transform {
            transform_data_type: Some(DataType::Float64),
            transform_scale: Some(2.0),
            transform_offset: Some(-0.0),
            transform_negate: false,
        },
        driver_config: json!({"functionCode": 3, "address": 125, "quantity": 1}),
    };
    let action = ActionModel {
        target: ActionTarget::Parameters,
        id: 101,
        device_id: device.id,
        name: "write-register".into(),
        command: "fixture".into(),
        inputs: vec![Parameter {
            name: "value".into(),
            key: "value".into(),
            data_type: DataType::UInt16,
            required: true,
            default_value: Some(json!(17)),
            max_value: None,
            min_value: None,
            transform: Transform::default(),
            driver_config: json!({"functionCode": 6, "address": 125, "quantity": 1}),
        }],
    };
    let mut objects = Vec::new();
    for (model, kind, id, parent_id) in [
        (
            DriverConfiguration::Channel(&channel),
            NG_OBJECT_DRIVER_CHANNEL,
            41,
            81,
        ),
        (
            DriverConfiguration::Device(&device),
            NG_OBJECT_DRIVER_DEVICE,
            61,
            41,
        ),
        (
            DriverConfiguration::Point(&point),
            NG_OBJECT_DRIVER_POINT,
            91,
            61,
        ),
        (
            DriverConfiguration::Action(&action),
            NG_OBJECT_DRIVER_ACTION,
            101,
            61,
        ),
    ]
    .into_iter()
    {
        let runtime_usage = original.used_bytes();
        let before_conversion = models.used_bytes();
        let outcome = factory.convert_driver_model(model)?;
        assert_eq!(outcome.status, NG_STATUS_OK, "{outcome:?}");
        assert_eq!(
            outcome.driver_identity,
            Some(NgDriverModelIdentity { id, parent_id })
        );
        assert!(outcome.detail.is_none() && outcome.confirmation.is_none());
        let object = outcome.object.ok_or("original converted object missing")?;
        assert_eq!(object.kind(), kind);
        if kind == NG_OBJECT_DRIVER_POINT {
            let encoded = serde_json::to_vec(&point)?;
            let generic_bound = json_bound::value_bound_from_slice(&encoded, 0)?;
            assert!(models.used_bytes() - before_conversion < generic_bound.retained);
        }
        let identity = NgDriverModelIdentity { id, parent_id };
        let original_usage = models.used_bytes();
        let properties = factory.driver_properties(&object, identity, 8192)?;
        assert!(models.used_bytes() > original_usage);
        match (kind, properties.value()) {
            (NG_OBJECT_DRIVER_CHANNEL, Properties::Channel(view)) => {
                assert_eq!(view.name, "native-conversion");
                assert_eq!(view.period, Some(100));
                assert_eq!(view.collection_type, CollectionType::Collection);
                assert!(view.collectable);
                assert_eq!(view.connection_policy, channel.connection_policy);
            }
            (NG_OBJECT_DRIVER_DEVICE, Properties::Device(view)) => {
                assert_eq!(view.device_name, "native-unit");
                assert_eq!(view.device_type, "fixture");
                assert_eq!(view.status, Status::Enabled);
            }
            (NG_OBJECT_DRIVER_POINT, Properties::Point(view)) => {
                assert_eq!(
                    models.used_bytes() - original_usage,
                    property_record
                        + view.name.capacity()
                        + view.key.capacity()
                        + view.unit.as_ref().map_or(0, String::capacity),
                );
                assert_eq!(view.key, "native-point");
                assert_eq!(view.wire_type, DataType::UInt16);
                assert_eq!(view.logical_type, DataType::Float64);
                assert_eq!(view.access_mode, AccessMode::ReadWrite);
                assert!(view.readable && view.writable);
                let transform = Transform::from(&view.transform);
                assert_eq!(transform.transform_scale, Some(2.0));
                assert_eq!(
                    transform.transform_offset.map(f64::to_bits),
                    Some((-0.0f64).to_bits())
                );
            }
            (NG_OBJECT_DRIVER_ACTION, Properties::Action(view)) => {
                assert_eq!(view.command, "fixture");
                let [input] = view.inputs.as_slice() else {
                    return Err("native action parameter count differs".into());
                };
                assert_eq!(input.key, "value");
                assert!(input.required);
                assert!(
                    matches!(&input.default_value, ParameterDefault::Present(value) if value == &json!(17))
                );
            }
            _ => return Err("driver projection role differs".into()),
        }
        assert_eq!(original.used_bytes(), runtime_usage);
        let retained = properties.clone();
        drop(properties);
        assert!(models.used_bytes() > original_usage);
        drop(retained);
        assert_eq!(models.used_bytes(), original_usage);
        assert!(matches!(
            factory.driver_properties(&object, NgDriverModelIdentity { id, parent_id: 0 }, 8192),
            Err(FactoryError::Status(NG_STATUS_INVALID_BUFFER))
        ));
        assert!(matches!(
            factory.driver_properties(&object, identity, 1),
            Err(FactoryError::Status(NG_STATUS_RESOURCE_LIMIT))
        ));
        assert_eq!(models.used_bytes(), original_usage);
        objects.push(object);
    }

    let mut invalid_channel = channel;
    invalid_channel.driver_config["connection"]["port"] = json!(0);
    let invalid_device = DeviceModel {
        driver_config: Some(json!({"slaveId": 0})),
        ..device
    };
    let invalid_point = PointModel {
        driver_config: json!({"functionCode": 4, "address": 125, "quantity": 1}),
        ..point
    };
    let mut invalid_action = action;
    invalid_action.inputs[0].driver_config["functionCode"] = json!(3);
    // The v5 conversion callback returns the original configuration reason.
    // A generic error, or the right status for the wrong model, is insufficient.
    for (model, message) in [
        (
            DriverConfiguration::Channel(&invalid_channel),
            "Modbus TCP host and port must be nonempty and canonical",
        ),
        (
            DriverConfiguration::Device(&invalid_device),
            "Modbus requires one non-broadcast unit identifier",
        ),
        (
            DriverConfiguration::Point(&invalid_point),
            "Modbus input memory cannot have write access",
        ),
        (
            DriverConfiguration::Action(&invalid_action),
            "Modbus action requires a write function",
        ),
    ] {
        let retained = models.used_bytes();
        let outcome = factory.convert_driver_model(model)?;
        assert_eq!(outcome.status, NG_STATUS_CONFIGURATION, "{outcome:?}");
        assert!(outcome.object.is_none() && outcome.driver_identity.is_none());
        assert!(outcome.confirmation.is_none() && !outcome.detail_admission_failed);
        let detail = outcome.detail.ok_or("original validation detail missing")?;
        assert_eq!(str::from_utf8(&detail)?, message);
        drop(detail);
        assert_eq!(models.used_bytes(), retained, "{message}");
    }
    factory.retire()?;
    assert!(!budget.drained());
    assert!(models.used_bytes() > model_baseline);
    drop(objects);
    assert_eq!(models.used_bytes(), model_baseline);
    assert!(!budget.drained());
    images
        .retire_log_producers((Instant::now() + Duration::from_secs(4)).into())
        .await?;
    assert!(budget.drained());
    println!("OBSERVED_NATIVE_DRIVER_MODELS\t{}\tchannel-device-point-action\tfour-original-refusals\tdrained-after-last-model", mapped.checksum());
    println!("OBSERVED_NATIVE_DRIVER_PROPERTIES\t{}\tchannel-device-point-action\texact-wire-logical-types-and-transform\tforeign-identity-and-bound-refused\tlast-property-owner-returns-original-credit", mapped.checksum());
    Ok(())
}

/// Use the installed C table, including host admission and last-owner retirement.
/// A dormant object must never start traffic when a command is refused.
async fn dormant_iec104(factory: &NativeFactory) -> Result<(), Box<dyn StdError + Send + Sync>> {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
    listener.set_nonblocking(true)?;
    let endpoint = listener.local_addr()?;
    let budget = ByteBudget::try_new(4 * 1024 * 1024)?;
    let root = ByteBudget::control_bytes()?;
    assert_eq!(budget.used_bytes(), root);
    let setup = Setup::Isolated(IsolatedTarget {
        protocol: Protocol::Iec104,
        endpoint,
        source_ip: endpoint.ip(),
        interface: "loopback".into(),
        interface_index: 1,
        draft_id: Uuid::new_v4(),
        draft_revision: 1,
        config: json!({"host":"127.0.0.1","port":endpoint.port()}),
        limits: Limits {
            page: 4,
            items: 16,
            bytes: 65536,
            work: 64,
        },
    });
    let deadline = Instant::now() + Duration::from_secs(5);
    let prepare = |limit| {
        factory.start_commissioning(
            NgOperationKey {
                id: 1,
                generation: 17,
            },
            CommissioningCall::Prepare {
                setup: &setup,
                installed: None,
                revocations: None,
            },
            deadline,
            &budget,
            limit,
        )
    };
    assert!(matches!(
        prepare(255),
        Err(FactoryError::Status(NG_STATUS_INVALID_BUFFER))
    ));
    assert_eq!(budget.used_bytes(), root);
    let session = {
        let pending = prepare(4096)?;
        let result = timeout_at(deadline.into(), pending.outcome()).await?;
        assert_eq!(result.status, NG_STATUS_OK);
        result
            .object
            .ok_or("issuer did not offer the dormant object")?
    };
    assert_eq!(session.kind(), NG_OBJECT_COMMISSIONING_SESSION);
    assert!(budget.used_bytes() > root);
    let execute = |id, generation, command: &Command| {
        factory.start_commissioning(
            NgOperationKey { id, generation },
            CommissioningCall::Execute {
                session: session.clone(),
                command,
            },
            deadline,
            &budget,
            4096,
        )
    };
    assert!(matches!(
        execute(2, 18, &Command::Next),
        Err(FactoryError::Status(NG_STATUS_RESOURCE_RETIRED))
    ));
    for (id, command, status) in [
        (3, Command::Next, NG_STATUS_CAPABILITY_UNSUPPORTED),
        (4, Command::Close, NG_STATUS_OK),
        (5, Command::Open, NG_STATUS_CAPABILITY_UNSUPPORTED),
    ] {
        let pending = execute(id, 17, &command)?;
        let result = timeout_at(deadline.into(), pending.outcome()).await?;
        assert_eq!(result.status, status);
        assert!(result.object.is_none() && !result.detail_admission_failed);
        if status == NG_STATUS_OK {
            let response: Page =
                serde_json::from_slice(result.detail.as_deref().ok_or("missing close receipt")?)?;
            assert_eq!(response.stage, "closed");
            assert!(response.entries.is_empty());
        } else {
            assert!(result.detail.is_none());
        }
    }
    let last = session.clone();
    drop(session);
    assert!(budget.used_bytes() > root);
    drop(last);
    assert_eq!(budget.used_bytes(), root);
    assert!(listener
        .accept()
        .is_err_and(|error| error.kind() == StdErrorKind::WouldBlock));
    Ok(())
}

fn exhaust_memory(memory: &ProcessMemory) -> Result<ByteLease, Box<dyn StdError + Send + Sync>> {
    let (used, limit) = memory.usage();
    let full = memory
        .runtime()
        .reserve(limit - used)
        .ok_or("fill process budget")?;
    assert_eq!(memory.usage(), (limit, limit));
    assert!(memory.runtime().reserve(1).is_none());
    assert!(memory.models().reserve(1).is_none());
    Ok(full)
}

fn meter_model_binding(
    factory: &NativeFactory,
    memory: &ProcessMemory,
) -> Result<(), Box<dyn StdError + Send + Sync>> {
    // This disabled channel exercises the real publication callback without
    // opening a transport. The meter must follow its original channel.
    let channel = ChannelModel {
        id: 1,
        driver_id: 1,
        name: "isolated-line".into(),
        collection_type: CollectionType::Collection,
        period: Some(500),
        report_type: ReportType::Change,
        status: Status::Disabled,
        connection_policy: ConnectionPolicy::default(),
        driver_config: json!({
            "profile":"standard2018",
            "connection":{"kind":"tcp","host":"127.0.0.1","port":33001},
            "sourceUtcOffsetMinutes":480,
        }),
    };
    let meter = DeviceModel {
        id: 2,
        channel_id: channel.id,
        device_name: "meter".into(),
        device_type: "reference".into(),
        status: Status::Disabled,
        driver_config: Some(json!({"meterType":16,"address":"00000000000001"})),
    };
    // A rejected binding may queue a runtime warning after validation returns.
    // The model category owns the borrowed table and converted objects.
    let owner = memory.models();
    let baseline = owner.used_bytes();
    let converted = factory.convert_driver_model(DriverConfiguration::Channel(&channel))?;
    assert_eq!(converted.status, NG_STATUS_OK);
    let line = converted.object.ok_or("channel model missing")?;
    let converted = factory.convert_driver_model(DriverConfiguration::Device(&meter))?;
    assert_eq!(converted.status, NG_STATUS_OK);
    let device = converted.object.ok_or("meter model missing")?;
    assert_eq!(line.kind(), NG_OBJECT_DRIVER_CHANNEL);
    assert_eq!(device.kind(), NG_OBJECT_DRIVER_DEVICE);
    let retained = owner.used_bytes();
    assert!(retained > baseline);
    let ordered = [&*line, &*device];
    factory.validate_driver_models(ordered.len(), ordered.map(Ok))?;
    assert!(matches!(
        factory.validate_driver_models(ordered.len() + 1, ordered.map(Ok)),
        Err(FactoryError::InvalidOutput)
    ));
    assert_eq!(owner.used_bytes(), retained);
    let full = exhaust_memory(memory)?;
    assert!(matches!(
        factory.validate_driver_models(ordered.len(), ordered.map(Ok)),
        Err(FactoryError::Io(error)) if error.kind() == StdErrorKind::OutOfMemory
    ));
    drop(full);
    assert!(matches!(
        factory.validate_driver_models(ordered.len(), [&*device, &*line].map(Ok)),
        Err(FactoryError::Status(NG_STATUS_CONFIGURATION))
    ));
    assert_eq!(owner.used_bytes(), retained);
    factory.validate_driver_models(ordered.len(), ordered.map(Ok))?;
    drop((device, line));
    assert_eq!(owner.used_bytes(), baseline);
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires all fourteen independently built product images from one candidate"]
async fn all_product_images_admit_their_exact_c_factory_and_manifest(
) -> Result<(), Box<dyn StdError + Send + Sync>> {
    let order = env::var("NG_TEST_ALL_NATIVE_IMAGES")?;
    let requested: Vec<(String, String, PathBuf)> = serde_json::from_str(&order)?;
    assert_eq!(requested.len(), 14);
    let mut unique = BTreeSet::new();
    let mut largest = 0;
    let mut total = 0u64;
    for (_, target, file) in &requested {
        assert!(unique.insert(target));
        let size = file.metadata()?.len();
        largest = largest.max(size);
        total = total
            .checked_add(size)
            .ok_or("native mapped bytes overflow")?;
    }
    drop(unique);
    const TOTAL: usize = 256 * 1024 * 1024;
    let memory = ProcessMemory::with_limits(TOTAL, TOTAL)?;
    let original = memory.runtime().clone();
    let images = NativeImageRegistry::process(
        NativeImageLimits {
            max_images: requested.len(),
            max_total_bytes: total,
            max_image_bytes: largest,
            max_concurrent_loads: 1,
        },
        &memory,
        Default::default(),
        &RuntimePaths::capture(".").expect("absolute test installation root"),
    )?;
    let mut kind_counts = [0usize; 2];
    let mut enabled = BTreeSet::new();
    let mut loaded = Vec::with_capacity(requested.len());
    for (id, (direction, target, file)) in (1..).zip(requested) {
        let (kind, checksum, size) = match direction.as_str() {
            "southward" => {
                kind_counts[0] += 1;
                let identity = images.probe_driver(&file, SourceType::BuiltIn).await?;
                (PluginKind::Southward, identity.checksum, identity.size)
            }
            "northward" => {
                kind_counts[1] += 1;
                let identity = images.probe_plugin(&file, SourceType::BuiltIn).await?;
                (PluginKind::Northward, identity.checksum, identity.size)
            }
            _ => return Err("unrecognized product image direction".into()),
        };
        let expected = ExpectedImage::try_from((checksum.as_str(), size))?;
        let budget = original.clone();
        let owner = Arc::clone(&images);
        let (factory, host) = images
            .with_image(&file, Some(expected), move |image| {
                let host = HostBudgetProvider::new(&budget)
                    .map_err(|error| NativeImageError::Resource(error.kind()))?;
                let mut factory = None;
                owner.initialize(&image, kind, SourceType::BuiltIn, id, |grant, _| {
                    let callbacks = grant.log_callbacks()?;
                    // SAFETY: This fixture retains the original verified image and a static sink.
                    unsafe { native_logging::install_counting_sink(callbacks.set_log_sink) }
                        .map_err(|status| {
                            NativeImageError::Initialization(format!(
                                "test log sink rejected by original image: {status}"
                            ))
                        })?;
                    factory =
                        Some(NativeFactory::create(grant, &host, false).map_err(|error| {
                            NativeImageError::Initialization(error.to_string())
                        })?);
                    Ok(())
                })?;
                let factory = factory.ok_or_else(|| {
                    NativeImageError::Owner("fixture reused an already issued factory".into())
                })?;
                Ok((factory, host))
            })
            .await?;
        let manifest = factory.capability_manifest()?;
        let count = manifest.iter().len();
        for definition in manifest.iter() {
            definition.validate()?;
        }
        if matches!(kind, PluginKind::Northward) {
            // The independent product contract pins the exact private reader
            // on each image, including its permission and invocation envelope.
            let expected: &[&str] = match target.as_str() {
                "ng_plugin_kafka" => &["ng:northward:kafka:readback:boot"],
                "ng_plugin_pulsar" => &["ng:northward:pulsar:readback:boot"],
                "ng_plugin_thingsboard" => &["ng:northward:thingsboard:readback:boot"],
                "ng_plugin_opcua_server" => &[
                    "ng:northward:opcua-server:readback:boot",
                    "ng:northward:opcua-server:public-certificate:boot",
                    "ng:northward:opcua-server:inspector:boot",
                ],
                _ => return Err("unknown northward capability owner".into()),
            };
            assert!(
                manifest
                    .iter()
                    .map(|item| item.id)
                    .eq(expected.iter().copied()),
                "{target}"
            );
            let reader = manifest.iter().next().ok_or("missing readback")?;
            assert!(reader.requires_ready && reader.resource_permission.is_none());
            assert_eq!(reader.permission_scope, "engineering:verify");
            assert_eq!(reader.max_request_bytes, 32768);
            assert_eq!(reader.max_response_bytes, 262144);
            assert_eq!(reader.timeout_ms, 15000);
            assert_eq!(
                serde_json::from_str::<Value>(reader.request_schema)?,
                json!({"type":"object","required":["reader","locator"],"additionalProperties":false,
                    "properties":{"reader":{"type":"object"},"locator":{"type":"object"}}})
            );
            assert_eq!(
                serde_json::from_str::<Value>(reader.response_schema)?,
                json!({"type":"object"})
            );
        }
        drop(manifest);
        if matches!(kind, PluginKind::Southward) {
            let features = factory.commissioning_features()?;
            let isolated = Features::OBSERVE.with(Features::CONNECT);
            let expected = match target.as_str() {
                "ng_driver_iec104" => isolated
                    .with(Features::INTERROGATE)
                    .with(Features::EXTEND_READS),
                "ng_driver_opcua" => isolated
                    .with(Features::SERVICES)
                    .with(Features::DIRECTORY)
                    .with(Features::METHODS),
                "ng_driver_iec61850" => isolated.with(Features::SERVICES).with(Features::MMS),
                _ => Features::NONE,
            };
            assert_eq!(features, expected, "{target}");
            if features != Features::NONE {
                assert!(enabled.insert(target.clone()));
            }
            match target.as_str() {
                "ng_driver_iec104" => dormant_iec104(&factory).await?,
                "ng_driver_cjt188" => meter_model_binding(&factory, &memory)?,
                "ng_driver_modbus" => {
                    // Empty manifests still have to work with zero allocatable
                    // bytes. All northward products now own a private reader.
                    assert_eq!(count, 0);
                    let baseline = original.used_bytes();
                    let full = exhaust_memory(&memory)?;
                    let empty = factory.capability_manifest()?;
                    assert_eq!(empty.iter().len(), 0);
                    drop(empty);
                    assert_eq!(memory.usage(), (TOTAL, TOTAL));
                    drop(full);
                    assert_eq!(original.used_bytes(), baseline);
                }
                _ => {}
            }
        } else {
            assert!(matches!(
                factory.commissioning_features(),
                Err(FactoryError::InvalidOutput)
            ));
        }
        factory.retire()?;
        loaded.push((direction, target, checksum, count, host));
    }
    assert_eq!(kind_counts, [10, 4]);
    assert_eq!(
        enabled,
        BTreeSet::from([
            "ng_driver_iec104".into(),
            "ng_driver_iec61850".into(),
            "ng_driver_opcua".into()
        ])
    );
    images
        .retire_log_producers((Instant::now() + Duration::from_secs(8)).into())
        .await?;
    for (direction, target, checksum, count, host) in loaded {
        assert!(host.drained());
        println!(
            "OBSERVED_NATIVE_PRODUCT_FACTORY\t{direction}\t{target}\t{checksum}\t{count}\tretired"
        );
    }
    Ok(())
}
