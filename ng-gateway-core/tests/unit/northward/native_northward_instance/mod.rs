//! The scoped host loads an actual product image compiled from this candidate.

use super::{database, limits, startup, HostExtensionStoreHub, TestResult};
use crate::{
    auth::tests::Fixture,
    capability::InstalledDefinitions,
    collection::plan::ChannelCollectionPlanner,
    gateway::forwarding::Forwarder,
    lifecycle::StartPolicy,
    northward::{
        actor::AppIo,
        bus::NorthwardEventsBus,
        canonical_batch::CanonicalSampleBatch,
        loader::NorthwardLoader,
        manager::NGNorthwardManager,
        observer::NorthwardAppObserverFactory,
        router::{SubscriptionInfo, SubscriptionRouter},
        runtime_api::CoreNorthwardRuntimeApi,
    },
    southward::{
        bus::SouthwardDataBus,
        ingress::ChannelSampleIngress,
        loader::SouthwardRegistration,
        native_driver::RuntimeDriver,
        native_models::RuntimeChannelView,
        observer::SouthwardChannelObserverFactory,
        state::{
            slots::{ChannelActivationInput, DeviceActivationInput},
            ChannelStateStore,
        },
        ChannelInstance, DeviceInstance, NGSouthwardManager,
    },
};
use async_trait::async_trait;
use chrono::{DateTime, Utc};
use dashmap::DashMap;
use ng_gateway_common::{
    log::control::LogControlRuntime,
    metrics::{channel::bounded, NGMetricsHub},
};
use ng_gateway_domain::{
    authentication::AuthenticationAuthority,
    core::metrics::AppActorState,
    domain::{
        app::NewApp,
        driver::DriverArtifactIdentity,
        native_artifact::{NativeImageError, NativeImageLimits, PluginKind},
        plugin::NewPlugin,
    },
    enums::common::{OsArch, OsType, SourceType, Status},
    lifecycle::{installation::RuntimePaths, tasks::ProcessTasks},
    settings::{ExtensionStoreSettings, LoggingControl, Northward, Southward},
};
use ng_gateway_models::{
    collection::{CollectionPlanCacheKey, SessionCapabilities},
    control::binding::{ControlBinding, PhysicalAuthorityId},
    generation::RouteGeneration,
    key::{DeviceKey, SnapshotScope},
    sample::{Freshness, PointSample, QualityValidity},
    value::{data_type::DataType, range::NumericBound, NGValue},
};
use ng_gateway_native::{
    budget::HostBudgetProvider,
    extension::ExtensionStoreProvider,
    factory::{FactoryError, NativeFactory},
    ingress::NorthwardIngressProvider,
    northward_instance::NorthwardServices,
    observer::ObserverProvider,
    operation::{LifecycleAction, NativeOperation},
    plugin_identity::resident::{ExpectedImage, NativeImageRegistry},
    point_metadata::PointMetadataProvider,
    runtime_changes::RuntimeChangeProvider,
};
use ng_gateway_repository::app_ext::AppExtensionStore;
use ng_gateway_runtime::{admission::ByteBudget, allocation::Shared, execution::ProcessMemory};
use ng_gateway_sdk::{
    admission::ByteBudget as AdmissionByteBudget,
    allocation::Shared as SdkAllocationShared,
    collection::{
        compiled::CompiledProtocolPlan, plan::CollectionPlan, CollectionContext, CollectionOutcome,
    },
    control::{ControlBindingRequest, ControlContext, ControlOutcome},
    delivery::{DeliveryConfirmation, DeliveryFencing, DeliveryReceipt, DeliveryRequest},
    engineering,
    error::{DriverError, DriverResult},
    ffi::{
        abi::{
            self, NgOperationKey, NG_OBJECT_NORTHWARD_INSTANCE, NG_OBJECT_PLUGIN_CONFIG,
            NG_STATUS_CONFIGURATION, NG_STATUS_DELIVERY_DISCONNECTED, NG_STATUS_EXPIRED,
            NG_STATUS_INVALID_BUFFER, NG_STATUS_OK, NG_STATUS_RESOURCE_LIMIT,
            NG_STATUS_RESOURCE_RETIRED,
        },
        northward_instance::NorthwardIdentity,
    },
    ingress::{IngressGeneration, SampleIngress},
    northward::{
        model::{DeviceConnectedData, DeviceDisconnectedData, QueuePolicy, TelemetryData},
        NorthwardData, NorthwardIngress,
    },
    retry::RetryPolicy,
    revocation, sdk,
    southward::{
        model::{
            ActionModel, ChannelModel, ConnectionPolicy, DeviceModel, PointModel,
            SouthwardInitContext,
        },
        types::{
            AccessMode, CollectionType, DataPointType, DeviceState, ReportType, Status as SdkStatus,
        },
        CollectItem, Driver, DriverConfig, DriverFactory, RuntimeAction, RuntimeChannel,
        RuntimeDevice, RuntimeParameter, RuntimePoint,
    },
    supervision::{
        observer::{NorthwardObserverLabels, Observer, ObserverFactory, SouthwardObserverLabels},
        state::{ConnectionState, Phase},
    },
    transform::Transform,
};
use ng_gateway_test_support::native_logging;
use std::{
    collections::HashMap,
    env,
    error::Error,
    fs,
    num::NonZeroU64,
    path::{Path, PathBuf},
    str,
    sync::Arc,
    time::{Duration, Instant},
};
use tempfile::TempDir;
use tokio::{
    fs as tokio_fs,
    runtime::Handle,
    sync::{
        mpsc::{self, Receiver},
        watch::{self, Receiver as WatchReceiver},
    },
    task,
    time::{self, timeout, Instant as TimeInstant},
};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

#[path = "../native_capability.rs"]
mod capability;

fn operation(id: u64) -> NgOperationKey {
    NgOperationKey { id, generation: 1 }
}

