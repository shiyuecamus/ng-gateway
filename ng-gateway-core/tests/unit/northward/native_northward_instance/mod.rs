//! The scoped host loads an actual product image compiled from this candidate.

use super::{database, limits, startup, HostExtensionStoreHub, TestResult};
use crate::{
    auth::tests::Fixture,
    lifecycle::StartPolicy,
    northward::{
        actor::AppIo, bus::NorthwardEventsBus, loader::NorthwardLoader,
        manager::NGNorthwardManager, observer::NorthwardAppObserverFactory,
        router::SubscriptionRouter, runtime_api::CoreNorthwardRuntimeApi,
    },
    southward::{
        snapshot_cache::{SnapshotDispatch, SnapshotRevision, SnapshotScope},
        NGSouthwardManager,
    },
};
use chrono::DateTime;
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
        native_artifact::{NativeImageError, NativeImageLimits, PluginKind},
        plugin::NewPlugin,
    },
    enums::common::{SourceType, Status},
    lifecycle::installation::RuntimePaths,
    settings::{ExtensionStoreSettings, LoggingControl, Northward, Southward},
};
use ng_gateway_models::{sample::PointSample, value::NGValue};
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
use ng_gateway_runtime::{admission::ByteBudget, allocation::Shared};
use ng_gateway_sdk::{
    delivery::{DeliveryConfirmation, DeliveryReceipt, DeliveryRequest},
    engineering,
    ffi::{
        abi::{
            NgOperationKey, NG_OBJECT_DELIVERY_TICKET, NG_OBJECT_NORTHWARD_INSTANCE,
            NG_OBJECT_PLUGIN_CONFIG, NG_STATUS_CONFIGURATION, NG_STATUS_DELIVERY_DISCONNECTED,
            NG_STATUS_EXPIRED, NG_STATUS_INVALID_BUFFER, NG_STATUS_OK, NG_STATUS_RESOURCE_LIMIT,
            NG_STATUS_RESOURCE_RETIRED,
        },
        northward_instance::NorthwardIdentity,
    },
    northward::{
        model::{QueuePolicy, TelemetryData},
        NorthwardData, NorthwardIngress,
    },
    retry::RetryPolicy,
    revocation,
    supervision::observer::{NorthwardObserverLabels, ObserverFactory},
};
use ng_gateway_test_support::native_logging;
use std::{
    env, fs,
    num::NonZeroU64,
    path::{Path, PathBuf},
    str,
    sync::Arc,
    time::{Duration, Instant},
};
use tokio::{
    fs as tokio_fs,
    runtime::Handle,
    sync::mpsc::{self, Receiver},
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
        original,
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
        southward, router, app_id, budget,
    ));
    let metadata_scope = Arc::clone(&scoped);
    let io = AppIo::new(&metrics, app_id, 71, QueuePolicy::default())?;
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
        env::var_os("NG_PHASE01_THINGSBOARD_IMAGE")
            .ok_or("missing the actual separately built ThingsBoard image")?,
    );
    let port: u16 = env::var("NG_PHASE01_THINGSBOARD_MQTT_PORT")?.parse()?;
    let peer_observed = PathBuf::from(
        env::var_os("NG_PHASE01_MQTT_PUBLISH_SEEN").ok_or("missing peer observation path")?,
    );
    let peer_release = PathBuf::from(
        env::var_os("NG_PHASE01_MQTT_RELEASE_PUBACK").ok_or("missing peer release path")?,
    );
    let tight_store = env::var_os("NG_PHASE01_MQTT_TIGHT_STORE").is_some();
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
        };
        assert!(matches!(
            NativeOperation::submit_northward_delivery(instance.clone(), operation(6), &request, 8192),
            Err(FactoryError::Status(NG_STATUS_EXPIRED))
        ));
        request.deadline = Instant::now() + Duration::from_secs(8);
        assert!(matches!(
            NativeOperation::submit_northward_delivery(instance.clone(), operation(7), &request, 1),
            Err(FactoryError::Status(NG_STATUS_RESOURCE_LIMIT))
        ));
        let submitted = NativeOperation::submit_northward_delivery(
            instance.clone(), operation(8), &request, original.limit(),
        )?;
        let admitted = timeout(Duration::from_secs(5), submitted.outcome())
            .await
            .map_err(|_| format!("native admission did not complete: {:?}", io.conn_state.latest.load()))?;
        assert_eq!(admitted.status, NG_STATUS_OK, "{admitted:?}");
        assert!(admitted.confirmation.is_none());
        let ticket = admitted.object.ok_or("admitted delivery ticket missing")?;
        assert_eq!(ticket.kind(), NG_OBJECT_DELIVERY_TICKET);
        drop(submitted);
        drop(request);
        assert!(matches!(
            NativeOperation::wait_for_northward_delivery(ticket.clone(), NgOperationKey { id: 9, generation: 2 }),
            Err(FactoryError::Status(NG_STATUS_RESOURCE_RETIRED))
        ));
        let waiting = NativeOperation::wait_for_northward_delivery(ticket.clone(), operation(10))?;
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
        drop(waiting);
        let reused = NativeOperation::wait_for_northward_delivery(ticket, operation(11))?;
        let rejected = timeout(Duration::from_secs(2), reused.outcome()).await?;
        assert_eq!(rejected.status, NG_STATUS_RESOURCE_RETIRED, "{rejected:?}");
        assert!(rejected.confirmation.is_none());
        let quota = extension.quota_snapshot();
        assert_eq!(quota.refusals_total.0, 0);
        assert!(quota.successful_handoffs.0 > 2);
        println!("OBSERVED_NATIVE_DELIVERY\t{checksum}\t{id}\tadmitted-before-puback\tbroker-acknowledged\tstale-wait-refused\tdouble-wait-refused\texpired-and-capacity-refused");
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
    let image = PathBuf::from(
        env::var_os("NG_PHASE01_THINGSBOARD_IMAGE").ok_or("missing ThingsBoard image")?,
    );
    let port: u16 = env::var("NG_PHASE01_THINGSBOARD_MQTT_PORT")?.parse()?;
    let seen =
        PathBuf::from(env::var_os("NG_PHASE01_MQTT_PUBLISH_SEEN").ok_or("missing peer signal")?);
    let release = PathBuf::from(
        env::var_os("NG_PHASE01_MQTT_RELEASE_PUBACK").ok_or("missing acknowledgement signal")?,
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
        original,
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
        queue_policy: QueuePolicy::default(),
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
        let tick =
            DateTime::from_timestamp_millis(1_700_000_000_000).ok_or("invalid fixture time")?;
        let samples: Vec<_> = [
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
        .map(|(id, key, value)| PointSample::observed(id, Arc::from(key), value, tick))
        .collect();
        let revisions = samples
            .iter()
            .map(|sample| SnapshotRevision {
                point_id: sample.point_id,
                scope: SnapshotScope::Telemetry,
                revision: 1,
                observation_revision: 0,
            })
            .collect();
        assert!(actor.send_snapshot(&SnapshotDispatch {
            data: Arc::new(NorthwardData::Telemetry(TelemetryData::new(
                11,
                "abi-meter",
                samples
            ))),
            revisions,
        })?);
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
        assert!(timeout(Duration::from_millis(150), terminal).await.is_err());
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
        Ok(())
    }
    .await;
    manager.stop_and_remove_app(activation.id).await?;
    assert!(manager.get_app(activation.id).is_none());
    assert_eq!(actor.state(), AppActorState::Stopped);
    actor.stop(None).await?;
    drop(actor);
    manager
        .shutdown(TimeInstant::now() + Duration::from_secs(2))
        .await?;
    fixture.service.stop().await?;
    delivery?;
    println!("OBSERVED_CORE_THINGSBOARD_C_ABI\t{checksum}\t{}\t1\tregistered-persisted-image-and-app\tzero-before-puback\tone-after-puback\tjoined-stop-and-repeated-stop", activation.id);
    Ok(())
}
