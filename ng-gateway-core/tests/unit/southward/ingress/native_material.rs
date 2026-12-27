//! The real IEC 61850 factory measures material admission before taking any original file.

use super::{
    installed, operation, ChannelModel, CollectionType, ConnectionPolicy, Fixture,
    InstalledSouthward, ReportType, Status,
};
#[cfg(any(target_os = "linux", target_os = "macos"))]
use crate::revocation::Revocations;
use crate::{
    capability::native_response::original_response,
    southward::material_quota::{MaterialQuotaOwner, MaterialWork},
};
use base64::{engine::general_purpose::STANDARD, Engine as _};
use bytes::Bytes;
#[cfg(any(target_os = "linux", target_os = "macos"))]
use ng_gateway_domain::domain::revocation::RevocationLimits;
use ng_gateway_domain::{
    domain::native_artifact::{NativeImageError, NativeImageLimits, PluginKind},
    enums::common::SourceType,
    lifecycle::installation::RuntimePaths,
    settings::Southward,
};
use ng_gateway_models::value::data_type::DataType;
use ng_gateway_native::{
    budget::HostBudgetProvider,
    factory::{DriverConfiguration, FactoryError, NativeFactory},
    operation::{LifecycleAction, NativeObject, NativeOperation},
    plugin_identity::resident::{ExpectedImage, NativeImageRegistry, ResidentImage},
    revocation::RevocationProvider,
    southward_instance::SouthwardTopology,
    southward_material::{MaterialRequest, MaterialReservationProvider, MaterialServices},
};
use ng_gateway_repository::revocation::RevocationStore;
use ng_gateway_runtime::{
    admission::ByteBudget,
    allocation::{Buffer, Shared},
};
#[cfg(any(target_os = "linux", target_os = "macos"))]
use ng_gateway_sdk::engineering::Originals;
use ng_gateway_sdk::{
    engineering as ng_gateway_sdk_engineering,
    ffi::abi::{NG_OBJECT_PREPARED_MATERIAL, NG_STATUS_CONFIGURATION, NG_STATUS_OK},
};
use ng_gateway_test_support::native_logging;
use parking_lot::Mutex;
use sea_orm::{ConnectionTrait, DatabaseBackend, Statement};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
#[cfg(any(target_os = "linux", target_os = "macos"))]
use std::path::Path;
use std::{
    env,
    error::Error,
    fs,
    path::PathBuf,
    sync::Arc,
    time::{Duration, Instant},
};
#[cfg(any(target_os = "linux", target_os = "macos"))]
use tokio::fs as tokio_fs;
use tokio::{
    net::TcpListener,
    runtime::Handle,
    sync::Semaphore,
    task,
    time::{timeout, timeout_at},
};

async fn material_factory(
    budget: &ByteBudget,
) -> Result<
    (
        NativeFactory,
        HostBudgetProvider,
        Arc<ResidentImage>,
        Arc<NativeImageRegistry>,
    ),
    Box<dyn Error>,