async fn mapped_factory(
    path: &Path,
    original: &ByteBudget,
) -> TestResult<(
    NativeFactory,
    HostBudgetProvider,
    String,
    Arc<NativeImageRegistry>,
)> {
    let size = path.metadata()?.len();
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
    let mapped = images.with_image(path, None, Ok).await?;
    let checksum = mapped.checksum().to_owned();
    let expected = ExpectedImage::try_from((mapped.checksum(), i64::try_from(mapped.size())?))?;
    let budget = original.clone();
    let owner = Arc::clone(&images);
    let (factory, provider) = images
        .with_image(path, Some(expected), move |image| {
            let provider = HostBudgetProvider::new(&budget)
                .map_err(|error| NativeImageError::Resource(error.kind()))?;
            let mut factory = None;
            owner.initialize(
                &image,
                PluginKind::Northward,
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
    Ok((factory, provider, checksum, images))
}

struct InstalledServices {
    services: Shared<NorthwardServices>,
    io: AppIo,
    extension: HostExtensionStoreHub,
    pending: Receiver<NorthwardIngress>,
}

async fn installed(
    store: AppExtensionStore,
    app_id: i32,
    kind: &'static str,
    original: &ByteBudget,
    store_limits: ExtensionStoreSettings,
) -> TestResult<InstalledServices> {
    let host = Handle::current();
    let extension = HostExtensionStoreHub::new(store, host.clone(), store_limits)?;
    extension.start(&startup()?).await?;
    let metrics = Arc::new(NGMetricsHub::new()?);
    let southward = Arc::new(NGSouthwardManager::new(
        Arc::new(DashMap::new()),
        Arc::clone(&metrics),
        Arc::new(Southward::default()),
        Arc::new(revocation::Unavailable),
        Arc::new(engineering::Unavailable),
        original.clone().into(),
        Handle::current(),
    )?);
    let router = Arc::new(SubscriptionRouter::new(original.clone()));
    let budget = HostBudgetProvider::retained_sdk(original)?;
    let scoped = Arc::new(CoreNorthwardRuntimeApi::new(
        southward, router, app_id, 1, budget,
    ));
    let metadata_scope = Arc::clone(&scoped);
    let io = AppIo::new(
        &metrics,
        app_id,
        71,
        QueuePolicy::default(),
        RouteGeneration::initial(),
    )?;
    let events_limit = Northward::default();
    let (events, pending) = mpsc::channel(2);
    let services = NorthwardServices {
        app_id,
        extension: ExtensionStoreProvider::new(
            host.clone(),
            original,
            NonZeroU64::MIN,
            Arc::new(extension.scoped(app_id)),
        )?,
        metadata: PointMetadataProvider::new(original, metadata_scope)?,
        changes: RuntimeChangeProvider::new(original, host.clone(), NonZeroU64::MIN, scoped)?,
        observer: ObserverProvider::new(
            original,
            NorthwardAppObserverFactory::new(app_id, &io, QueuePolicy::default()).create_northward(
                NorthwardObserverLabels {
                    app_id,
                    plugin_kind: Arc::from(kind),
                },
            ),
        )?,
        ingress: NorthwardIngressProvider::new(
            original,
            host,
            NonZeroU64::MIN,
            events,
            Arc::new(move || events_limit.event_max_bytes()),
        )?,
    };
    let services = Shared::try_new(original, || services)?;
    Ok(InstalledServices {
        services,
        io,
        extension,
        pending,
    })
}

#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
#[ignore = "requires the exact candidate's ThingsBoard cdylib and independent loopback peer"]
async fn actual_native_thingsboard_delivery_waits_for_original_puback() -> TestResult {
    let path = PathBuf::from(
        env::var_os("NG_TEST_THINGSBOARD_IMAGE")
            .ok_or("missing the actual separately built ThingsBoard image")?,
    );
    let port: u16 = env::var("NG_TEST_THINGSBOARD_MQTT_PORT")?.parse()?;
    let peer_observed = PathBuf::from(
        env::var_os("NG_TEST_MQTT_PUBLISH_SEEN").ok_or("missing peer observation path")?,
    );
    let peer_release = PathBuf::from(
        env::var_os("NG_TEST_MQTT_RELEASE_PUBACK").ok_or("missing peer release path")?,
    );
    let tight_store = env::var_os("NG_TEST_MQTT_TIGHT_STORE").is_some();
    let original = ByteBudget::try_new(128 * 1024 * 1024)?;
    let (factory, provider, checksum, images) = mapped_factory(&path, &original).await?;
    let config = serde_json::json!({
        "connection": {"mode": "token", "host": "127.0.0.1", "port": port, "access_token": "fixture-only"},
        "communication": {"qos": 1}
    });
    let converting = factory.start_configuration(operation(1), &config)?;
    let converted = timeout(Duration::from_secs(10), converting.outcome()).await?;
    assert_eq!(converted.status, NG_STATUS_OK, "{converted:?}");
    let configuration = converted
        .object
        .ok_or("actual ThingsBoard configuration missing")?;
    drop(converting);
    assert_eq!(configuration.kind(), NG_OBJECT_PLUGIN_CONFIG);

    let converting = factory.start_configuration(operation(101), &config)?;
    let candidate = timeout(Duration::from_secs(10), converting.outcome()).await?;
    assert_eq!(candidate.status, NG_STATUS_OK);
    let candidate = candidate
        .object
        .ok_or("second original native configuration missing")?;
    drop(converting);
    let validation = factory.validate_configuration_transition(
        operation(102),
        configuration.clone(),
        candidate,
    )?;
    let outcome = timeout(Duration::from_secs(10), validation.outcome()).await?;
    assert_eq!(outcome.status, NG_STATUS_OK);
    assert!(outcome.object.is_none());
    assert!(outcome.detail.is_none());
    drop(validation);

    let store_limits = if tight_store {
        limits()
    } else {
        ExtensionStoreSettings::default()
    };
    let store_fixture = database().await?;
    let InstalledServices {
        services,
        io,
        extension,
        mut pending,
    } = installed(
        store_fixture.repository.app_extensions(),
        701,
        "thingsboard",
        &original,
        store_limits,
    )
    .await?;
    let refused = factory.create_northward_instance(
        operation(2),
        configuration.clone(),
        &NorthwardIdentity {
            app_name: "isolated-native-app",
            retry_policy: RetryPolicy {
                initial_interval_ms: 0,
                ..RetryPolicy::default()
            },
        },
        services.clone(),
    )?;
    let invalid = timeout(Duration::from_secs(10), refused.outcome()).await?;
    assert_eq!(invalid.status, NG_STATUS_CONFIGURATION, "{invalid:?}");
    assert!(invalid.object.is_none());
    drop(refused);
    let creation = factory.create_northward_instance(
        operation(3),
        configuration.clone(),
        &NorthwardIdentity {
            app_name: "isolated-native-app",
            retry_policy: RetryPolicy::default(),
        },
        services,
    )?;
    let created = timeout(Duration::from_secs(10), creation.outcome()).await?;
    assert_eq!(created.status, NG_STATUS_OK, "{created:?}");
    let instance = created
        .object
        .ok_or("actual ThingsBoard instance missing")?;
    assert_eq!(instance.kind(), NG_OBJECT_NORTHWARD_INSTANCE);
    assert!(matches!(
        factory.validate_configuration_transition(operation(103), configuration, instance.clone()),
        Err(FactoryError::Status(NG_STATUS_INVALID_BUFFER))
    ));
    println!(
        "OBSERVED_NATIVE_NORTHWARD_CONFIGURATION	{checksum}	same-image-configs-validated	instance-kind-refused"
    );
    assert!(pending.try_recv().is_err());
    drop(creation);
    factory.retire()?;
    assert!(!provider.drained());
    // SAFETY: This app keeps its exact original instance through a successful stop.
    let stale = unsafe {
        NativeOperation::northward_lifecycle(
            instance.clone(),
            NgOperationKey {
                id: 4,
                generation: 2,
            },
            LifecycleAction::Start,
        )
    };
    assert!(matches!(
        stale,
        Err(FactoryError::Status(NG_STATUS_RESOURCE_RETIRED))
    ));
    let mut connection = io.conn_state.subscribe();
    // SAFETY: The fixture retains this original instance and its services through stop.
    let start = unsafe {
        NativeOperation::northward_lifecycle(instance.clone(), operation(5), LifecycleAction::Start)
    }?;
    let started = timeout(Duration::from_secs(10), start.outcome()).await?;
    drop(start);
    let connected: TestResult = async {
        if started.status != NG_STATUS_OK {
            return Err("native instance did not start".into());
        }
        let published = timeout(
            Duration::from_secs(10),
            connection.wait_for(|state| state.phase.is_connected()),
        )
        .await??;
        assert!(Arc::ptr_eq(&published, &io.conn_state.latest.load()));
        Ok(())
    }
    .await;
    let delivery: TestResult = async {
        if connected.is_err() || started.status != NG_STATUS_OK {
            return Err("actual plugin did not connect".into());
        }
        let id = Uuid::from_u128(0xb0a1_2729_01c7_877f_c4a1_309f_a3b2_997c);
        let tick = DateTime::from_timestamp_millis(1_700_000_000_000).ok_or("invalid fixture time")?;
        let samples = [
            (42, "exact-counter", NGValue::UInt64(u64::MAX)),
            (43, "exact-binary64", NGValue::Float64(f64::from_bits(0x20fd_5db4_3a77_6693))),
            (44, "negative-zero", NGValue::Float64(-0.0)),
            (45, "exact-nan", NGValue::Float64(f64::from_bits(0x7ff8_0000_0023_4567))),
        ].into_iter().map(|(id, name, value)| PointSample::observed(id, Arc::from(name), value, tick))
            .collect();
        let mut request = DeliveryRequest {
            delivery_id: id,
            data: Arc::new(NorthwardData::Telemetry(TelemetryData::new(
                11,
                "abi-meter",
                samples,
            ))).into(),
            deadline: Instant::now(),
            max_payload_bytes: 8192,
            fencing: DeliveryFencing::initial(0),
        };
        assert!(matches!(
            NativeOperation::deliver(instance.clone(), operation(6), &request, 8192, async {true}).await,
            Err(FactoryError::Status(NG_STATUS_EXPIRED))
        ));
        request.deadline = Instant::now() + Duration::from_secs(8);
        assert!(matches!(
            NativeOperation::deliver(instance.clone(), operation(7), &request, 1, async {true}).await,
            Err(FactoryError::Status(NG_STATUS_RESOURCE_LIMIT))
        ));
        // SDK must still reject a zero app_instance_id across the real v3 C ABI boundary.
        assert!(matches!(
            NativeOperation::deliver(
                instance.clone(),
                operation(107),
                &request,
                original.limit(),
                async {true},
            ).await,
            Err(FactoryError::Status(NG_STATUS_INVALID_BUFFER))
        ));
        request.fencing = DeliveryFencing::initial(io.app_instance_id.get());
        assert!(matches!(
            NativeOperation::deliver(instance.clone(),NgOperationKey{id:9,generation:2},&request,original.limit(),async {true}).await,
            Err(FactoryError::Status(NG_STATUS_RESOURCE_RETIRED))
        ));
        assert!(matches!(
            NativeOperation::deliver(instance.clone(),operation(108),&request,original.limit(),async {false}).await,
            Err(FactoryError::Status(abi::NG_STATUS_CANCELLED))
        ));
        let waiting=NativeOperation::deliver(instance.clone(),operation(8),&request,original.limit(),async {true}).await?;
        drop(request);
        tokio::select! {
            early = waiting.outcome() => {
                if tight_store {
                    assert_eq!(early.status, NG_STATUS_DELIVERY_DISCONNECTED, "{early:?}");
                    assert!(early.confirmation.is_none());
                    let quota = extension.quota_snapshot();
                    let refusal = quota.recent_refusals.last().ok_or("missing original storage refusal")?;
                    let requested = refusal.requested.ok_or("missing requested bytes")?.0;
                    let limit = refusal.limit.ok_or("missing storage limit")?.0;
                    assert!(requested > limit);
                    println!("OBSERVED_NATIVE_STORAGE_REFUSAL\t{checksum}\t{:?}\t{requested}\t{limit}", refusal.reason);
                    return Ok(());
                }
                let detail = early.detail.as_deref().and_then(|value| str::from_utf8(value).ok());
                return Err(format!("native wait completed before PUBLISH: {early:?}, {detail:?}, state={:?}", io.conn_state.latest.load()).into());
            }
            observed = timeout(Duration::from_secs(5), async {
                while !peer_observed.is_file() {
                    time::sleep(Duration::from_millis(5)).await;
                }
            }) => observed.map_err(|_| format!("peer never observed PUBLISH: {:?}", io.conn_state.latest.load()))?,
        }
        assert!(!tight_store, "the tight store should refuse its real persistent checkpoint");
        assert!(timeout(Duration::from_millis(150), waiting.outcome()).await.is_err());
        fs::write(&peer_release, b"release\n")?;
        let delivered = timeout(Duration::from_secs(5), waiting.outcome()).await?;
        assert_eq!(delivered.status, NG_STATUS_OK, "{delivered:?}");
        assert_eq!(delivered.confirmation, Some(DeliveryReceipt {
            delivery_id: id,
            confirmation: DeliveryConfirmation::BrokerAcknowledged,
        }));
        assert!(delivered.object.is_none());
        // Re-observing a terminal operation cannot enqueue or deliver again.
        let repeated=timeout(Duration::from_secs(1),waiting.outcome()).await?;
        assert_eq!(repeated.confirmation,delivered.confirmation);
        drop(waiting);
        let quota = extension.quota_snapshot();
        assert_eq!(quota.refusals_total.0, 0);
        assert!(quota.successful_handoffs.0 > 2);
        println!("OBSERVED_NATIVE_DELIVERY\t{checksum}\t{id}\tretained-before-puback\tbroker-acknowledged\tstale-delivery-refused\treceipt-repeat-read-only\texpired-and-capacity-refused");
        Ok(())
    }.await;
    // SAFETY: The same retained instance now joins its actual plugin shutdown.
    let stop = unsafe {
        NativeOperation::northward_lifecycle(instance.clone(), operation(12), LifecycleAction::Stop)
    }?;
    let stopped = timeout(Duration::from_secs(12), stop.outcome()).await?;
    drop(stop);
    assert_eq!(stopped.status, NG_STATUS_OK, "{stopped:?}");
    assert_eq!(started.status, NG_STATUS_OK, "{started:?}");
    connected?;
    // SAFETY: Repeated shutdown observes the same original stopped owner.
    let repeat = unsafe {
        NativeOperation::northward_lifecycle(instance.clone(), operation(13), LifecycleAction::Stop)
    }?;
    let repeated = timeout(Duration::from_secs(2), repeat.outcome()).await?;
    assert_eq!(repeated.status, NG_STATUS_OK, "{repeated:?}");
    drop(repeat);
    drop(instance);
    let deadline = Instant::now() + Duration::from_secs(10);
    images.retire_log_producers(deadline.into()).await?;
    time::timeout_at(deadline.into(), async {
        while !provider.drained() {
            task::yield_now().await;
        }
    })
    .await?;
    extension.shutdown().await?;
    store_fixture.repository.close().await?;
    delivery?;
    println!("OBSERVED_NATIVE_LIFECYCLE\t{checksum}\tstale-generation-refused\tconnected-through-host-observer\tactual-stop\trepeated-stop\toriginal-credit-drained");
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires the separately built ThingsBoard image and independent MQTT peer"]
async fn actual_core_northward_app_records_only_the_native_puback_and_joins_shutdown() -> TestResult
{
    core_delivery(DeliveryCase::Confirmation).await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires the separately built ThingsBoard image and an isolated held-PUBACK relay"]
async fn actual_core_pending_loss_under_original_puback() -> TestResult {
    core_delivery(DeliveryCase::Loss).await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires the separately built ThingsBoard image and the original QoS1 relay"]
async fn actual_core_oversized_prefix_yields_to_a_smaller_sibling() -> TestResult {
    core_delivery(DeliveryCase::Oversized).await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires a separately built ThingsBoard image and an isolated held-PUBACK relay"]
async fn actual_core_ledger_contention_preserves_a_single_native_attempt() -> TestResult {
    core_delivery(DeliveryCase::Contention).await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires a separately built ThingsBoard image and an isolated held-PUBACK relay"]
async fn actual_core_shutdown_waits_for_original_native_puback() -> TestResult {
    core_delivery(DeliveryCase::ShutdownAfterPublish).await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires a separately built ThingsBoard image and an isolated held-PUBACK relay"]
async fn actual_core_shutdown_withdraws_only_the_unissued_revision() -> TestResult {
    core_delivery(DeliveryCase::ShutdownBeforeAdmission).await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires a separately built ThingsBoard image and an isolated held-PUBACK relay"]
async fn actual_core_retained_pair_splits_around_the_connection_image() -> TestResult {
    core_delivery(DeliveryCase::RetainedPair).await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires a separately built ThingsBoard image and an isolated held-PUBACK relay"]
async fn actual_core_retained_singleton_resumes_on_disconnect_without_a_new_sample() -> TestResult {
    core_delivery(DeliveryCase::RetainedSingleton).await
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum DeliveryCase {
    Confirmation,
    Contention,
    ShutdownAfterPublish,
    ShutdownBeforeAdmission,
    RetainedPair,
    RetainedSingleton,
    Loss,
    Oversized,
}

async fn core_delivery(case: DeliveryCase) -> TestResult {
    let image =
        PathBuf::from(env::var_os("NG_TEST_THINGSBOARD_IMAGE").ok_or("missing ThingsBoard image")?);
    let port: u16 = env::var("NG_TEST_THINGSBOARD_MQTT_PORT")?.parse()?;
    let seen =
        PathBuf::from(env::var_os("NG_TEST_MQTT_PUBLISH_SEEN").ok_or("missing peer signal")?);
    let release = PathBuf::from(
        env::var_os("NG_TEST_MQTT_RELEASE_PUBACK").ok_or("missing acknowledgement signal")?,
    );
    let fixture = Fixture::with_original_runtime(ByteBudget::try_new(128 * 1024 * 1024)?).await?;
    let original = &fixture.original_runtime;
    let file_size = image.metadata()?.len();
    let images = NativeImageRegistry::process(
        NativeImageLimits {
            max_images: 1,
            max_total_bytes: file_size,
            max_image_bytes: file_size,
            max_concurrent_loads: 1,
        },
        &ProcessMemory::from(original.clone()),
        Default::default(),
        &RuntimePaths::capture(".").expect("absolute test installation root"),
    )?;
    let probe = images.probe_plugin(&image, SourceType::BuiltIn).await?;
    let checksum = probe.checksum.clone();
    let plugin_id = fixture
        .repository()
        .plugin_registrations()
        .register(NewPlugin {
            name: probe.name,
            description: probe.description,
            plugin_type: probe.plugin_type,
            source: SourceType::BuiltIn,
            version: probe.version,
            boot_contract: probe.boot_contract,
            sdk_version: probe.sdk_version,
            os_type: probe.os_type.into(),
            os_arch: probe.os_arch.into(),
            size: probe.size,
            path: image.to_string_lossy().into_owned(),
            checksum: probe.checksum,
            metadata: serde_json::to_value(probe.metadata)?,
        })
        .await?;
    let plugins = Arc::new(DashMap::new());
    let loader = NorthwardLoader::new(
        Arc::clone(&plugins),
        images,
        Handle::current(),
        LogControlRuntime::new(LoggingControl::default().into()),
    );
    let artifact = fixture
        .repository()
        .plugin_artifacts()
        .artifact(plugin_id)
        .await?
        .ok_or("installed plugin artifact missing")?;
    assert_eq!(
        loader
            .load_library(&image, plugin_id, &artifact)
            .await?
            .checksum,
        checksum
    );

    let metrics = Arc::new(NGMetricsHub::new()?);
    let southward = Arc::new(NGSouthwardManager::new(
        Arc::new(DashMap::new()),
        Arc::clone(&metrics),
        Arc::new(Southward::default()),
        Arc::new(revocation::Unavailable),
        Arc::new(engineering::Unavailable),
        original.clone().into(),
        Handle::current(),
    )?);
    let manager = NGNorthwardManager::new(
        plugins,
        Arc::clone(&metrics),
        southward,
        fixture.repository().app_extensions(),
        Handle::current(),
        ExtensionStoreSettings::default(),
    )?;
    manager.extension_store_hub.start(&startup()?).await?;
    let (sender, _receiver) = bounded(&metrics, "core-native-thingsboard-events", 4)?;
    let events = Arc::new(NorthwardEventsBus::new(sender, &Northward::default())?);
    let activation = fixture.repository().app_configuration_store().create(NewApp {
        plugin_id,
        name: "original-core-app".into(),
        description: None,
        config: serde_json::json!({
            "connection": {"mode": "token", "host": "127.0.0.1", "port": port, "access_token": "fixture-only"},
            "communication": {"qos": 1}
        }),
        retry_policy: RetryPolicy::default(),
        queue_policy:if matches!(case, DeliveryCase::Oversized | DeliveryCase::RetainedPair | DeliveryCase::RetainedSingleton){
            QueuePolicy{delivery_max_in_flight:2,delivery_max_payload_bytes:65536,latest_max_bytes:264*1024,delivery_retry_ms:20,..QueuePolicy::default()}
        }else{QueuePolicy::default()},
    }).await?;
    assert_eq!(activation.revision, 1);
    assert_eq!(activation.status, Status::Enabled);
    manager
        .validate_app_config_transition(
            activation.plugin_id,
            None,
            &activation.config,
            Some(Instant::now() + Duration::from_secs(5)),
        )
        .await?;
    manager
        .create_app_with_policy(
            &activation,
            None,
            events,
            CancellationToken::new(),
            StartPolicy::SyncWaitConnected { timeout_ms: 6000 },
        )
        .await?;
    let actor = manager
        .get_app(activation.id)
        .ok_or("original app actor was not installed")?;
    let delivery: TestResult = async {
        if matches!(case, DeliveryCase::RetainedPair | DeliveryCase::RetainedSingleton) {
            return native_retained_delivery(&manager, activation.id, case, &seen, &release).await;
        }
        let tick =
            DateTime::from_timestamp_millis(1_700_000_000_000).ok_or("invalid fixture time")?;
        let counter = matches!(case, DeliveryCase::Contention | DeliveryCase::ShutdownAfterPublish | DeliveryCase::ShutdownBeforeAdmission);
        let samples:Vec<_>=if counter {
            vec![(PointSample::observed(51,Arc::from("counter"),NGValue::Int16(31673),tick),1,0)]
        }else if case==DeliveryCase::Oversized {
            [(42,"first",12*1024),(43,"second",1024)].into_iter().map(|(id,key,size)|(
                PointSample::observed(id,Arc::from(key),NGValue::String(Arc::from("x".repeat(size))),tick),1,0
            )).collect()
        }else{ [
            (42, "exact-counter", NGValue::UInt64(u64::MAX)),
            (
                43,
                "exact-binary64",
                NGValue::Float64(f64::from_bits(0x20fd_5db4_3a77_6693)),
            ),
            (44, "negative-zero", NGValue::Float64(-0.0)),
            (
                45,
                "exact-nan",
                NGValue::Float64(f64::from_bits(0x7ff8_0000_0023_4567)),
            ),
        ]
        .into_iter()
        .map(|(id, key, value)| (PointSample::observed(id, Arc::from(key), value, tick), 1, 0))
        .collect()};
        let batch = CanonicalSampleBatch::from_test_parts(
            if counter {1}else{11},
            if counter {"abi-counter"}else{"abi-meter"},
            tick,
            SnapshotScope::Telemetry,
            HashMap::new(),
            samples,
        )
        .map_err(|msg| msg.to_string())?;
        if case==DeliveryCase::Contention {
            let (source,actual)=capture_observations(&manager,activation.id,&batch)?;
            let _source=source.ok_or("source already installed")?;
            return actor.verify_contended_delivery(&manager,&actual,&seen,&release).await;
        }
        let source = submit_observations(&manager, activation.id, &batch,case!=DeliveryCase::Oversized)?
            .ok_or("source already installed")?;
        let pending = timeout(Duration::from_secs(6), async {
            loop {
                if seen.is_file() {
                    if let Some(snapshot) = actor.queue_quota_snapshot() {
                        return snapshot;
                    }
                }
                time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .map_err(|error| {
            format!(
                "independent peer did not see the application payload: {error}, state {:?}",
                actor.get_connection_state()
            )
        })?;
        let terminal = async {
            loop {
                if let Some(snapshot) = actor.queue_quota_snapshot() {
                    if snapshot.progress.completions.broker_acknowledged.0 > 0 {
                        return snapshot;
                    }
                }
                time::sleep(Duration::from_millis(5)).await;
            }
        };
        assert!(pending.progress.has_pending_work);
        assert_eq!(pending.progress.completions.broker_acknowledged.0, 0);
        let issued = if counter {
            let attempt = actor.selected_sample(1, 51, 1, NGValue::Int16(31673))?;
            assert!(!attempt.is_nil());
            let packet = u16::from_be_bytes(tokio_fs::read(&seen).await?.try_into().map_err(|_| "held packet")?);
            assert_ne!(packet, 0);
            Some(attempt)
        } else {
            None
        };
        assert!(timeout(Duration::from_millis(150), terminal).await.is_err());
        if case == DeliveryCase::ShutdownAfterPublish {
            let packet = u16::from_be_bytes(tokio_fs::read(&seen).await?.try_into().map_err(|_| "missing original packet")?);
            assert_ne!(packet,0);
            let stop = manager.shutdown(TimeInstant::now() + Duration::from_secs(6));
            tokio::pin!(stop);
            tokio::select! {
                early = &mut stop => return Err(format!("shutdown returned before PUBACK: {early:?}").into()),
                ready = timeout(Duration::from_secs(2), async {
                    while manager.router.permits(activation.id, 1) || actor.delivery_drain().captured != 1 {
                        time::sleep(Duration::from_millis(5)).await;
                    }
                }) => ready?,
            }
            assert!(timeout(Duration::from_millis(150), &mut stop).await.is_err());
            let waiting = actor.delivery_drain();
            assert_eq!(waiting.captured, 1);
            assert_eq!(waiting.broker_acknowledged, 0);
            tokio_fs::write(&release, b"release\n").await?;
            stop.await?;
            let retired = actor.delivery_drain();
            assert_eq!(retired.captured, 1);
            assert_eq!(retired.broker_acknowledged, 1);
            assert_eq!(retired.unconfirmed, 0);
            assert_eq!(manager.delivery_drain(), Some(retired));
            assert!(manager.get_app(activation.id).is_none());
            return Ok(());
        }
        if case==DeliveryCase::Oversized {
            assert_eq!(pending.retention.ordinary_bytes.limit.0,8192);
            assert_eq!(pending.retention.refusals.ordinary_retained_bytes.0,1);
            tokio_fs::write(&release,b"release\n").await?;
            timeout(Duration::from_secs(3),async{
                loop {
                    if actor.queue_quota_snapshot().is_some_and(|view|view.progress.completions.broker_acknowledged.0>=1){break;}
                    time::sleep(Duration::from_millis(5)).await;
                }
            }).await?;
            time::sleep(Duration::from_millis(100)).await;
            let refused=actor.queue_quota_snapshot().ok_or("quota")?;
            assert_eq!(refused.progress.completions.broker_acknowledged.0,1);
            assert!(refused.progress.has_pending_work);
            assert!(refused.progress.no_progress_age_ms.is_some());
            let replacement=CanonicalSampleBatch::from_test_parts(11,"abi-meter",tick,SnapshotScope::Telemetry,HashMap::new(),vec![(
                PointSample::observed(42,Arc::from("first"),NGValue::String(Arc::from("restored")),tick),2,0)])?;
            assert!(submit_observations(&manager,activation.id,&replacement,true)?.is_none());
            let settled=timeout(Duration::from_secs(4),async{
                loop {
                    if let Some(view)=actor.queue_quota_snapshot(){
                        if !view.progress.has_pending_work {break view;}
                    }
                    time::sleep(Duration::from_millis(5)).await;
                }
            }).await?;
            assert_eq!(settled.progress.completions.broker_acknowledged.0,2);
            assert_eq!(settled.retention.refusals.ordinary_retained_bytes.0,1);
            return Ok(());
        }
        if case==DeliveryCase::Loss {
            let south = &manager.southward_manager;
            let ingress = south
                .get_channel(1)
                .map(|channel| Arc::clone(&channel.ingress))
                .ok_or("missing source")?;
            let next = CanonicalSampleBatch::from_test_parts(
                11,
                "abi-meter",
                tick,
                SnapshotScope::Telemetry,
                HashMap::new(),
                vec![(
                    PointSample::observed(
                        42,
                        Arc::from("exact-counter"),
                        NGValue::UInt64(u64::MAX - 1),
                        tick,
                    ),
                    2,
                    0,
                )],
            )?;
            assert!(submit_observations(&manager, activation.id, &next,true)?.is_none());
            let store = ingress.require_state_store()?;
            let before = store.load_full();
            let _ = source.bus.take_lifecycle_dirty();
            let pump = Forwarder::new();
            let failure = CancellationToken::new();
            let tasks = ProcessTasks::new(
                original,
                Handle::current(),
                Uuid::new_v4(),
                8,
                failure.clone().into(),
            )?;
            pump.start(
                &tasks,
                Arc::clone(&manager),
                Arc::clone(south),
                Arc::clone(&source.bus),
            )
            .await?;
            let registry = tasks.registry.clone();
            let supervisor = tokio::spawn(async move { registry.drive().await });
            let pin = source
                .memory
                .reserve(source.memory.limit() - source.memory.used_bytes())
                .ok_or("pin")?;
            assert!(store
                .apply_freshness_where(Freshness::Stale, Utc::now(), |slot| slot.meta.point_id
                    == 42)
                .is_err());
            assert!(store.has_pending_loss());
            tokio_fs::write(&release, b"release\n").await?;
            time::sleep(Duration::from_millis(260)).await;
            let retained = actor.queue_quota_snapshot().ok_or("ledger")?;
            assert_eq!(retained.progress.completions.broker_acknowledged.0, 1);
            assert!(retained.progress.has_pending_work);
            assert!(store.has_pending_loss());
            drop(pin);
            let terminal = timeout(Duration::from_secs(5), async {
                loop {
                    if let Some(view) = actor.queue_quota_snapshot() {
                        if !view.progress.has_pending_work
                            && view.progress.completions.broker_acknowledged.0 >= 2
                        {
                            break view;
                        }
                    }
                    time::sleep(Duration::from_millis(5)).await;
                }
            })
            .await;
            let end = pump.finish().await;
            tasks.registry.close();
            timeout(Duration::from_secs(3), supervisor).await???;
            end?;
            assert!(pump.watermark().await.is_some());
            assert!(!failure.is_cancelled());
            assert_eq!(terminal?.progress.completions.broker_acknowledged.0, 2);
            assert!(!store.has_pending_loss());
            assert_eq!(
                before
                    .slot_by_point_id(42)
                    .ok_or("old")?
                    .slot
                    .flags
                    .freshness(),
                Freshness::Current
            );
            assert_eq!(
                store
                    .load()
                    .slot_by_point_id(42)
                    .ok_or("new")?
                    .slot
                    .flags
                    .freshness(),
                Freshness::Stale
            );
            return Ok(());
        }
        tokio_fs::write(&release, b"release\n").await?;
        let confirmed = timeout(Duration::from_secs(5), async {
            loop {
                if let Some(snapshot) = actor.queue_quota_snapshot() {
                    if snapshot.progress.completions.broker_acknowledged.0 == 1 {
                        return snapshot;
                    }
                }
                time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await?;
        assert!(!confirmed.progress.has_pending_work);
        assert!(confirmed.connected);
        assert_eq!(confirmed.configuration_revision.0, 1);
        if case == DeliveryCase::ShutdownBeforeAdmission {
            let second = CanonicalSampleBatch::from_test_parts(
                1, "abi-counter", tick, SnapshotScope::Telemetry, HashMap::new(),
                vec![(PointSample::observed(51, Arc::from("counter"), NGValue::Int16(31674), tick), 2, 0)],
            )?;
            let (installed, actual) = capture_observations(&manager, activation.id, &second)?;
            assert!(installed.is_none());
            let withdrawn = actor.stop_before_admission(&manager, &actual).await?;
            assert!(!withdrawn.is_nil());
            assert_ne!(withdrawn, issued.ok_or("missing acknowledged counter attempt")?);
        }
        Ok(())
    }
    .await;
    if delivery.is_err() && seen.is_file() && !release.exists() {
        tokio_fs::write(&release, b"release\n").await?;
    }
    if manager.delivery_drain().is_none() {
        manager.stop_and_remove_app(activation.id).await?;
        manager
            .shutdown(TimeInstant::now() + Duration::from_secs(2))
            .await?;
    }
    assert!(manager.get_app(activation.id).is_none());
    assert_eq!(actor.state(), AppActorState::Stopped);
    actor.stop(None).await?;
    drop(actor);
    fixture.service.stop().await?;
    delivery?;
    if case != DeliveryCase::Confirmation {
        return Ok(());
    }
    println!("OBSERVED_CORE_THINGSBOARD_C_ABI\t{checksum}\t{}\t1\tregistered-persisted-image-and-app\tzero-before-puback\tone-after-puback\tjoined-stop-and-repeated-stop", activation.id);
    Ok(())
}

/// Use a confirmed lifecycle image and real source revisions. The peer holds
/// only telemetry ACKs, so the connection's retained cost is independent.
async fn native_retained_delivery(
    manager: &NGNorthwardManager,
    app: i32,
    case: DeliveryCase,
    seen: &Path,
    release: &Path,
) -> TestResult {
    let actor = manager.get_app(app).ok_or("missing retention actor")?;
    let single = case == DeliveryCase::RetainedSingleton;
    let sizes: &[usize] = if single { &[7893] } else { &[4050, 4050] };
    let mut points: Vec<Arc<dyn RuntimePoint>> = Vec::new();
    for (offset, _) in sizes.iter().enumerate() {
        let id = 42 + i32::try_from(offset)?;
        points.push(Arc::new(Step3FixturePoint {
            id,
            device_id: 11,
            key: Arc::from(format!("retained-{id}")),
            kind: DataType::String,
            transform: Transform::default(),
        }));
    }
    let source = DeliverySource {
        device: Arc::new(Step3FixtureDevice {
            id: 11,
            name: Arc::from("retained-meter"),
        }),
        points,
        bus: Arc::new(SouthwardDataBus::default()),
        memory: ByteBudget::try_new(ByteBudget::control_bytes()? + 1024 * 1024)?,
    };
    let south = &manager.southward_manager;
    let (ingress, _observer, device_key) = source.activate(south, 1)?;
    let generation = ingress.generation()?;
    let tick = DateTime::from_timestamp_millis(1_700_000_000_000).ok_or("timestamp")?;
    let publish = |widths: &[usize], fill: &str| -> TestResult<Arc<CanonicalSampleBatch>> {
        let mut samples = Vec::new();
        for (index, width) in widths.iter().enumerate() {
            let id = 42 + i32::try_from(index)?;
            samples.push(PointSample::observed(
                id,
                Arc::from(format!("retained-{id}")),
                NGValue::String(Arc::from(fill.repeat(*width))),
                tick,
            ));
        }
        let receipt = ingress.accept(
            generation,
            &[NorthwardData::Telemetry(TelemetryData::new_with_ts(
                11,
                "retained-meter",
                tick,
                samples,
            ))],
        )?;
        assert_eq!(receipt.accepted_samples, widths.len());
        let mut batches = south.take_pending_canonical_batches();
        assert_eq!(batches.len(), 1);
        let batch = batches.pop().ok_or("missing retained input")?;
        assert_eq!(batch.entries.len(), widths.len());
        Ok(batch)
    };
    // Size the fixture from serialized envelopes before exposing this device.
    let mut widths = vec![0; sizes.len()];
    let mut actual = publish(&widths, "x")?;
    // Fractional timestamps may change serialized width. Only adjust private
    // input padding before admission. The independent target sizes stay fixed.
    for (step, next_fill) in ["x", "y", "x", "y"].into_iter().enumerate() {
        let mut exact = true;
        for ((entry, size), width) in actual.entries.iter().zip(sizes).zip(&mut widths) {
            let len = serde_json::to_vec(&entry.build_envelope(vec![entry.sample.clone()]))?.len();
            exact &= len == *size;
            let overhead = len.checked_sub(*width).ok_or("bad padding")?;
            *width = size.checked_sub(overhead).ok_or("invalid envelope size")?;
        }
        if exact {
            break;
        }
        actual = publish(&widths, next_fill)?;
        assert!(actual
            .entries
            .iter()
            .all(|entry| entry.token.semantic == 2 + step as u64));
    }
    for (entry, size) in actual.entries.iter().zip(sizes) {
        assert_eq!(
            serde_json::to_vec(&entry.build_envelope(vec![entry.sample.clone()]))?.len(),
            *size
        );
        assert_eq!(entry.encoded_bytes(), *size);
    }
    manager.router.update(SubscriptionInfo::new(
        &manager.allocation_budget,
        app,
        false,
        Some(&[9, 11]),
        0,
    )?)?;
    let route = manager.router.app_route_generation(app);
    actor.sync_route_generation(route)?;
    let image = |name| {
        NorthwardData::DeviceConnected(DeviceConnectedData {
            device_id: 9,
            device_name: name,
            device_type: "meter".into(),
        })
    };
    let prefix = serde_json::to_vec(&image(String::new()))?.len();
    let name = "a".repeat(300usize.checked_sub(prefix).ok_or("connection too large")?);
    let connected = image(name.clone());
    assert_eq!(serde_json::to_vec(&connected)?.len(), 300);
    assert!(actor.try_send_data_immediate(Arc::new(connected))?);
    let initial = timeout(Duration::from_secs(5), async {
        loop {
            if let Some(q) = actor.queue_quota_snapshot() {
                if q.progress.completions.broker_acknowledged.0 == 1 {
                    break q;
                }
            }
            time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await?;
    assert_eq!(initial.retention.ordinary_bytes.limit.0, 8192);
    assert_eq!(initial.retention.ordinary_bytes.used.0, 300);
    actor.record_announcement(11, device_key, Some(generation), route)?;
    if single {
        timeout(Duration::from_secs(2), async {
            while !actor.queue_quota_snapshot().is_some_and(|q| {
                q.retention.refusals.ordinary_retained_bytes.0 == 1 && q.progress.has_pending_work
            }) {
                time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await?;
        time::sleep(Duration::from_millis(100)).await;
        assert!(!seen.exists());
        assert!(
            actor.try_send_data_immediate(Arc::new(NorthwardData::DeviceDisconnected(
                DeviceDisconnectedData {
                    device_id: 9,
                    device_name: name,
                    device_type: "meter".into()
                },
            )))?
        );
    }
    timeout(Duration::from_secs(4), async {
        while !seen.is_file() {
            time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await?;
    let packet = u16::from_be_bytes(
        tokio_fs::read(seen)
            .await?
            .try_into()
            .map_err(|_| "packet")?,
    );
    assert_ne!(packet, 0);
    let before_ack = if single { 2 } else { 1 };
    let held = timeout(Duration::from_secs(2), async {
        loop {
            if let Some(q) = actor.queue_quota_snapshot() {
                if q.progress.completions.broker_acknowledged.0 >= before_ack {
                    break q;
                }
            }
            time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await?;
    assert!(held.progress.has_pending_work);
    assert_eq!(held.progress.completions.broker_acknowledged.0, before_ack);
    tokio_fs::write(release, b"release\n").await?;
    let complete = timeout(Duration::from_secs(5), async {
        loop {
            if let Some(q) = actor.queue_quota_snapshot() {
                if !q.progress.has_pending_work {
                    break q;
                }
            }
            time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await?;
    assert_eq!(complete.progress.completions.broker_acknowledged.0, 3);
    assert!(complete.retention.ordinary_bytes.peak.0 <= 8192);
    assert_eq!(
        complete.retention.ordinary_bytes.used.0,
        if single { 7893 } else { 4350 }
    );
    manager.remove_subscription(app);
    assert!(manager.router.app_route_generation(app) > route);
    assert!(!manager.router.permits(app, 9));
    assert!(!manager.router.permits(app, 11));
    timeout(Duration::from_secs(1), async {
        while !actor.queue_quota_snapshot().is_some_and(|q| {
            q.retention.ordinary_bytes.used.0 == 0
                && q.retention.latest_slots.used.0 == 0
                && !q.progress.has_pending_work
        }) {
            time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires the separately built v3 ThingsBoard cdylib and independent MQTT broker/relay"]
async fn actual_v3_northward_real_delivery_lifecycle_telemetry_and_stale_session_fencing(
) -> TestResult {
    let image =
        PathBuf::from(env::var_os("NG_TEST_THINGSBOARD_IMAGE").ok_or("missing ThingsBoard image")?);
    let port: u16 = env::var("NG_TEST_THINGSBOARD_MQTT_PORT")?.parse()?;
    let seen1 = PathBuf::from(
        env::var_os("NG_V3_MQTT_SEEN_1").ok_or("missing telemetry #1 observation path")?,
    );
    let release1 = PathBuf::from(
        env::var_os("NG_V3_MQTT_RELEASE_1").ok_or("missing telemetry #1 release path")?,
    );
    let seen2 = PathBuf::from(
        env::var_os("NG_V3_MQTT_SEEN_2").ok_or("missing telemetry #2 observation path")?,
    );
    let release2 = PathBuf::from(
        env::var_os("NG_V3_MQTT_RELEASE_2").ok_or("missing telemetry #2 release path")?,
    );
    let seen3 = PathBuf::from(
        env::var_os("NG_V3_MQTT_SEEN_3").ok_or("missing telemetry #3 observation path")?,
    );
    let release3 = PathBuf::from(
        env::var_os("NG_V3_MQTT_RELEASE_3").ok_or("missing telemetry #3 release path")?,
    );

    let fixture = Fixture::with_original_runtime(ByteBudget::try_new(128 * 1024 * 1024)?).await?;
    let original = &fixture.original_runtime;
    let file_size = image.metadata()?.len();
    let images = NativeImageRegistry::process(
        NativeImageLimits {
            max_images: 1,
            max_total_bytes: file_size,
            max_image_bytes: file_size,
            max_concurrent_loads: 1,
        },
        &ProcessMemory::from(original.clone()),
        Default::default(),
        &RuntimePaths::capture(".").expect("absolute test installation root"),
    )?;
    let probe = images.probe_plugin(&image, SourceType::BuiltIn).await?;
    let checksum = probe.checksum.clone();
    let plugin_id = fixture
        .repository()
        .plugin_registrations()
        .register(NewPlugin {
            name: probe.name,
            description: probe.description,
            plugin_type: probe.plugin_type,
            source: SourceType::BuiltIn,
            version: probe.version,
            boot_contract: probe.boot_contract,
            sdk_version: probe.sdk_version,
            os_type: probe.os_type.into(),
            os_arch: probe.os_arch.into(),
            size: probe.size,
            path: image.to_string_lossy().into_owned(),
            checksum: probe.checksum,
            metadata: serde_json::to_value(probe.metadata)?,
        })
        .await?;
    let plugins = Arc::new(DashMap::new());
    let loader = NorthwardLoader::new(
        Arc::clone(&plugins),
        images,
        Handle::current(),
        LogControlRuntime::new(LoggingControl::default().into()),
    );
    let artifact = fixture
        .repository()
        .plugin_artifacts()
        .artifact(plugin_id)
        .await?
        .ok_or("installed plugin artifact missing")?;
    assert_eq!(
        loader
            .load_library(&image, plugin_id, &artifact)
            .await?
            .checksum,
        checksum
    );

    let metrics = Arc::new(NGMetricsHub::new()?);
    let southward = Arc::new(NGSouthwardManager::new(
        Arc::new(DashMap::new()),
        Arc::clone(&metrics),
        Arc::new(Southward::default()),
        Arc::new(revocation::Unavailable),
        Arc::new(engineering::Unavailable),
        original.clone().into(),
        Handle::current(),
    )?);
    let manager = NGNorthwardManager::new(
        plugins,
        Arc::clone(&metrics),
        southward,
        fixture.repository().app_extensions(),
        Handle::current(),
        ExtensionStoreSettings::default(),
    )?;
    manager.extension_store_hub.start(&startup()?).await?;
    let (sender, _receiver) = bounded(&metrics, "core-native-v3-events", 4)?;
    let events = Arc::new(NorthwardEventsBus::new(sender, &Northward::default())?);
    let queue_policy = QueuePolicy {
        delivery_max_in_flight: 4,
        ..QueuePolicy::default()
    };
    let activation = fixture
        .repository()
        .app_configuration_store()
        .create(NewApp {
            plugin_id,
            name: "v3-real-delivery-app".into(),
            description: None,
            config: serde_json::json!({
                "connection": {"mode": "token", "host": "127.0.0.1", "port": port, "access_token": "v3-real-token"},
                "communication": {"qos": 1}
            }),
            retry_policy: RetryPolicy::default(),
            queue_policy,
        })
        .await?;
    manager
        .create_app_with_policy(
            &activation,
            None,
            events,
            CancellationToken::new(),
            StartPolicy::SyncWaitConnected { timeout_ms: 8000 },
        )
        .await?;
    // The lifecycle event is issued before the first telemetry sample.
    // Establish its exact route now, before the asynchronous connection gate.
    manager
        .update_subscription(SubscriptionInfo::new(
            original,
            activation.id,
            false,
            Some(&[101]),
            0,
        )?)
        .await?;
    assert!(manager.router.permits(activation.id, 101));
    let actor = manager
        .get_app(activation.id)
        .ok_or("v3 app actor was not installed")?;
    let app_instance_id = actor.app_instance_id().get();
    assert!(app_instance_id > 0);

    let delivery: TestResult = async {
        // 1. Send DeviceConnected lifecycle message via normal entry and wait for broker ACK.
        assert!(
            actor
                .send_data(Arc::new(NorthwardData::DeviceConnected(
                    DeviceConnectedData {
                        device_id: 101,
                        device_name: "v3-meter-01".into(),
                        device_type: "smart-meter".into(),
                    }
                )))
                .await?
        );
        timeout(Duration::from_secs(5), async {
            loop {
                if let Some(view) = actor.queue_quota_snapshot() {
                    if !view.progress.has_pending_work
                        && view.progress.completions.broker_acknowledged.0 == 1
                    {
                        break;
                    }
                }
                time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .map_err(|_| "DeviceConnected lifecycle message was not broker-acknowledged")?;

        // 2. Send known Telemetry sample (revision 1, active_power = 42195) with PUBACK #1 held.
        let tick1 = DateTime::from_timestamp_millis(1_700_000_010_000).ok_or("invalid time")?;
        let make_telemetry = |revision: u64, value: i64, ts| {
            CanonicalSampleBatch::from_test_parts(
                101,
                "v3-meter-01",
                ts,
                SnapshotScope::Telemetry,
                HashMap::new(),
                vec![(
                    PointSample::observed(
                        501,
                        Arc::from("active_power"),
                        NGValue::Int64(value),
                        ts,
                    ),
                    revision,
                    0,
                )],
            )
            .expect("valid canonical telemetry batch")
        };
        submit_observations(
            &manager,
            activation.id,
            &make_telemetry(1, 42_195, tick1),
            true,
        )?;
        timeout(Duration::from_secs(6), async {
            while !seen1.is_file() {
                time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .map_err(|_| "independent relay never saw telemetry PUBLISH #1")?;
        let pending1 = actor
            .queue_quota_snapshot()
            .ok_or("missing quota snapshot before PUBACK #1")?;
        assert!(pending1.progress.has_pending_work);
        assert_eq!(pending1.progress.completions.broker_acknowledged.0, 1);

        tokio_fs::write(&release1, b"release-1\n").await?;
        timeout(Duration::from_secs(5), async {
            loop {
                if let Some(view) = actor.queue_quota_snapshot() {
                    if !view.progress.has_pending_work
                        && view.progress.completions.broker_acknowledged.0 == 2
                    {
                        break;
                    }
                }
                time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .map_err(|_| "host did not record telemetry #1 completion after PUBACK #1")?;

        // 3. Submit revision 2 (99001) on session 1 with PUBACK #2 held, then advance to session 2
        //    and submit revision 3 (99002) with PUBACK #3 held.
        let tick2 = DateTime::from_timestamp_millis(1_700_000_020_000).ok_or("invalid time")?;
        submit_observations(
            &manager,
            activation.id,
            &make_telemetry(2, 99_001, tick2),
            true,
        )?;
        timeout(Duration::from_secs(6), async {
            while !seen2.is_file() {
                time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .map_err(|_| "independent relay never saw telemetry PUBLISH #2")?;

        let held = actor.selected_sample(101, 501, 2, NGValue::Int64(99_001))?;
        let mut sessions = actor.conn_state.subscribe_session();
        let initial = sessions.borrow().active.ok_or("no original session")?;
        let tick3 = DateTime::from_timestamp_millis(1_700_000_030_000).ok_or("invalid time")?;
        submit_observations(
            &manager,
            activation.id,
            &make_telemetry(3, 99_002, tick3),
            true,
        )?;

        // An updated value cannot take the point away from the issued ticket.
        assert_eq!(actor.selected_sample(101, 501, 2, NGValue::Int64(99_001))?, held);
        assert!(!seen3.exists(), "new value overtook an unsettled delivery");
        let original = tokio_fs::read(&seen2).await?;
        assert_eq!(original.len(), 2);
        assert_ne!(original, [0, 0]);

        // Only the relay can disconnect the transport. Wait for the actual
        // supervisor to publish its next connected generation to both ends.
        tokio_fs::write(release2.with_extension("disconnect"), &original).await?;
        timeout(Duration::from_secs(6), async {
            let next = sessions
                .wait_for(|state| state.active.is_some_and(|generation| generation != initial))
                .await?
                .active;
            assert_eq!(next, initial.checked_next());
            while !seen3.is_file() {
                time::sleep(Duration::from_millis(5)).await;
            }
            TestResult::Ok(())
        })
        .await
        .map_err(|_| "the broker did not see revision 3 on a new session")??;
        let selected = actor.selected_sample(101, 501, 3, NGValue::Int64(99_002))?;
        assert_ne!(selected, held);
        let acks_before_late = actor
            .queue_quota_snapshot()
            .ok_or("missing current delivery snapshot")?;
        let ack_baseline = acks_before_late.progress.completions.broker_acknowledged.0;
        assert_eq!(ack_baseline, 3, "two connections and only revision 1 confirmed");
        assert!(acks_before_late.progress.has_pending_work);

        // The second session replays the exact old MQTT packet. The relay
        // forwards its broker ACK, then witnesses the gateway acknowledge a
        // later inbound attribute on the same connection. No timer is proof
        // that the older ACK has passed through the native event loop.
        tokio_fs::write(&release2, b"release-2\n").await?;
        let crossed = seen2.with_extension("acknowledged");
        timeout(Duration::from_secs(5), async {
            while !crossed.is_file() {
                time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .map_err(|_| "no independent read boundary after the replay PUBACK")?;
        assert_eq!(tokio_fs::read(crossed).await?, original);
        assert_eq!(actor.selected_sample(101, 501, 3, NGValue::Int64(99_002))?, selected);
        let after_stale = actor
            .queue_quota_snapshot()
            .ok_or("missing quota snapshot after stale PUBACK #2")?;
        assert!(
            after_stale.progress.has_pending_work,
            "late old-session PUBACK cleared new-generation pending work"
        );
        assert_eq!(
            after_stale.progress.completions.broker_acknowledged.0,
            ack_baseline,
            "late old-session PUBACK incremented active completion counter"
        );

        // Only the current ticket may confirm the new revision.
        tokio_fs::write(&release3, b"release-3\n").await?;
        let final_view = timeout(Duration::from_secs(5), async {
            loop {
                if let Some(view) = actor.queue_quota_snapshot() {
                    if !view.progress.has_pending_work
                        && view.progress.completions.broker_acknowledged.0 == ack_baseline + 1
                    {
                        return view;
                    }
                }
                time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .map_err(|_| "session 2 PUBACK #3 did not confirm and clear pending work")?;
        assert!(!final_view.progress.has_pending_work);

        let pkt1 = fs::read(&seen1)?;
        let pkt2 = fs::read(&seen2)?;
        let pkt3 = fs::read(&seen3)?;
        println!(
            "OBSERVED_V3_NORTHWARD_REAL_DELIVERY\tchecksum={checksum}\tapp_id={}\tapp_instance_id={app_instance_id}\tpkt1={:02x?}\tpkt2={:02x?}\tpkt3={:02x?}\tacks={}",
            activation.id,
            pkt1,
            pkt2,
            pkt3,
            final_view.progress.completions.broker_acknowledged.0
        );
        Ok(())
    }
    .await;

    let removed = manager.stop_and_remove_app(activation.id).await;
    let shutdown = manager
        .shutdown(TimeInstant::now() + Duration::from_secs(2))
        .await;
    let stopped = fixture.service.stop().await;
    if removed.is_err() || shutdown.is_err() || stopped.is_err() {
        return Err(format!(
            "delivery {delivery:?}, removal {removed:?}, shutdown {shutdown:?}, store {stopped:?}"
        )
        .into());
    }
    delivery
}

#[derive(Debug)]
struct Step3FixtureChannel {
    policy: ConnectionPolicy,
}
impl DriverConfig for Step3FixtureChannel {}
impl RuntimeChannel for Step3FixtureChannel {
    fn id(&self) -> i32 {
        1
    }
    fn name(&self) -> &str {
        "step3-gen-channel"
    }
    fn driver_id(&self) -> i32 {
        1
    }
    fn collection_type(&self) -> CollectionType {
        CollectionType::Collection
    }
    fn report_type(&self) -> ReportType {
        ReportType::Change
    }
    fn period(&self) -> Option<u32> {
        Some(1000)
    }
    fn status(&self) -> SdkStatus {
        SdkStatus::Enabled
    }
    fn connection_policy(&self) -> &ConnectionPolicy {
        &self.policy
    }
    fn config(&self) -> &dyn DriverConfig {
        self
    }
}

#[derive(Debug)]
struct Step3FixtureDevice {
    id: i32,
    name: Arc<str>,
}
impl Step3FixtureDevice {
    fn meter() -> Self {
        Self {
            id: 701,
            name: Arc::from("gen-switch-meter"),
        }
    }
}
impl RuntimeDevice for Step3FixtureDevice {
    fn id(&self) -> i32 {
        self.id
    }
    fn device_name(&self) -> &str {
        &self.name
    }
    fn device_type(&self) -> &str {
        "gen-meter"
    }
    fn channel_id(&self) -> i32 {
        1
    }
    fn status(&self) -> SdkStatus {
        SdkStatus::Enabled
    }
}

#[derive(Debug)]
struct Step3FixturePoint {
    id: i32,
    device_id: i32,
    key: Arc<str>,
    kind: DataType,
    transform: Transform,
}
impl Step3FixturePoint {
    fn voltage() -> Self {
        Self {
            id: 7001,
            device_id: 701,
            key: Arc::from("grid_voltage"),
            kind: DataType::Int64,
            transform: Transform::default(),
        }
    }
}
impl RuntimePoint for Step3FixturePoint {
    fn id(&self) -> i32 {
        self.id
    }
    fn device_id(&self) -> i32 {
        self.device_id
    }
    fn name(&self) -> &str {
        &self.key
    }
    fn key(&self) -> &str {
        &self.key
    }
    fn r#type(&self) -> DataPointType {
        DataPointType::Telemetry
    }
    fn data_type(&self) -> DataType {
        self.kind
    }
    fn access_mode(&self) -> AccessMode {
        AccessMode::Read
    }
    fn unit(&self) -> Option<&str> {
        None
    }
    fn min_value(&self) -> Option<NumericBound> {
        None
    }
    fn max_value(&self) -> Option<NumericBound> {
        None
    }
    fn transform(&self) -> &Transform {
        &self.transform
    }
}

#[derive(Default)]
struct Step3FixtureDriver;
#[async_trait]
impl Driver for Step3FixtureDriver {
    fn resolve_control_binding(
        &self,
        _: PhysicalAuthorityId,
        _: ControlBindingRequest<'_>,
    ) -> DriverResult<ControlBinding> {
        Err(DriverError::ExecutionError(
            "fixture does not bind control".into(),
        ))
    }
    async fn start(&self) -> DriverResult<()> {
        Ok(())
    }
    async fn stop(&self) -> DriverResult<()> {
        Ok(())
    }
    fn session_capabilities(
        &self,
        _: IngressGeneration,
    ) -> DriverResult<Option<SessionCapabilities>> {
        Ok(Some(SessionCapabilities::static_default()))
    }
    fn compile_collection_plan(
        &self,
        _: IngressGeneration,
        _: &[CollectItem],
        _: &Arc<CollectionPlan>,
        _: CollectionPlanCacheKey,
        _: &AdmissionByteBudget,
    ) -> DriverResult<Arc<dyn CompiledProtocolPlan>> {
        Err(DriverError::ExecutionError(
            "fixture does not collect".into(),
        ))
    }
    async fn execute_compiled_plan(
        &self,
        _: &Arc<dyn CompiledProtocolPlan>,
        context: CollectionContext,
    ) -> DriverResult<CollectionOutcome> {
        context
            .run(async {
                Err(DriverError::ExecutionError(
                    "fixture does not collect".into(),
                ))
            })
            .await
    }
    async fn execute_action(
        &self,
        _: Arc<dyn RuntimeDevice>,
        _: Arc<dyn RuntimeAction>,
        _: Vec<(Arc<dyn RuntimeParameter>, NGValue)>,
        _: ControlContext,
    ) -> DriverResult<ControlOutcome> {
        Err(DriverError::ExecutionError(
            "fixture does not control".into(),
        ))
    }
    async fn write_point(
        &self,
        _: Arc<dyn RuntimeDevice>,
        _: Arc<dyn RuntimePoint>,
        _: &NGValue,
        _: ControlContext,
    ) -> DriverResult<ControlOutcome> {
        Err(DriverError::ExecutionError("fixture does not write".into()))
    }
    fn subscribe_connection_state(&self) -> WatchReceiver<Arc<ConnectionState>> {
        watch::channel(ConnectionState::arc_now(Phase::Disconnected, 0)).1
    }
}

struct Step3FixtureDriverFactory;
#[async_trait]
impl DriverFactory for Step3FixtureDriverFactory {
    async fn create_driver(
        &self,
        ctx: SouthwardInitContext,
    ) -> DriverResult<SdkAllocationShared<dyn Driver>> {
        let driver =
            SdkAllocationShared::try_new(&ctx.allocation_budget, Step3FixtureDriver::default)
                .map_err(|_| DriverError::ServiceUnavailable)?
                .map(|d| d as &dyn Driver);
        Ok(driver)
    }
    fn convert_runtime_channel(
        &self,
        _channel: ChannelModel,
    ) -> DriverResult<Arc<dyn RuntimeChannel>> {
        Err(DriverError::ServiceUnavailable)
    }
    fn convert_runtime_device(&self, _device: DeviceModel) -> DriverResult<Arc<dyn RuntimeDevice>> {
        Err(DriverError::ServiceUnavailable)
    }
    fn convert_runtime_point(&self, _point: PointModel) -> DriverResult<Arc<dyn RuntimePoint>> {
        Err(DriverError::ServiceUnavailable)
    }
    fn convert_runtime_action(&self, _action: ActionModel) -> DriverResult<Arc<dyn RuntimeAction>> {
        Err(DriverError::ServiceUnavailable)
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires the separately built v3 ThingsBoard cdylib and independent Mosquitto peer"]
async fn actual_step3_generation_switch_ingress_forwarder_native_peer_readback() -> TestResult {
    let image =
        PathBuf::from(env::var_os("NG_TEST_THINGSBOARD_IMAGE").ok_or("missing ThingsBoard image")?);
    let port: u16 = env::var("NG_TEST_THINGSBOARD_MQTT_PORT")?.parse()?;

    let fixture = Fixture::with_original_runtime(ByteBudget::try_new(128 * 1024 * 1024)?).await?;
    let original = &fixture.original_runtime;
    let file_size = image.metadata()?.len();
    let images = NativeImageRegistry::process(
        NativeImageLimits {
            max_images: 1,
            max_total_bytes: file_size,
            max_image_bytes: file_size,
            max_concurrent_loads: 1,
        },
        &ProcessMemory::from(original.clone()),
        Default::default(),
        &RuntimePaths::capture(".").expect("absolute test installation root"),
    )?;
    let probe = images.probe_plugin(&image, SourceType::BuiltIn).await?;
    let checksum = probe.checksum.clone();
    let plugin_id = fixture
        .repository()
        .plugin_registrations()
        .register(NewPlugin {
            name: probe.name,
            description: probe.description,
            plugin_type: probe.plugin_type,
            source: SourceType::BuiltIn,
            version: probe.version,
            boot_contract: probe.boot_contract,
            sdk_version: probe.sdk_version,
            os_type: probe.os_type.into(),
            os_arch: probe.os_arch.into(),
            size: probe.size,
            path: image.to_string_lossy().into_owned(),
            checksum: probe.checksum,
            metadata: serde_json::to_value(probe.metadata)?,
        })
        .await?;
    let plugins = Arc::new(DashMap::new());
    let loader = NorthwardLoader::new(
        Arc::clone(&plugins),
        images,
        Handle::current(),
        LogControlRuntime::new(LoggingControl::default().into()),
    );
    let artifact = fixture
        .repository()
        .plugin_artifacts()
        .artifact(plugin_id)
        .await?
        .ok_or("installed plugin artifact missing")?;
    loader.load_library(&image, plugin_id, &artifact).await?;

    let metrics = Arc::new(NGMetricsHub::new()?);
    let southward = Arc::new(NGSouthwardManager::new(
        Arc::new(DashMap::new()),
        Arc::clone(&metrics),
        Arc::new(Southward::default()),
        Arc::new(revocation::Unavailable),
        Arc::new(engineering::Unavailable),
        original.clone().into(),
        Handle::current(),
    )?);
    let bus = Arc::new(SouthwardDataBus::default());
    let source = DeliverySource {
        device: Arc::new(Step3FixtureDevice::meter()),
        points: vec![Arc::new(Step3FixturePoint::voltage())],
        bus: Arc::clone(&bus),
        memory: southward.runtime.retained_memory.clone(),
    };
    let activate_channel_gen = |revision| source.activate(&southward, revision);
    let manager = NGNorthwardManager::new(
        plugins,
        Arc::clone(&metrics),
        Arc::clone(&southward),
        fixture.repository().app_extensions(),
        Handle::current(),
        ExtensionStoreSettings::default(),
    )?;
    manager.extension_store_hub.start(&startup()?).await?;
    let (sender, _receiver) = bounded(&metrics, "step3-e2e-events", 4)?;
    let events = Arc::new(NorthwardEventsBus::new(sender, &Northward::default())?);
    let activation = fixture
        .repository()
        .app_configuration_store()
        .create(NewApp {
            plugin_id,
            name: "step3-gen-switch-app".into(),
            description: None,
            config: serde_json::json!({
                "connection": {"mode": "token", "host": "127.0.0.1", "port": port, "access_token": "step3-token"},
                "communication": {"qos": 1}
            }),
            retry_policy: RetryPolicy::default(),
            queue_policy: QueuePolicy::default(),
        })
        .await?;
    manager
        .create_app_with_policy(
            &activation,
            None,
            events,
            CancellationToken::new(),
            StartPolicy::SyncWaitConnected { timeout_ms: 8000 },
        )
        .await?;
    manager
        .update_subscription(SubscriptionInfo::new(
            original,
            activation.id,
            true,
            None,
            0,
        )?)
        .await?;
    let actor = manager
        .get_app(activation.id)
        .ok_or("step3 app actor missing")?;

    let forwarder = Forwarder::new();
    let failure = CancellationToken::new();
    let tasks = ProcessTasks::new(
        original,
        Handle::current(),
        Uuid::new_v4(),
        8,
        failure.clone().into(),
    )?;
    forwarder
        .start(
            &tasks,
            Arc::clone(&manager),
            Arc::clone(&southward),
            Arc::clone(&bus),
        )
        .await?;
    let registry = tasks.registry.clone();
    let supervisor = tokio::spawn(async move { registry.drive().await });

    let scenario: TestResult = async {
        // Generation 1: activate channel, publish grid_voltage = 2201 via real ChannelSampleIngress.
        let (ingress_v1, _obs_v1, key_v1) = activate_channel_gen(1)?;
        let gen_v1 = ingress_v1.generation()?;
        let ts1 = DateTime::from_timestamp_millis(1_700_000_100_000).ok_or("ts1")?;
        let batch_v1 = [NorthwardData::Telemetry(TelemetryData::new_with_ts(
            701,
            "gen-switch-meter",
            ts1,
            vec![PointSample::observed(
                7001,
                Arc::from("grid_voltage"),
                NGValue::Int64(2201),
                ts1,
            )],
        ))];
        ingress_v1.accept(gen_v1, &batch_v1)?;

        let after_v1 = timeout(Duration::from_secs(6), async {
            loop {
                if let Some(view) = actor.queue_quota_snapshot() {
                    if !view.progress.has_pending_work
                        && view.progress.completions.broker_acknowledged.0 >= 2
                    {
                        return view;
                    }
                }
                time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .map_err(|_| "gen 1 telemetry did not reach broker ACK through forwarder")?;
        let acks_after_v1 = after_v1.progress.completions.broker_acknowledged.0;

        // Enqueue a stale gen-1 mark right before live generation switch on the SAME slot index.
        let _ = southward.runtime.dirty_queue.mark_dirty(key_v1, [0]);

        // Generation 2: re-activate channel reusing the exact same slot index with generation + 1.
        let (ingress_v2, _obs_v2, key_v2) = activate_channel_gen(2)?;
        assert_eq!(key_v1.slot, key_v2.slot);
        assert!(key_v2.generation > key_v1.generation);
        let gen_v2 = ingress_v2.generation()?;
        assert!(gen_v2.config_epoch > gen_v1.config_epoch);

        // Publish ONE final value (grid_voltage = 2315) on generation 2 and STOP (no sentinel!).
        let ts2 = DateTime::from_timestamp_millis(1_700_000_200_000).ok_or("ts2")?;
        let batch_v2 = [NorthwardData::Telemetry(TelemetryData::new_with_ts(
            701,
            "gen-switch-meter",
            ts2,
            vec![PointSample::observed(
                7001,
                Arc::from("grid_voltage"),
                NGValue::Int64(2315),
                ts2,
            )],
        ))];
        ingress_v2.accept(gen_v2, &batch_v2)?;

        let after_v2 = timeout(Duration::from_secs(6), async {
            loop {
                if let Some(view) = actor.queue_quota_snapshot() {
                    if !view.progress.has_pending_work
                        && !southward.runtime.dirty_queue.has_pending()
                        && view.progress.completions.broker_acknowledged.0 >= acks_after_v1 + 2
                    {
                        return view;
                    }
                }
                time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .map_err(|_| "gen 2 final telemetry did not reach broker ACK after generation switch")?;

        println!(
            "OBSERVED_STEP3_GEN_SWITCH_E2E\tchecksum={checksum}\told_key={}:{}\tnew_key={}:{}\told_cfg_epoch={}\tnew_cfg_epoch={}\tacks_v1={acks_after_v1}\tacks_v2={}",
            key_v1.slot,
            key_v1.generation,
            key_v2.slot,
            key_v2.generation,
            gen_v1.config_epoch,
            gen_v2.config_epoch,
            after_v2.progress.completions.broker_acknowledged.0
        );
        Ok(())
    }
    .await;

    let end = forwarder.finish().await;
    tasks.registry.close();
    timeout(Duration::from_secs(3), supervisor).await???;
    end?;
    assert!(forwarder.watermark().await.is_some());
    assert!(!failure.is_cancelled());
    manager.stop_and_remove_app(activation.id).await?;
    manager
        .shutdown(TimeInstant::now() + Duration::from_secs(2))
        .await?;
    fixture.service.stop().await?;
    scenario
}

/// delivery real-peer test for ThingsBoard QoS 2 (`PUBLISH -> PUBREC -> PUBREL -> PUBCOMP`):
/// verifies host completion waits strictly for `PUBCOMP` and never completes on `PUBREC`.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires separately built v3 ThingsBoard cdylib and independent MQTT broker/QoS2 relay"]
async fn actual_v3_thingsboard_qos2_waits_for_pubcomp() -> TestResult {
    let image =
        PathBuf::from(env::var_os("NG_TEST_THINGSBOARD_IMAGE").ok_or("missing ThingsBoard image")?);
    let port: u16 = env::var("NG_DELIVERY_TB_QOS2_MQTT_PORT")?.parse()?;
    let pubcomp_seen = PathBuf::from(
        env::var_os("NG_DELIVERY_TB_QOS2_SEEN").ok_or("missing QoS2 PUBCOMP seen path")?,
    );
    let pubcomp_release = PathBuf::from(
        env::var_os("NG_DELIVERY_TB_QOS2_RELEASE").ok_or("missing QoS2 PUBCOMP release path")?,
    );

    let fixture = Fixture::with_original_runtime(ByteBudget::try_new(128 * 1024 * 1024)?).await?;
    let original = &fixture.original_runtime;
    let file_size = image.metadata()?.len();
    let images = NativeImageRegistry::process(
        NativeImageLimits {
            max_images: 1,
            max_total_bytes: file_size,
            max_image_bytes: file_size,
            max_concurrent_loads: 1,
        },
        &ProcessMemory::from(original.clone()),
        Default::default(),
        &RuntimePaths::capture(".").expect("absolute test installation root"),
    )?;
    let probe = images.probe_plugin(&image, SourceType::BuiltIn).await?;
    let checksum = probe.checksum.clone();
    let plugin_id = fixture
        .repository()
        .plugin_registrations()
        .register(NewPlugin {
            name: probe.name,
            description: probe.description,
            plugin_type: probe.plugin_type,
            source: SourceType::BuiltIn,
            version: probe.version,
            boot_contract: probe.boot_contract,
            sdk_version: probe.sdk_version,
            os_type: probe.os_type.into(),
            os_arch: probe.os_arch.into(),
            size: probe.size,
            path: image.to_string_lossy().into_owned(),
            checksum: probe.checksum,
            metadata: serde_json::to_value(probe.metadata)?,
        })
        .await?;
    let plugins = Arc::new(DashMap::new());
    let loader = NorthwardLoader::new(
        Arc::clone(&plugins),
        images,
        Handle::current(),
        LogControlRuntime::new(LoggingControl::default().into()),
    );
    let artifact = fixture
        .repository()
        .plugin_artifacts()
        .artifact(plugin_id)
        .await?
        .ok_or("installed plugin artifact missing")?;
    loader.load_library(&image, plugin_id, &artifact).await?;

    let metrics = Arc::new(NGMetricsHub::new()?);
    let southward = Arc::new(NGSouthwardManager::new(
        Arc::new(DashMap::new()),
        Arc::clone(&metrics),
        Arc::new(Southward::default()),
        Arc::new(revocation::Unavailable),
        Arc::new(engineering::Unavailable),
        original.clone().into(),
        Handle::current(),
    )?);
    let manager = NGNorthwardManager::new(
        plugins,
        Arc::clone(&metrics),
        southward,
        fixture.repository().app_extensions(),
        Handle::current(),
        ExtensionStoreSettings::default(),
    )?;
    manager.extension_store_hub.start(&startup()?).await?;
    let (sender, _receiver) = bounded(&metrics, "delivery-tb-qos2-events", 4)?;
    let events = Arc::new(NorthwardEventsBus::new(sender, &Northward::default())?);
    let activation = fixture
        .repository()
        .app_configuration_store()
        .create(NewApp {
            plugin_id,
            name: "delivery-tb-qos2-app".into(),
            description: None,
            config: serde_json::json!({
                "connection": {"mode": "token", "host": "127.0.0.1", "port": port, "access_token": "delivery-qos2-token"},
                "communication": {"qos": 2}
            }),
            retry_policy: RetryPolicy::default(),
            queue_policy: QueuePolicy::default(),
        })
        .await?;
    manager
        .create_app_with_policy(
            &activation,
            None,
            events,
            CancellationToken::new(),
            StartPolicy::SyncWaitConnected { timeout_ms: 8000 },
        )
        .await?;
    let actor = manager
        .get_app(activation.id)
        .ok_or("ThingsBoard QoS 2 actor missing")?;

    let scenario: TestResult = async {
        let ts = DateTime::from_timestamp_millis(1_700_000_500_000).ok_or("ts")?;
        let batch = CanonicalSampleBatch::from_test_parts(
            801,
            "tb-qos2-meter",
            ts,
            SnapshotScope::Telemetry,
            HashMap::new(),
            vec![(
                PointSample::observed(
                    8001,
                    Arc::from("qos2_energy"),
                    NGValue::Int64(9_007_199_254_740_995),
                    ts,
                ),
                1,
                0,
            )],
        )?;
        submit_observations(&manager, activation.id, &batch, true)?;
        // Wait until relay confirms broker sent PUBCOMP (meaning PUBLISH -> PUBREC -> PUBREL completed)
        // while holding PUBCOMP back from the plugin.
        timeout(Duration::from_secs(6), async {
            while tokio_fs::metadata(&pubcomp_seen).await.is_err() {
                time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .map_err(|_| "QoS 2 PUBCOMP was not intercepted by relay")?;
        // Before PUBCOMP reaches the plugin, host MUST NOT have confirmed delivery!
        time::sleep(Duration::from_millis(80)).await;
        let held = actor
            .queue_quota_snapshot()
            .ok_or("missing queue quota snapshot while PUBCOMP held")?;
        assert_eq!(
            held.progress.completions.broker_acknowledged.0, 0,
            "QoS 2 telemetry must not confirm on PUBREC before PUBCOMP arrives"
        );
        assert!(held.progress.has_pending_work);

        // Release PUBCOMP and verify exact host confirmation.
        tokio_fs::write(&pubcomp_release, b"go").await?;
        let confirmed = timeout(Duration::from_secs(6), async {
            loop {
                if let Some(view) = actor.queue_quota_snapshot() {
                    if !view.progress.has_pending_work
                        && view.progress.completions.broker_acknowledged.0 == 1
                    {
                        return view;
                    }
                }
                time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .map_err(|_| "QoS 2 telemetry did not confirm after PUBCOMP release")?;
        println!(
            "OBSERVED_DELIVERY_TB_QOS2\tchecksum={checksum}\theld_acks={}\tconfirmed_acks={}",
            held.progress.completions.broker_acknowledged.0,
            confirmed.progress.completions.broker_acknowledged.0
        );
        Ok(())
    }
    .await;

    manager.stop_and_remove_app(activation.id).await?;
    manager
        .shutdown(TimeInstant::now() + Duration::from_secs(2))
        .await?;
    fixture.service.stop().await?;
    scenario
}

/// delivery real-peer test for Kafka v3 dynamic plugin: loads Release `libng_plugin_kafka.dylib`,
/// sends lifecycle (`EnvelopeJson`) + telemetry (`MappedJson` with wide i64/u64 + JSON escaping),
/// and verifies host `BrokerAcknowledged` completions against an independent Kafka 4.2.1 broker.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires separately built v3 Kafka cdylib and independent Apache Kafka broker"]
async fn actual_v3_kafka_real_broker_delivery_and_mapped_json() -> TestResult {
    let image = PathBuf::from(env::var_os("NG_DELIVERY_KAFKA_IMAGE").ok_or("missing Kafka image")?);
    let bootstrap = env::var("NG_DELIVERY_KAFKA_BOOTSTRAP")?;
    let lifecycle_topic = env::var("NG_DELIVERY_KAFKA_LIFECYCLE_TOPIC")?;
    let telemetry_topic = env::var("NG_DELIVERY_KAFKA_TELEMETRY_TOPIC")?;

    let fixture = Fixture::with_original_runtime(ByteBudget::try_new(128 * 1024 * 1024)?).await?;
    let original = &fixture.original_runtime;
    let file_size = image.metadata()?.len();
    let images = NativeImageRegistry::process(
        NativeImageLimits {
            max_images: 1,
            max_total_bytes: file_size,
            max_image_bytes: file_size,
            max_concurrent_loads: 1,
        },
        &ProcessMemory::from(original.clone()),
        Default::default(),
        &RuntimePaths::capture(".").expect("absolute test installation root"),
    )?;
    let probe = images.probe_plugin(&image, SourceType::BuiltIn).await?;
    let checksum = probe.checksum.clone();
    let plugin_id = fixture
        .repository()
        .plugin_registrations()
        .register(NewPlugin {
            name: probe.name,
            description: probe.description,
            plugin_type: probe.plugin_type,
            source: SourceType::BuiltIn,
            version: probe.version,
            boot_contract: probe.boot_contract,
            sdk_version: probe.sdk_version,
            os_type: probe.os_type.into(),
            os_arch: probe.os_arch.into(),
            size: probe.size,
            path: image.to_string_lossy().into_owned(),
            checksum: probe.checksum,
            metadata: serde_json::to_value(probe.metadata)?,
        })
        .await?;
    let plugins = Arc::new(DashMap::new());
    let loader = NorthwardLoader::new(
        Arc::clone(&plugins),
        images,
        Handle::current(),
        LogControlRuntime::new(LoggingControl::default().into()),
    );
    let artifact = fixture
        .repository()
        .plugin_artifacts()
        .artifact(plugin_id)
        .await?
        .ok_or("installed Kafka artifact missing")?;
    loader.load_library(&image, plugin_id, &artifact).await?;

    let metrics = Arc::new(NGMetricsHub::new()?);
    let southward = Arc::new(NGSouthwardManager::new(
        Arc::new(DashMap::new()),
        Arc::clone(&metrics),
        Arc::new(Southward::default()),
        Arc::new(revocation::Unavailable),
        Arc::new(engineering::Unavailable),
        original.clone().into(),
        Handle::current(),
    )?);
    let manager = NGNorthwardManager::new(
        plugins,
        Arc::clone(&metrics),
        southward,
        fixture.repository().app_extensions(),
        Handle::current(),
        ExtensionStoreSettings::default(),
    )?;
    manager.extension_store_hub.start(&startup()?).await?;
    let (sender, _receiver) = bounded(&metrics, "delivery-kafka-events", 4)?;
    let events = Arc::new(NorthwardEventsBus::new(sender, &Northward::default())?);
    let activation = fixture
        .repository()
        .app_configuration_store()
        .create(NewApp {
            plugin_id,
            name: "delivery-kafka-app".into(),
            description: None,
            config: serde_json::json!({
                "connection": {
                    "bootstrapServers": bootstrap,
                    "security": { "protocol": "plaintext" }
                },
                "uplink": {
                    "enabled": true,
                    "deviceConnected": {
                        "enabled": true,
                        "topic": lifecycle_topic,
                        "key": "{{device_name}}",
                        "payload": { "mode": "envelope_json" }
                    },
                    "telemetry": {
                        "enabled": true,
                        "topic": telemetry_topic,
                        "key": "{{device_name}}",
                        "payload": {
                            "mode": "mapped_json",
                            "exprDialect": "jq_v1",
                            "config": {
                                "dev": ".device.name",
                                "wide_i64": r#"[.data.Telemetry.values[] | select(.pointKey == "wide_i64") | .value][0]"#,
                                "wide_u64": r#"[.data.Telemetry.values[] | select(.pointKey == "wide_u64") | .value][0]"#,
                                "escaped": r#"[.data.Telemetry.values[] | select(.pointKey == "escaped") | .value][0]"#
                            }
                        }
                    }
                },
                "downlink": { "enabled": false }
            }),
            retry_policy: RetryPolicy::default(),
            queue_policy: QueuePolicy::default(),
        })
        .await?;
    manager
        .create_app_with_policy(
            &activation,
            None,
            events,
            CancellationToken::new(),
            StartPolicy::SyncWaitConnected { timeout_ms: 10000 },
        )
        .await?;
    // The lifecycle event is issued before the first telemetry sample.
    // Establish its exact route now, before the asynchronous connection gate.
    manager
        .update_subscription(SubscriptionInfo::new(
            original,
            activation.id,
            false,
            Some(&[901]),
            0,
        )?)
        .await?;
    assert!(manager.router.permits(activation.id, 901));
    let actor = manager
        .get_app(activation.id)
        .ok_or("Kafka v3 actor missing")?;

    let scenario: TestResult = async {
        assert!(
            actor
                .send_data(Arc::new(NorthwardData::DeviceConnected(
                    DeviceConnectedData {
                        device_id: 901,
                        device_name: "kafka-meter-01".into(),
                        device_type: "smart-meter".into(),
                    }
                )))
                .await?
        );
        let ts = DateTime::from_timestamp_millis(1_700_000_600_000).ok_or("ts")?;
        let batch = CanonicalSampleBatch::from_test_parts(
            901,
            "kafka-meter-01",
            ts,
            SnapshotScope::Telemetry,
            HashMap::new(),
            vec![
                (
                    PointSample::observed(
                        9001,
                        Arc::from("wide_i64"),
                        NGValue::Int64(i64::MAX),
                        ts,
                    ),
                    1,
                    0,
                ),
                (
                    PointSample::observed(
                        9002,
                        Arc::from("wide_u64"),
                        NGValue::UInt64(u64::MAX),
                        ts,
                    ),
                    1,
                    0,
                ),
                (
                    PointSample::observed(
                        9003,
                        Arc::from("escaped"),
                        NGValue::String(Arc::from("quote\"slash\\nl\n")),
                        ts,
                    ),
                    1,
                    0,
                ),
            ],
        )?;
        submit_observations(&manager, activation.id, &batch, true)?;
        let done = timeout(Duration::from_secs(10), async {
            loop {
                if let Some(view) = actor.queue_quota_snapshot() {
                    if !view.progress.has_pending_work
                        && view.progress.completions.broker_acknowledged.0 >= 2
                    {
                        return view;
                    }
                }
                time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .map_err(|_| "Kafka v3 lifecycle + mapped_json telemetry did not reach broker ACK")?;
        println!(
            "OBSERVED_DELIVERY_KAFKA\tchecksum={checksum}\tacks={}",
            done.progress.completions.broker_acknowledged.0
        );
        Ok(())
    }
    .await;

    manager.stop_and_remove_app(activation.id).await?;
    manager
        .shutdown(TimeInstant::now() + Duration::from_secs(3))
        .await?;
    fixture.service.stop().await?;
    scenario
}

/// delivery real-peer test for Pulsar v3 dynamic plugin: loads Release `libng_plugin_pulsar.dylib`,
/// sends lifecycle (`EnvelopeJson`) + telemetry (`MappedJson` with wide i64),
/// and verifies host `BrokerAcknowledged` completions against an independent Pulsar 4.0.6 broker.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires separately built v3 Pulsar cdylib and independent Apache Pulsar broker"]
async fn actual_v3_pulsar_real_broker_delivery() -> TestResult {
    let image =
        PathBuf::from(env::var_os("NG_DELIVERY_PULSAR_IMAGE").ok_or("missing Pulsar image")?);
    let service_url = env::var("NG_DELIVERY_PULSAR_URL")?;
    let telemetry_topic = env::var("NG_DELIVERY_PULSAR_TELEMETRY_TOPIC")?;

    let fixture = Fixture::with_original_runtime(ByteBudget::try_new(128 * 1024 * 1024)?).await?;
    let original = &fixture.original_runtime;
    let file_size = image.metadata()?.len();
    let images = NativeImageRegistry::process(
        NativeImageLimits {
            max_images: 1,
            max_total_bytes: file_size,
            max_image_bytes: file_size,
            max_concurrent_loads: 1,
        },
        &ProcessMemory::from(original.clone()),
        Default::default(),
        &RuntimePaths::capture(".").expect("absolute test installation root"),
    )?;
    let probe = images.probe_plugin(&image, SourceType::BuiltIn).await?;
    let checksum = probe.checksum.clone();
    let plugin_id = fixture
        .repository()
        .plugin_registrations()
        .register(NewPlugin {
            name: probe.name,
            description: probe.description,
            plugin_type: probe.plugin_type,
            source: SourceType::BuiltIn,
            version: probe.version,
            boot_contract: probe.boot_contract,
            sdk_version: probe.sdk_version,
            os_type: probe.os_type.into(),
            os_arch: probe.os_arch.into(),
            size: probe.size,
            path: image.to_string_lossy().into_owned(),
            checksum: probe.checksum,
            metadata: serde_json::to_value(probe.metadata)?,
        })
        .await?;
    let plugins = Arc::new(DashMap::new());
    let loader = NorthwardLoader::new(
        Arc::clone(&plugins),
        images,
        Handle::current(),
        LogControlRuntime::new(LoggingControl::default().into()),
    );
    let artifact = fixture
        .repository()
        .plugin_artifacts()
        .artifact(plugin_id)
        .await?
        .ok_or("installed Pulsar artifact missing")?;
    loader.load_library(&image, plugin_id, &artifact).await?;

    let metrics = Arc::new(NGMetricsHub::new()?);
    let southward = Arc::new(NGSouthwardManager::new(
        Arc::new(DashMap::new()),
        Arc::clone(&metrics),
        Arc::new(Southward::default()),
        Arc::new(revocation::Unavailable),
        Arc::new(engineering::Unavailable),
        original.clone().into(),
        Handle::current(),
    )?);
    let manager = NGNorthwardManager::new(
        plugins,
        Arc::clone(&metrics),
        southward,
        fixture.repository().app_extensions(),
        Handle::current(),
        ExtensionStoreSettings::default(),
    )?;
    manager.extension_store_hub.start(&startup()?).await?;
    let (sender, _receiver) = bounded(&metrics, "delivery-pulsar-events", 4)?;
    let events = Arc::new(NorthwardEventsBus::new(sender, &Northward::default())?);
    let activation = fixture
        .repository()
        .app_configuration_store()
        .create(NewApp {
            plugin_id,
            name: "delivery-pulsar-app".into(),
            description: None,
            config: serde_json::json!({
                "connection": {
                    "serviceUrl": service_url
                },
                "uplink": {
                    "enabled": true,
                    "telemetry": {
                        "enabled": true,
                        "topic": telemetry_topic,
                        "key": "{{device_name}}",
                        "payload": {
                            "mode": "mapped_json",
                            "exprDialect": "jq_v1",
                            "config": {
                                "dev": ".device.name",
                                "pulsar_val": r#"[.data.Telemetry.values[] | select(.pointKey == "pulsar_val") | .value][0]"#
                            }
                        }
                    }
                },
                "downlink": { "enabled": false }
            }),
            retry_policy: RetryPolicy::default(),
            queue_policy: QueuePolicy::default(),
        })
        .await?;
    manager
        .create_app_with_policy(
            &activation,
            None,
            events,
            CancellationToken::new(),
            StartPolicy::SyncWaitConnected { timeout_ms: 15000 },
        )
        .await?;
    let actor = manager
        .get_app(activation.id)
        .ok_or("Pulsar v3 actor missing")?;

    let scenario: TestResult = async {
        let ts = DateTime::from_timestamp_millis(1_700_000_700_000).ok_or("ts")?;
        let batch = CanonicalSampleBatch::from_test_parts(
            911,
            "pulsar-meter-01",
            ts,
            SnapshotScope::Telemetry,
            HashMap::new(),
            vec![(
                PointSample::observed(
                    9101,
                    Arc::from("pulsar_val"),
                    NGValue::Int64(9_007_199_254_740_997),
                    ts,
                ),
                1,
                0,
            )],
        )?;
        submit_observations(&manager, activation.id, &batch, true)?;
        let done = timeout(Duration::from_secs(15), async {
            loop {
                if let Some(view) = actor.queue_quota_snapshot() {
                    if !view.progress.has_pending_work
                        && view.progress.completions.broker_acknowledged.0 >= 1
                    {
                        return view;
                    }
                }
                time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .map_err(|_| "Pulsar v3 mapped_json telemetry did not reach broker ACK")?;
        println!(
            "OBSERVED_DELIVERY_PULSAR\tchecksum={checksum}\tacks={}",
            done.progress.completions.broker_acknowledged.0
        );
        Ok(())
    }
    .await;

    manager.stop_and_remove_app(activation.id).await?;
    manager
        .shutdown(TimeInstant::now() + Duration::from_secs(3))
        .await?;
    fixture.service.stop().await?;
    scenario
}

/// delivery real-peer test for OPC UA Server v3 dynamic plugin: loads Release
/// `libng_plugin_opcua_server.dylib`, materializes a real southward point via `NGSouthwardManager`,
/// delivers telemetry through `AppActor`, verifies `AppliedLocally`, and holds the endpoint open
/// until an independent `async-opcua-client` process reads back the exact published value.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires separately built v3 OPC UA Server cdylib and independent OPC UA client probe"]
async fn actual_v3_opcua_server_real_client_readback() -> TestResult {
    let image = PathBuf::from(
        env::var_os("NG_DELIVERY_OPCUA_SERVER_IMAGE").ok_or("missing OPC UA Server image")?,
    );
    let port: u16 = env::var("NG_DELIVERY_OPCUA_SERVER_PORT")?.parse()?;
    let ready_file =
        PathBuf::from(env::var_os("NG_DELIVERY_OPCUA_READY_FILE").ok_or("missing ready file")?);
    let done_file =
        PathBuf::from(env::var_os("NG_DELIVERY_OPCUA_DONE_FILE").ok_or("missing done file")?);

    let install_dir = TempDir::new()?;
    let fixture = Fixture::with_original_runtime(ByteBudget::try_new(192 * 1024 * 1024)?).await?;
    let original = &fixture.original_runtime;
    let file_size = image.metadata()?.len();
    let images = NativeImageRegistry::process(
        NativeImageLimits {
            max_images: 1,
            max_total_bytes: file_size,
            max_image_bytes: file_size,
            max_concurrent_loads: 1,
        },
        &ProcessMemory::from(original.clone()),
        Default::default(),
        &RuntimePaths::capture(install_dir.path().to_str().ok_or("non-utf8 temp dir")?)?,
    )?;
    let probe = images.probe_plugin(&image, SourceType::BuiltIn).await?;
    let checksum = probe.checksum.clone();
    let plugin_id = fixture
        .repository()
        .plugin_registrations()
        .register(NewPlugin {
            name: probe.name,
            description: probe.description,
            plugin_type: probe.plugin_type,
            source: SourceType::BuiltIn,
            version: probe.version,
            boot_contract: probe.boot_contract,
            sdk_version: probe.sdk_version,
            os_type: probe.os_type.into(),
            os_arch: probe.os_arch.into(),
            size: probe.size,
            path: image.to_string_lossy().into_owned(),
            checksum: probe.checksum,
            metadata: serde_json::to_value(probe.metadata)?,
        })
        .await?;
    let plugins = Arc::new(DashMap::new());
    let loader = NorthwardLoader::new(
        Arc::clone(&plugins),
        images,
        Handle::current(),
        LogControlRuntime::new(LoggingControl::default().into()),
    );
    let artifact = fixture
        .repository()
        .plugin_artifacts()
        .artifact(plugin_id)
        .await?
        .ok_or("installed OPC UA Server artifact missing")?;
    loader.load_library(&image, plugin_id, &artifact).await?;

    let metrics = Arc::new(NGMetricsHub::new()?);
    let southward = Arc::new(NGSouthwardManager::new(
        Arc::new(DashMap::new()),
        Arc::clone(&metrics),
        Arc::new(Southward::default()),
        Arc::new(revocation::Unavailable),
        Arc::new(engineering::Unavailable),
        original.clone().into(),
        Handle::current(),
    )?);
    // Register one real point metadata entry so OPC UA Server materializes the node at
    // `step3-gen-channel/gen-switch-meter/grid_voltage`.
    let device_cfg: Arc<dyn RuntimeDevice> = Arc::new(Step3FixtureDevice::meter());
    let point_cfg: Arc<dyn RuntimePoint> = Arc::new(Step3FixturePoint::voltage());
    southward
        .runtime
        .index
        .upsert_point_entry("step3-gen-channel", &device_cfg, &point_cfg, None);

    let manager = NGNorthwardManager::new(
        plugins,
        Arc::clone(&metrics),
        Arc::clone(&southward),
        fixture.repository().app_extensions(),
        Handle::current(),
        ExtensionStoreSettings::default(),
    )?;
    manager.extension_store_hub.start(&startup()?).await?;
    let (sender, _receiver) = bounded(&metrics, "delivery-opcua-events", 4)?;
    let events = Arc::new(NorthwardEventsBus::new(sender, &Northward::default())?);
    let activation = fixture
        .repository()
        .app_configuration_store()
        .create(NewApp {
            plugin_id,
            name: "delivery-opcua-server-app".into(),
            description: None,
            config: serde_json::json!({
                "bind_addr": format!("127.0.0.1:{port}"),
                "advertised_endpoints": [format!("opc.tcp://127.0.0.1:{port}/")],
                "application_uri": "urn:ng:delivery:opcua-server",
                "product_uri": "urn:ng:delivery:opcua-server",
                "namespace_uri": "urn:ng:delivery:points",
                "allow_no_security_endpoint": true
            }),
            retry_policy: RetryPolicy::default(),
            queue_policy: QueuePolicy::default(),
        })
        .await?;
    manager
        .create_app_with_policy(
            &activation,
            None,
            events,
            CancellationToken::new(),
            StartPolicy::SyncWaitConnected { timeout_ms: 15000 },
        )
        .await?;
    manager
        .update_subscription(SubscriptionInfo::new(
            original,
            activation.id,
            true,
            None,
            0,
        )?)
        .await?;
    let actor = manager
        .get_app(activation.id)
        .ok_or("OPC UA Server v3 actor missing")?;

    let scenario: TestResult = async {
        // The delivery receipt and the independent Read witness node activation.
        assert!(manager.router.permits(activation.id, 701));
        let ts = DateTime::from_timestamp_millis(1_700_000_800_000).ok_or("ts")?;
        let mut sample =
            PointSample::observed(7001, Arc::from("grid_voltage"), NGValue::Int64(543_210), ts)
                .with_source_time(Some(ts));
        sample.source_quality.validity = QualityValidity::Good;
        let batch = CanonicalSampleBatch::from_test_parts(
            701,
            "gen-switch-meter",
            ts,
            SnapshotScope::Telemetry,
            HashMap::new(),
            vec![(sample, 1, 0)],
        )?;
        submit_observations(&manager, activation.id, &batch, true)?;
        let done = timeout(Duration::from_secs(10), async {
            loop {
                if let Some(view) = actor.queue_quota_snapshot() {
                    if !view.progress.has_pending_work
                        && view.progress.completions.applied_locally.0 >= 1
                    {
                        return view;
                    }
                }
                time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .map_err(|_| "OPC UA Server v3 telemetry did not complete AppliedLocally")?;
        // Signal the independent OPC UA client process to connect and read back the value.
        tokio_fs::write(&ready_file, b"ready").await?;
        timeout(Duration::from_secs(20), async {
            while tokio_fs::metadata(&done_file).await.is_err() {
                time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .map_err(|_| "independent OPC UA client readback did not complete in time")?;
        println!(
            "OBSERVED_DELIVERY_OPCUA_SERVER\tchecksum={checksum}\tapplied_locally={}",
            done.progress.completions.applied_locally.0
        );
        Ok(())
    }
    .await;

    manager.stop_and_remove_app(activation.id).await?;
    manager
        .shutdown(TimeInstant::now() + Duration::from_secs(3))
        .await?;
    fixture.service.stop().await?;
    scenario
}

/// The same installed topology and session proofs drive native tests and the
/// generation-switch case. No synthetic canonical key authorizes a submission.
struct DeliverySource {
    device: Arc<dyn RuntimeDevice>,
    points: Vec<Arc<dyn RuntimePoint>>,
    bus: Arc<SouthwardDataBus>,
    memory: ByteBudget,
}

impl DeliverySource {
    fn activate(
        &self,
        southward: &NGSouthwardManager,
        config_rev: u64,
    ) -> TestResult<(Arc<ChannelSampleIngress>, Arc<dyn Observer>, DeviceKey)> {
        let original = &southward.allocation_budget;
        let metrics = &southward.metrics_hub;
        let bus = &self.bus;
        let memory = &self.memory;
        let device_cfg = &self.device;
        let points = &self.points;
        let sdk_budget = HostBudgetProvider::retained_sdk(original)?;
        let driver: SdkAllocationShared<dyn Driver> =
            SdkAllocationShared::try_new(&sdk_budget, Step3FixtureDriver::default)?
                .map(|value| value as &dyn Driver);
        let driver_factory: Shared<dyn DriverFactory> =
            Shared::try_new(original, || Step3FixtureDriverFactory)?
                .map(|value| value as &dyn DriverFactory);
        let driver_reg = SouthwardRegistration::fixture(
            driver_factory.clone(),
            DriverArtifactIdentity {
                checksum: "b".repeat(64),
                driver_type: "step3-fixture".into(),
                version: "1.0.0".into(),
                boot_contract: sdk::SDK_BOOT_CONTRACT.into(),
                sdk_version: sdk::SDK_VERSION.into(),
                os_type: OsType::Mac,
                os_arch: OsArch::X86_64,
                size: 1,
            },
        );
        southward
            .southward_registry
            .insert(1, Arc::clone(&driver_reg));

        southward.runtime.index.devices.insert(
            device_cfg.id(),
            DeviceInstance {
                config: Arc::clone(device_cfg),
                state: DeviceState::Active,
                status: SdkStatus::Enabled,
                driver: RuntimeDriver::fixture(driver.clone()),
                last_collection: None,
                last_data_change: None,
                created_at: Utc::now(),
            },
        );
        southward
            .runtime
            .index
            .channel_devices
            .insert(1, Arc::from([device_cfg.id()]));

        for point in points {
            southward.runtime.index.upsert_point_entry(
                "step3-gen-channel",
                device_cfg,
                point,
                None,
            );
        }
        southward
            .runtime
            .index
            .set_device_points(device_cfg.id(), points.clone());
        let prom = metrics.register_southward_channel_metrics(1, Arc::from("step3-fixture"))?;
        let ingress =
            ChannelSampleIngress::new(&southward.runtime, Arc::clone(bus), Arc::clone(&prom), 1)?;

        let mut outcome = southward.runtime.slot_directory.activate_channels_atomic(
            vec![ChannelActivationInput {
                channel_id: 1,
                channel_name: "step3-gen-channel",
                report_type: ReportType::Change,
                devices: vec![DeviceActivationInput {
                    device: device_cfg.as_ref(),
                    points,
                }],
            }],
            |_, topology| {
                ChannelStateStore::try_new(
                    Arc::clone(topology),
                    memory.clone(),
                    Arc::clone(&southward.runtime.dirty_queue),
                    Arc::clone(&southward.runtime.ingress_bytes),
                    Arc::clone(ingress.retained_budget()),
                )
                .map(Arc::new)
                .map_err(Box::<dyn Error>::from)
            },
        )?;
        let (topology, store) = outcome.outcomes.pop().ok_or("missing channel activation")?;
        let device_key = topology.devices[0].key;
        southward.runtime.dirty_queue.activate_channel(
            &topology,
            &outcome.retired_devices,
            outcome.device_slot_capacity,
        );
        ingress.bind_state_store(store);
        southward.runtime.index.channels.insert(
            1,
            ChannelInstance {
                confirmation: None,
                configuration_revision: config_rev,
                ingress: Arc::clone(&ingress),
                collection_planner: Arc::new(ChannelCollectionPlanner::new()),
                driver: RuntimeDriver::fixture(driver.clone()),
                definitions: InstalledDefinitions::Linked(driver_factory.capabilities()),
                boot_certificate: None,
                registration: Arc::clone(&driver_reg),
                config: RuntimeChannelView::from_linked(Arc::new(Step3FixtureChannel {
                    policy: ConnectionPolicy::default(),
                })),
                state: ConnectionState::arc_now(Phase::Disconnected, 0),
                status: SdkStatus::Enabled,
                prom: Arc::clone(&prom),
                driver_label: Arc::from("step3-fixture"),
                created_at: Utc::now(),
                last_activity: Utc::now(),
            },
        );
        let observer = SouthwardChannelObserverFactory::new(
            1,
            prom,
            Arc::clone(metrics),
            Arc::clone(&ingress),
        )
        .create_southward(SouthwardObserverLabels {
            channel_id: 1,
            driver_kind: Arc::from("step3-fixture"),
        });
        observer.on_state(&ConnectionState::arc_now(Phase::Connecting, config_rev));
        observer.on_state(&ConnectionState::arc_now(Phase::Connected, config_rev));

        Ok((ingress, observer, device_key))
    }
}

fn submit_observations(
    manager: &NGNorthwardManager,
    app: i32,
    batch: &CanonicalSampleBatch,
    expect_admission: bool,
) -> TestResult<Option<DeliverySource>> {
    let (created, actual) = capture_observations(manager, app, batch)?;
    assert_eq!(manager.route_canonical_batch(&actual), expect_admission);
    Ok(created)
}

fn capture_observations(
    manager: &NGNorthwardManager,
    app: i32,
    batch: &CanonicalSampleBatch,
) -> TestResult<(Option<DeliverySource>, Arc<CanonicalSampleBatch>)> {
    let south = &manager.southward_manager;
    let id = batch.device_id;
    let first = batch.entries.first().ok_or("missing test points")?;
    let installed = south
        .get_channel(1)
        .map(|instance| Arc::clone(&instance.ingress));
    let (ingress, created) = if let Some(ingress) = installed {
        (ingress, None)
    } else {
        let points = batch
            .entries
            .iter()
            .map(|entry| {
                Ok(Arc::new(Step3FixturePoint {
                    id: entry.sample.point_id,
                    device_id: id,
                    key: Arc::clone(&entry.sample.point_key),
                    kind: entry
                        .sample
                        .value
                        .as_ref()
                        .ok_or("fixture value")?
                        .data_type(),
                    transform: Transform::default(),
                }) as Arc<dyn RuntimePoint>)
            })
            .collect::<TestResult<Vec<_>>>()?;
        let source = DeliverySource {
            device: Arc::new(Step3FixtureDevice {
                id,
                name: Arc::clone(&first.device_name),
            }),
            points,
            bus: Arc::new(SouthwardDataBus::default()),
            memory: ByteBudget::try_new(ByteBudget::control_bytes()? + 1024 * 1024)?,
        };
        let (ingress, _observer, device_key) = source.activate(south, 1)?;
        let actor = manager.get_app(app).ok_or("missing native sink")?;
        if !manager.router.permits(app, id) {
            manager.router.update(SubscriptionInfo::new(
                &manager.allocation_budget,
                app,
                false,
                Some(&[id]),
                0,
            )?)?;
        }
        let route = manager.router.app_route_generation(app);
        actor.sync_route_generation(route)?;
        // These transport probes count telemetry separately from lifecycle frames.
        actor.record_announcement(id, device_key, Some(ingress.generation()?), route)?;
        (ingress, Some(source))
    };
    let samples = batch
        .entries
        .iter()
        .map(|entry| entry.sample.clone())
        .collect();
    let receipt = ingress.accept(
        ingress.generation()?,
        &[NorthwardData::Telemetry(TelemetryData::new_with_ts(
            id,
            &*first.device_name,
            first.timestamp,
            samples,
        ))],
    )?;
    assert_eq!(receipt.accepted_samples, batch.entries.len());
    let actual = south.take_pending_canonical_batches();
    assert_eq!(actual.len(), 1);
    assert_eq!(actual[0].entries.len(), batch.entries.len());
    for entry in &actual[0].entries {
        let expected = batch
            .entries
            .iter()
            .find(|e| e.sample.point_id == entry.sample.point_id)
            .ok_or("missing expected observation")?;
        assert_eq!(entry.token.semantic, expected.token.semantic);
        assert_eq!(entry.sample.point_key, expected.sample.point_key);
    }
    Ok((created, actual.into_iter().next().ok_or("missing batch")?))
}
