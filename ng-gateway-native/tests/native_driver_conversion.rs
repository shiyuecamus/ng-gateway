//! The real Modbus factory owns its converted models and reports their identities.

use ng_gateway_domain::{
    domain::native_artifact::{NativeImageError, NativeImageLimits, PluginKind},
    enums::common::SourceType,
    json_bound,
    lifecycle::installation::RuntimePaths,
};
use ng_gateway_models::value::data_type::DataType;
use ng_gateway_native::{
    budget::HostBudgetProvider,
    driver_properties::Properties,
    factory::{DriverConfiguration, FactoryError, NativeFactory},
    plugin_identity::resident::{ExpectedImage, NativeImageRegistry},
};
use ng_gateway_runtime::admission::ByteBudget;
use ng_gateway_sdk::{
    ffi::{
        abi::{
            NgDriverModelIdentity, NG_OBJECT_DRIVER_ACTION, NG_OBJECT_DRIVER_CHANNEL,
            NG_OBJECT_DRIVER_DEVICE, NG_OBJECT_DRIVER_POINT, NG_STATUS_CONFIGURATION,
            NG_STATUS_INVALID_BUFFER, NG_STATUS_OK, NG_STATUS_RESOURCE_LIMIT,
        },
        driver_properties::ParameterDefault,
    },
    southward::{
        model::{ActionModel, ChannelModel, ConnectionPolicy, DeviceModel, Parameter, PointModel},
        types::{AccessMode, CollectionType, DataPointType, ReportType, Status},
    },
    transform::Transform,
};
use ng_gateway_test_support::native_logging;
use serde_json::json;
use std::{
    collections::BTreeSet,
    env,
    error::Error as StdError,
    mem::size_of,
    path::PathBuf,
    str,
    sync::Arc,
    time::{Duration, Instant},
};

#[tokio::test]
#[ignore = "requires the exact candidate's separately compiled Modbus product image"]
async fn modbus_conversion_retains_original_models_and_rejects_invalid_configuration(
) -> Result<(), Box<dyn StdError + Send + Sync>> {
    let path =
        PathBuf::from(env::var_os("NG_PHASE01_MODBUS_IMAGE").ok_or("missing actual Modbus image")?);
    let size = path.metadata()?.len();
    let original = ByteBudget::try_new(64 * 1024 * 1024)?;
    let images = NativeImageRegistry::process(
        NativeImageLimits {
            max_images: 1,
            max_total_bytes: size,
            max_image_bytes: size,
            max_concurrent_loads: 1,
        },
        &original,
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
        let before_conversion = original.used_bytes();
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
            assert!(original.used_bytes() - before_conversion < generic_bound.retained);
        }
        let identity = NgDriverModelIdentity { id, parent_id };
        let original_usage = original.used_bytes();
        let properties = factory.driver_properties(&object, identity, 8192)?;
        assert!(original.used_bytes() > original_usage);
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
                    original.used_bytes() - original_usage,
                    size_of::<Properties>()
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
        drop(properties);
        assert_eq!(original.used_bytes(), original_usage);
        assert!(matches!(
            factory.driver_properties(&object, NgDriverModelIdentity { id, parent_id: 0 }, 8192),
            Err(FactoryError::Status(NG_STATUS_INVALID_BUFFER))
        ));
        assert!(matches!(
            factory.driver_properties(&object, identity, 1),
            Err(FactoryError::Status(NG_STATUS_RESOURCE_LIMIT))
        ));
        assert_eq!(original.used_bytes(), original_usage);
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
    for (model, message) in [
        (
            DriverConfiguration::Channel(&invalid_channel),
            "Modbus TCP host and port",
        ),
        (
            DriverConfiguration::Device(&invalid_device),
            "nonbroadcast unit",
        ),
        (
            DriverConfiguration::Point(&invalid_point),
            "cannot have write access",
        ),
        (
            DriverConfiguration::Action(&invalid_action),
            "requires a write function",
        ),
    ]
    .into_iter()
    {
        let outcome = factory.convert_driver_model(model)?;
        assert_eq!(outcome.status, NG_STATUS_CONFIGURATION, "{outcome:?}");
        assert!(outcome.object.is_none() && outcome.driver_identity.is_none());
        let detail = outcome.detail.ok_or("original validation detail missing")?;
        assert!(str::from_utf8(&detail)?.contains(message));
    }
    factory.retire()?;
    assert!(!budget.drained());
    drop(objects);
    assert!(!budget.drained());
    images
        .retire_log_producers((Instant::now() + Duration::from_secs(4)).into())
        .await?;
    assert!(budget.drained());
    println!("OBSERVED_NATIVE_DRIVER_MODELS\t{}\tchannel-device-point-action\tfour-original-refusals\tdrained-after-last-model", mapped.checksum());
    println!("OBSERVED_NATIVE_DRIVER_PROPERTIES\t{}\tchannel-device-point-action\texact-wire-logical-types-and-transform\tforeign-identity-and-bound-refused\tlast-property-owner-returns-original-credit", mapped.checksum());
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires all fourteen independently built product images from one candidate"]
async fn all_product_images_admit_their_exact_c_factory_and_manifest(
) -> Result<(), Box<dyn StdError + Send + Sync>> {
    let order = env::var("NG_PHASE01_ALL_NATIVE_IMAGES")?;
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
    let original = ByteBudget::try_new(256 * 1024 * 1024)?;
    let images = NativeImageRegistry::process(
        NativeImageLimits {
            max_images: requested.len(),
            max_total_bytes: total,
            max_image_bytes: largest,
            max_concurrent_loads: 1,
        },
        &original,
        Default::default(),
        &RuntimePaths::capture(".").expect("absolute test installation root"),
    )?;
    let mut kind_counts = [0usize; 2];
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
        drop(manifest);
        factory.retire()?;
        loaded.push((direction, target, checksum, count, host));
    }
    assert_eq!(kind_counts, [10, 4]);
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