> {
    let path =
        PathBuf::from(env::var_os("NG_TEST_IEC61850_IMAGE").ok_or("missing IEC 61850 image")?);
    let size = path.metadata()?.len();
    let registry = NativeImageRegistry::process(
        NativeImageLimits {
            max_images: 1,
            max_total_bytes: size,
            max_image_bytes: size,
            max_concurrent_loads: 1,
        },
        &ng_gateway_runtime::execution::ProcessMemory::from(budget.clone()),
        Default::default(),
        &RuntimePaths::capture(".").expect("absolute test installation root"),
    )?;
    let image = registry.with_image(&path, None, Ok).await?;
    let expected = ExpectedImage::try_from((image.checksum(), i64::try_from(size)?))?;
    let original = budget.clone();
    let owner = Arc::clone(&registry);
    let (factory, provider) = registry
        .with_image(&path, Some(expected), move |image| {
            let provider = HostBudgetProvider::new(&original)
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
    Ok((factory, provider, image, registry))
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
pub(crate) async fn exercise_goose_material(
    original: &ByteBudget,
    revocations: RevocationStore,
    engineering: Arc<dyn Originals>,
    model: &ChannelModel,
    supporting: &Path,
    available_models: impl Fn() -> usize,
) -> Result<(), Box<dyn Error>> {
    let (factory, provider, image, registry) = material_factory(original).await?;
    let (channel, wrong_policy) = {
        let mut different = model.clone();
        different.driver_config["sources"][0]["trafficDomain"] = "simulated".into();
        (
            converted(&factory, model)?,
            converted(&factory, &different)?,
        )
    };
    let authority =
        Revocations::new(revocations, RevocationLimits::default(), Handle::current()).await?;
    let revocation = RevocationProvider::new(
        original,
        Handle::current(),
        Arc::<Revocations>::clone(&authority),
    )?;
    let revocation = Shared::try_new(original, || revocation)?;
    let quota = Arc::new(MaterialQuotaOwner::new((&Southward::default()).into())?);
    let services = |work| -> Result<MaterialServices, Box<dyn Error>> {
        Ok(MaterialServices {
            revocations: revocation.clone(),
            engineering: Arc::clone(&engineering),
            host_runtime: Handle::current(),
            deadline: Instant::now() + Duration::from_secs(10),
            work_owner: Arc::new(MaterialQuotaOwner::reserve_work(&quota, work)?),
        })
    };
    let initial = quota.snapshot(true);
    let before = available_models();
    let quote = factory.southward_preparation_bytes(&channel, None)?;
    let permit = Arc::new(Mutex::new(MaterialQuotaOwner::reserve_bytes(
        &quota, quote,
    )?));
    let reservation =
        MaterialReservationProvider::new(original, Arc::clone(&permit) as Arc<dyn Send + Sync>)?;
    let prepare = factory.start_southward_material(
        operation(3),
        channel.clone(),
        MaterialRequest::Prepare {
            admitted_bytes: quote,
            reservation,
        },
        services(MaterialWork::Compile)?,
    )?;
    assert_eq!(
        quota.snapshot(true).compilations.used.0,
        initial.compilations.used.0 + 1
    );
    let result = timeout(Duration::from_secs(12), prepare.outcome()).await?;
    assert_eq!(result.status, NG_STATUS_OK, "{result:?}");
    let material = result.object.ok_or("actual GOOSE material was absent")?;
    drop(prepare);
    let retained = material.retained_material_bytes()?;
    assert!(retained > 0 && retained <= quote);
    assert_eq!(
        factory.southward_preparation_bytes(&channel, Some(&material))?,
        quote
    );
    assert!(matches!(
        factory.southward_preparation_bytes(&wrong_policy, Some(&material)),
        Err(FactoryError::Status(NG_STATUS_CONFIGURATION))
    ));

    {
        let mut permit = permit.lock();
        *permit = permit
            .split(retained)
            .ok_or("cannot trim GOOSE material reservation")?;
    }
    drop(permit);
    let held_models = before
        .checked_sub(available_models())
        .ok_or("model admission did not persist")?;
    assert!(held_models > 0);
    assert_eq!(
        quota.snapshot(true).bytes.used.0,
        initial.bytes.used.0 + retained as u64
    );
    assert_eq!(
        quota.snapshot(true).compilations.used,
        initial.compilations.used
    );
    assert!(matches!(
        factory.start_southward_material(
            operation(4),
            wrong_policy.clone(),
            MaterialRequest::Verify {
                material: material.clone()
            },
            services(MaterialWork::Verify)?,
        ),
        Err(FactoryError::Status(NG_STATUS_CONFIGURATION))
    ));
    let verify = |id| {
        let work = services(MaterialWork::Verify).and_then(|services| {
            factory
                .start_southward_material(
                    operation(id),
                    channel.clone(),
                    MaterialRequest::Verify {
                        material: material.clone(),
                    },
                    services,
                )
                .map_err(Into::into)
        });
        async move {
            let work = work?;
            let result = timeout(Duration::from_secs(12), work.outcome()).await?;
            assert!(result.object.is_none());
            Ok::<_, Box<dyn Error>>(result.status)
        }
    };
    assert_eq!(verify(5).await?, NG_STATUS_OK);
    let bytes = tokio_fs::read(supporting).await?;
    let mut changed = bytes.clone();
    *changed
        .first_mut()
        .ok_or("missing supporting file content")? ^= 1;
    tokio_fs::write(supporting, &changed).await?;
    let refused = verify(6).await;
    tokio_fs::write(supporting, bytes).await?;
    assert_eq!(refused?, NG_STATUS_CONFIGURATION);
    assert_eq!(verify(7).await?, NG_STATUS_OK);
    let last = material.clone();
    drop(material);
    drop((channel, wrong_policy));
    factory.retire()?;
    assert_eq!(
        quota.snapshot(true).bytes.used.0,
        initial.bytes.used.0 + retained as u64
    );
    assert!(available_models() < before);
    drop(last);
    let deadline = Instant::now() + Duration::from_secs(3);
    registry.retire_log_producers(deadline.into()).await?;
    timeout_at(deadline.into(), async {
        while !provider.drained() || quota.snapshot(true).bytes.used != initial.bytes.used {
            task::yield_now().await;
        }
    })
    .await?;
    assert!(available_models() >= before);
    assert_eq!(
        quota.snapshot(true).compilations.used,
        initial.compilations.used
    );
    authority.shutdown().await?;
    println!(
        "OBSERVED_NATIVE_GOOSE_PREPARED_MATERIAL\t{}\t{quote}\t{retained}\t{held_models}\tseparately-loaded-iec61850\tverified-originals-and-native-graph-cpu\twrong-policy-and-supporting-corruption-refused\tlast-original-model-and-material-owner-retired",
        image.checksum()
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires the separately built IEC 61850 driver"]
async fn actual_iec61850_preparation_quote_preserves_original_tls_policy(
) -> Result<(), Box<dyn Error>> {
    let budget = ByteBudget::try_new(128 * 1024 * 1024)?;
    let (factory, provider, image, registry) = material_factory(&budget).await?;
    let directory = tempfile::tempdir()?;
    let reference = |name: &str| -> Value {
        json!({"path": directory.path().join(name), "sha256": "a".repeat(64)})
    };
    let security = |max_material_bytes| {
        json!({
            "serverName": "ied.example.test",
            "clientCertificate": reference("client.pem"),
            "privateKey": reference("client-key.pem"),
            "trustAnchors": [reference("root.pem")],
            "revocationLists": [reference("root.crl")],
            "revocationIssuers": [reference("signer.pem")],
            "versions": ["tls13", "tls12"],
            "materialCheckIntervalMs": 100,
            "materialTimeoutMs": 1000,
            "limits": {"maxFileBytes": 1024, "maxMaterialBytes": max_material_bytes, "maxCertificates": 32, "maxRevocationLists": 16},
        })
    };
    let tcp = converted(
        &factory,
        &channel(json!({"kind":"tcp", "host":"127.0.0.1", "port":102})),
    )?;
    let smaller = converted(
        &factory,
        &channel(json!({
            "kind":"tls", "host":"127.0.0.1", "port":102, "security":security(4096),
        })),
    )?;
    let larger = converted(
        &factory,
        &channel(json!({
            "kind":"tls", "host":"127.0.0.1", "port":102, "security":security(8192),
        })),
    )?;
    assert_eq!(factory.southward_preparation_bytes(&tcp, None)?, 0);
    let small_quota = factory.southward_preparation_bytes(&smaller, None)?;
    let large_quota = factory.southward_preparation_bytes(&larger, None)?;
    assert!(small_quota > 4096 * 4);
    assert_eq!(large_quota - small_quota, 4096 * 4);
    assert!(directory.path().read_dir()?.next().is_none());
    factory.retire()?;
    drop((tcp, smaller, larger));
    let deadline = Instant::now() + Duration::from_secs(3);
    registry.retire_log_producers(deadline.into()).await?;
    timeout_at(deadline.into(), async {
        while !provider.drained() {
            task::yield_now().await;
        }
    })
    .await?;
    println!(
        "OBSERVED_NATIVE_IEC61850_MATERIAL_QUOTE\t{}\t{}\t{}\tplain-zero\tno-file-access-required",
        image.checksum(),
        small_quota,
        large_quota
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires the actual IEC 61850 image and its live disposable signed-fixture owner"]
async fn actual_iec61850_prepared_material_survives_same_image_installation(
) -> Result<(), Box<dyn Error>> {
    let directory = PathBuf::from(
        env::var_os("NG_TEST_MMS_FIXTURE_ROOT").ok_or("missing the signed fixture root")?,
    )
    .canonicalize()?;
    let policy: Value = serde_json::from_slice(&fs::read(directory.join("policy.json"))?)?;
    let anchor = PathBuf::from(
        policy["trustAnchors"][0]["path"]
            .as_str()
            .ok_or("missing fixture trust anchor")?,
    )
    .canonicalize()?;
    if !anchor.starts_with(&directory) {
        return Err("the public trust anchor is outside the disposable fixture".into());
    }
    let fixture = Fixture::new(DataType::UInt16, Southward::default())?;
    let original = &fixture.manager.allocation_budget;
    let (factory, provider, image, registry) = material_factory(original).await?;
    let InstalledSouthward {
        services,
        authority,
        database,
        db: sqlite,
        _directory,
    } = installed(&fixture).await?;
    let revocations = RevocationProvider::new(original, Handle::current(), authority.clone())?;
    let revocations = Shared::try_new(original, || revocations)?;
    let listener = TcpListener::bind(("127.0.0.1", 0)).await?;
    let port = listener.local_addr()?.port();
    let make = |security| {
        channel(json!({"kind":"tls","host":"127.0.0.1","port":port,"security":security}))
    };
    let configured = converted(&factory, &make(policy.clone()))?;
    let mut changed = policy.clone();
    changed["serverName"] = json!("another-ied.example.test");
    let changed = converted(&factory, &make(changed))?;

    let quota = &fixture.manager.runtime.material_quota;
    let initial = quota.snapshot(true);
    let material_services = |work| -> Result<MaterialServices, Box<dyn Error>> {
        Ok(MaterialServices {
            revocations: revocations.clone(),
            engineering: Arc::new(ng_gateway_sdk_engineering::Unavailable),
            host_runtime: Handle::current(),
            deadline: Instant::now() + Duration::from_secs(8),
            work_owner: Arc::new(MaterialQuotaOwner::reserve_work(quota, work)?),
        })
    };
    let bound = factory.southward_preparation_bytes(&configured, None)?;
    let permit = Arc::new(Mutex::new(MaterialQuotaOwner::reserve_bytes(quota, bound)?));
    let reservation =
        MaterialReservationProvider::new(original, Arc::clone(&permit) as Arc<dyn Send + Sync>)?;
    let work = factory.start_southward_material(
        operation(3),
        configured.clone(),
        MaterialRequest::Prepare {
            admitted_bytes: bound,
            reservation,
        },
        material_services(MaterialWork::Compile)?,
    )?;
    let pending = quota.snapshot(true);
    assert_eq!(pending.compilations.used.0, initial.compilations.used.0 + 1);
    assert_eq!(pending.bytes.used.0, initial.bytes.used.0 + bound as u64);
    let outcome = timeout(Duration::from_secs(10), work.outcome()).await?;
    assert_eq!(outcome.status, NG_STATUS_OK, "{outcome:?}");
    let material = outcome
        .object
        .ok_or("missing actual prepared TLS material")?;
    assert_eq!(material.kind(), NG_OBJECT_PREPARED_MATERIAL);
    let retained = material.retained_material_bytes()?;
    assert!(retained > 0 && retained < bound);
    drop(work);
    assert_eq!(
        quota.snapshot(true).compilations.used,
        initial.compilations.used
    );
    {
        let mut permit = permit.lock();
        *permit = permit
            .split(retained)
            .ok_or("original retained material split failed")?;
    }
    drop(permit);

    let verification = factory.start_southward_material(
        operation(4),
        configured.clone(),
        MaterialRequest::Verify {
            material: material.clone(),
        },
        material_services(MaterialWork::Verify)?,
    )?;
    let outcome = timeout(Duration::from_secs(10), verification.outcome()).await?;
    assert_eq!(outcome.status, NG_STATUS_OK, "{outcome:?}");
    assert!(outcome.object.is_none());
    drop(verification);
    assert!(matches!(
        factory.start_southward_material(
            operation(5),
            changed,
            MaterialRequest::Verify {
                material: material.clone()
            },
            material_services(MaterialWork::Verify)?,
        ),
        Err(FactoryError::Status(NG_STATUS_CONFIGURATION))
    ));
    assert_eq!(
        quota.snapshot(true).compilations.used,
        initial.compilations.used
    );
    let floor_rows = || async {
        let row = sqlite
            .query_one_raw(Statement::from_string(
                DatabaseBackend::Sqlite,
                "SELECT COUNT(*) AS count FROM security_crl_generation",
            ))
            .await?
            .ok_or("missing original floor count")?;
        Ok::<_, Box<dyn Error>>(row.try_get::<i64>("", "count")?)
    };
    assert_eq!(floor_rows().await?, 0);
    let topology = || SouthwardTopology {
        channel: configured.clone(),
        devices: Buffer::default(),
    };
    let missing =
        factory.create_southward_instance(operation(6), topology(), services.clone(), None)?;
    let outcome = timeout(Duration::from_secs(10), missing.outcome()).await?;
    assert_eq!(outcome.status, NG_STATUS_CONFIGURATION, "{outcome:?}");
    drop(missing);
    let creation = factory.create_southward_instance(
        operation(7),
        topology(),
        services.clone(),
        Some(material.clone()),
    )?;
    let outcome = timeout(Duration::from_secs(10), creation.outcome()).await?;
    assert_eq!(outcome.status, NG_STATUS_OK, "{outcome:?}");
    let instance = outcome.object.ok_or("missing configured real MMS driver")?;
    drop(creation);
    let count = Arc::new(Semaphore::new(1));
    let context = original_response(
        original,
        &count,
        4,
        32 * 1024,
        Instant::now() + Duration::from_secs(5),
    )
    .await?;
    let observation = NativeOperation::invoke_capability(
        &instance,
        operation(8),
        "ng:southward:iec61850:tls-identity:boot",
        Bytes::from_static(b"null"),
        context,
    )
    .await?;
    let identity: Value = serde_json::from_slice(observation.as_ref())?;
    drop(observation);
    assert_eq!(identity["mode"], "tls");
    assert_eq!(identity["server_name"], policy["serverName"]);
    let der = STANDARD.decode(
        identity["client_certificate_der_base64"]
            .as_str()
            .ok_or("missing native public leaf")?,
    )?;
    let certificate = fs::read_to_string(
        policy["clientCertificate"]["path"]
            .as_str()
            .ok_or("missing fixture client certificate")?,
    )?;
    let payload: String = certificate
        .lines()
        .filter(|line| !line.starts_with("-----"))
        .collect();
    assert_eq!(der, STANDARD.decode(payload)?);
    let fingerprint = hex::encode(Sha256::digest(&der));
    assert_eq!(identity["client_certificate_sha256"], fingerprint);
    assert_eq!(floor_rows().await?, 0);
    assert!(timeout(Duration::from_millis(100), listener.accept())
        .await
        .is_err());

    fs::write(anchor, b"invalidated disposable public trust anchor")?;
    let verification = factory.start_southward_material(
        operation(9),
        configured.clone(),
        MaterialRequest::Verify {
            material: material.clone(),
        },
        material_services(MaterialWork::Verify)?,
    )?;
    let outcome = timeout(Duration::from_secs(10), verification.outcome()).await?;
    assert_eq!(outcome.status, NG_STATUS_CONFIGURATION, "{outcome:?}");
    drop(verification);
    factory.retire()?;
    drop((material, configured));
    assert_eq!(
        quota.snapshot(true).bytes.used.0,
        initial.bytes.used.0 + retained as u64
    );
    // SAFETY: The original driver and its installed material remain alive through joined stop.
    let stop = unsafe {
        NativeOperation::southward_lifecycle(instance.clone(), operation(10), LifecycleAction::Stop)
    }?;
    let outcome = timeout(Duration::from_secs(10), stop.outcome()).await?;
    assert_eq!(outcome.status, NG_STATUS_OK, "{outcome:?}");
    drop(stop);
    drop(instance);
    let deadline = Instant::now() + Duration::from_secs(3);
    registry.retire_log_producers(deadline.into()).await?;
    timeout_at(deadline.into(), async {
        while !provider.drained() || quota.snapshot(true).bytes.used != initial.bytes.used {
            task::yield_now().await;
        }
    })
    .await?;
    assert!(services.pending_ingress.drained());
    assert_eq!(floor_rows().await?, 0);
    authority.shutdown().await?;
    database.close().await?;
    println!("OBSERVED_NATIVE_IEC61850_PREPARED_MATERIAL\t{}\t{bound}\t{retained}\t{fingerprint}\tsigned-compile-and-verify\twrong-policy-and-mutated-file-refused\tunstarted-public-identity\twriter-unused\tinstalled-quota-held-to-retirement", image.checksum());
    Ok(())
}

fn channel(transport: Value) -> ChannelModel {
    ChannelModel {
        id: 1,
        driver_id: 1,
        name: "isolated-mms".into(),
        collection_type: CollectionType::Collection,
        period: Some(100),
        report_type: ReportType::Change,
        status: Status::Enabled,
        connection_policy: ConnectionPolicy::default(),
        driver_config: json!({"protocol":"mms", "association":{}, "transport":transport}),
    }
}

fn converted(
    factory: &NativeFactory,
    model: &ChannelModel,
) -> Result<Shared<NativeObject>, Box<dyn Error>> {
    let outcome = factory.convert_driver_model(DriverConfiguration::Channel(model))?;
    assert_eq!(outcome.status, NG_STATUS_OK, "{outcome:?}");
    outcome
        .object
        .ok_or_else(|| "actual MMS model not returned".into())
}
