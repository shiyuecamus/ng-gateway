//! The actual host engineering owner admits and joins native source CPU jobs.

use super::EngineeringService;
use ng_gateway_domain::{
    authentication::AuthenticationAuthority, ports::engineering::Engineering,
    settings::EngineeringSettings,
};
use ng_gateway_native::{
    budget::HostBudgetProvider, engineering_compilation::EngineeringCompilerProvider,
};
use ng_gateway_sdk::{
    engineering::{Compilation, CompilationValue, CompileContext, Originals, ReadContext},
    error::{DriverError, DriverResult},
    ffi::{budget::HostBudget, engineering_compilation::NativeEngineeringCompiler},
};
use sea_orm::{sqlx, ConnectionTrait, DbErr, RuntimeErr};
use std::{
    error::Error,
    mem::size_of,
    num::NonZeroU64,
    sync::{mpsc, Arc},
    time::{Duration, Instant},
};
use tokio::{runtime::Handle, sync::oneshot};
use tokio_util::sync::CancellationToken;

/// A bounded real CPU operation can outlive its native response observer.
struct Job {
    bytes: usize,
    work: usize,
    output_bytes: usize,
    gate: Option<(oneshot::Sender<()>, mpsc::Receiver<()>)>,
    expected_deadline: Option<Instant>,
    panic: bool,
}

impl Default for Job {
    fn default() -> Self {
        Self {
            bytes: 4096,
            work: 8,
            output_bytes: 16,
            gate: None,
            expected_deadline: None,
            panic: false,
        }
    }
}

impl Compilation for Job {
    fn max_bytes(&self) -> usize {
        self.bytes
    }
    fn max_work(&self) -> usize {
        self.work
    }
    fn execute(self: Box<Self>, context: CompileContext<'_>) -> DriverResult<CompilationValue> {
        context.check()?;
        assert_eq!(context.max_bytes, self.bytes);
        assert_eq!(context.max_work, self.work);
        if let Some(deadline) = self.expected_deadline {
            assert_eq!(context.deadline, deadline);
        }
        if let Some((entered, release)) = self.gate {
            let _ = entered.send(());
            release
                .recv_timeout(Duration::from_secs(5))
                .map_err(|error| DriverError::ExecutionError(error.to_string()))?;
        }
        assert!(!self.panic, "injected native compiler panic");
        context.check()?;
        Ok(CompilationValue {
            value: Box::new(vec![7u8; self.output_bytes]),
            retained_bytes: self.output_bytes + size_of::<Vec<u8>>(),
        })
    }
}

/// Resolve every test with a short bounded wait rather than timing-dependent sleeps.
async fn joined(service: &EngineeringService) -> Result<(), Box<dyn Error>> {
    tokio::time::timeout(Duration::from_secs(5), async {
        let mut tasks = service.tasks.lock().await;
        while let Some(result) = tasks.join_next().await {
            result?;
        }
        Ok::<_, Box<dyn Error>>(())
    })
    .await??;
    Ok(())
}

struct AbandonedNativeJob {
    deadline: Instant,
    entered: oneshot::Sender<()>,
    cancelled: oneshot::Sender<()>,
    release: mpsc::Receiver<()>,
}

impl Compilation for AbandonedNativeJob {
    fn max_bytes(&self) -> usize {
        4096
    }

    fn max_work(&self) -> usize {
        8
    }

    fn execute(self: Box<Self>, context: CompileContext<'_>) -> DriverResult<CompilationValue> {
        context.check()?;
        assert!(context.deadline <= self.deadline);
        assert_eq!((context.max_bytes, context.max_work), (4096, 8));
        let Self {
            entered,
            cancelled,
            release,
            ..
        } = *self;
        let _ = entered.send(());
        while !context.is_cancelled() {
            context.check()?;
            std::thread::sleep(Duration::from_millis(5));
        }
        let _ = cancelled.send(());
        release
            .recv_timeout(Duration::from_secs(5))
            .map_err(|error| DriverError::ExecutionError(error.to_string()))?;
        context.check()?;
        Err(DriverError::ServiceUnavailable)
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn native_c_compilation_keeps_original_worker_and_result_reservation(
) -> Result<(), Box<dyn Error>> {
    let auth = crate::auth::tests::Fixture::new().await?;
    let directory = tempfile::tempdir()?;
    let settings = EngineeringSettings {
        validator_path: crate::engineering::tests::Validator::from_environment()?.path,
        asset_dir: directory.path().join("assets"),
        max_jobs: 1,
        ..EngineeringSettings::default()
    };
    let service = EngineeringService::new(
        settings,
        auth.asset_reader(),
        auth.capture_store(),
        Handle::current(),
        Arc::clone(&auth.service) as Arc<dyn AuthenticationAuthority>,
        auth.original_runtime.clone(),
    )
    .await?;
    let original = &auth.original_runtime;
    let provider = EngineeringCompilerProvider::new(
        original,
        Handle::current(),
        NonZeroU64::MIN,
        Arc::clone(&service) as Arc<dyn Originals>,
        None,
    )?;
    let general = HostBudgetProvider::new(original)?;
    // SAFETY: The installed original budget remains published through the exact retain.
    let native_budget = ng_gateway_sdk::admission::ByteBudget::from_host(unsafe {
        HostBudget::from_abi(general.callbacks())
    }?)?;
    // SAFETY: The original host compiler is published through its exact retain.
    let native =
        unsafe { NativeEngineeringCompiler::from_abi(provider.callbacks(), &native_budget) }
            .map_err(|code| format!("native compiler refused host status {code}"))?;
    let native = Arc::new(native);
    let available = service.models.available_permits();
    let deadline = || Instant::now() + Duration::from_secs(6);
    let result = native
        .compile(
            Box::new(Job::default()),
            deadline(),
            CancellationToken::new(),
        )
        .await?;
    assert_eq!(
        result
            .value::<Vec<u8>>()
            .ok_or("wrong original artifact type")?,
        &[7; 16]
    );
    let reserved = result.reserved_bytes;
    assert_eq!(service.models.available_permits(), available - reserved);
    let alias = Arc::clone(&result);
    drop(result);
    assert_eq!(service.models.available_permits(), available - reserved);
    drop(alias);
    assert_eq!(service.models.available_permits(), available);

    let (notify, entered) = oneshot::channel();
    let (observed, cancelled) = oneshot::channel();
    let (retire, release) = mpsc::sync_channel(1);
    let original_deadline = deadline();
    let resolver = Arc::clone(&native);
    let task = tokio::spawn(async move {
        resolver
            .compile(
                Box::new(AbandonedNativeJob {
                    deadline: original_deadline,
                    entered: notify,
                    cancelled: observed,
                    release,
                }),
                original_deadline,
                CancellationToken::new(),
            )
            .await
    });
    tokio::time::timeout(Duration::from_secs(3), entered).await??;
    let held = service.models.available_permits();
    assert_eq!(service.jobs.available_permits(), 0);
    assert!(held <= available - 4096);
    task.abort();
    assert!(task.await.is_err());
    tokio::time::timeout(Duration::from_secs(3), cancelled).await??;
    assert_eq!(service.jobs.available_permits(), 0);
    assert_eq!(service.models.available_permits(), held);
    retire.send(())?;
    joined(&service).await?;
    assert_eq!(service.jobs.available_permits(), 1);
    assert_eq!(service.models.available_permits(), available);
    provider.close();
    assert!(matches!(
        native
            .compile(
                Box::new(Job::default()),
                deadline(),
                CancellationToken::new()
            )
            .await,
        Err(DriverError::ServiceUnavailable)
    ));
    service.shutdown().await?;
    auth.service.stop().await?;
    println!("OBSERVED_NATIVE_ENGINEERING_COMPILATION\t{reserved}\tactual-host-worker\tone-original-artifact\tlast-result-owner-released\tcancelled-job-joined-before-original-return");
    Ok(())
}

#[tokio::test]
async fn native_compilation_retains_host_count_and_bytes_after_lost_observer_and_shutdown_waiter(
) -> Result<(), Box<dyn Error>> {
    let auth = crate::auth::tests::Fixture::new().await?;
    let directory = tempfile::tempdir()?;
    let settings = EngineeringSettings {
        validator_path: crate::engineering::tests::Validator::from_environment()?.path,
        asset_dir: directory.path().join("assets"),
        max_jobs: 1,
        ..EngineeringSettings::default()
    };
    let service = EngineeringService::new(
        settings,
        auth.asset_reader(),
        auth.capture_store(),
        Handle::current(),
        Arc::clone(&auth.service) as Arc<dyn AuthenticationAuthority>,
        auth.original_runtime.clone(),
    )
    .await?;
    let available = service.models.available_permits();
    let (enter, entered) = oneshot::channel();
    let (release, gate) = mpsc::sync_channel(1);
    let worker = Arc::clone(&service);
    let request = tokio::spawn(async move {
        Originals::compile(
            worker.as_ref(),
            Box::new(Job {
                gate: Some((enter, gate)),
                ..Job::default()
            }),
            Instant::now() + Duration::from_secs(5),
            CancellationToken::new(),
        )
        .await
    });
    tokio::time::timeout(Duration::from_secs(5), entered).await??;
    assert_eq!(service.jobs.available_permits(), 0);
    let pending = service.models.available_permits();
    assert!(pending <= available - 4096);
    assert!(matches!(
        Originals::compile(
            service.as_ref(),
            Box::new(Job::default()),
            Instant::now() + Duration::from_secs(2),
            CancellationToken::new()
        )
        .await,
        Err(DriverError::ResourceExhausted { .. })
    ));
    request.abort();
    assert!(request.await.is_err());
    assert_eq!(service.jobs.available_permits(), 0);
    let closing = Arc::clone(&service);
    let stop = tokio::spawn(async move { closing.shutdown().await });
    assert!(
        tokio::time::timeout(Duration::from_secs(2), service.stopped.cancelled())
            .await
            .is_ok()
    );
    stop.abort();
    assert!(stop.await.is_err());
    assert_eq!(service.jobs.available_permits(), 0);
    assert_eq!(service.models.available_permits(), pending);
    release.send(())?;
    service.shutdown().await?;
    assert_eq!(service.jobs.available_permits(), 1);
    assert_eq!(service.models.available_permits(), available);
    assert!(matches!(
        Originals::compile(
            service.as_ref(),
            Box::new(Job::default()),
            Instant::now() + Duration::from_secs(2),
            CancellationToken::new()
        )
        .await,
        Err(DriverError::ServiceUnavailable)
    ));
    auth.service.stop().await?;
    Ok(())
}

#[tokio::test]
async fn native_compilation_absolute_deadline_does_not_release_running_cpu_admission(
) -> Result<(), Box<dyn Error>> {
    let auth = crate::auth::tests::Fixture::new().await?;
    let directory = tempfile::tempdir()?;
    let settings = EngineeringSettings {
        validator_path: crate::engineering::tests::Validator::from_environment()?.path,
        asset_dir: directory.path().join("assets"),
        max_jobs: 1,
        ..EngineeringSettings::default()
    };
    let service = EngineeringService::new(
        settings,
        auth.asset_reader(),
        auth.capture_store(),
        Handle::current(),
        Arc::clone(&auth.service) as Arc<dyn AuthenticationAuthority>,
        auth.original_runtime.clone(),
    )
    .await?;
    let available = service.models.available_permits();
    let (enter, entered) = oneshot::channel();
    let (release, gate) = mpsc::sync_channel(1);
    let deadline = Instant::now() + Duration::from_secs(1);
    let worker = Arc::clone(&service);
    let request = tokio::spawn(async move {
        Originals::compile(
            worker.as_ref(),
            Box::new(Job {
                gate: Some((enter, gate)),
                expected_deadline: Some(deadline),
                ..Job::default()
            }),
            deadline,
            CancellationToken::new(),
        )
        .await
    });
    tokio::time::timeout(Duration::from_secs(2), entered).await??;
    let pending = service.models.available_permits();
    assert!(matches!(
        tokio::time::timeout(Duration::from_secs(2), request).await??,
        Err(DriverError::Timeout(_))
    ));
    assert_eq!(service.jobs.available_permits(), 0);
    assert_eq!(service.models.available_permits(), pending);
    release.send(())?;
    joined(&service).await?;
    assert_eq!(service.jobs.available_permits(), 1);
    assert_eq!(service.models.available_permits(), available);
    assert!(matches!(
        Originals::compile(
            service.as_ref(),
            Box::new(Job::default()),
            deadline,
            CancellationToken::new()
        )
        .await,
        Err(DriverError::Timeout(_))
    ));
    service.shutdown().await?;
    auth.service.stop().await?;
    Ok(())
}

#[tokio::test]
async fn native_compilation_foreign_thread_enters_the_host_owner_and_cancellation_fences_work(
) -> Result<(), Box<dyn Error>> {
    let auth = crate::auth::tests::Fixture::new().await?;
    let directory = tempfile::tempdir()?;
    let settings = EngineeringSettings {
        validator_path: crate::engineering::tests::Validator::from_environment()?.path,
        asset_dir: directory.path().join("assets"),
        ..EngineeringSettings::default()
    };
    let service = EngineeringService::new(
        settings,
        auth.asset_reader(),
        auth.capture_store(),
        Handle::current(),
        Arc::clone(&auth.service) as Arc<dyn AuthenticationAuthority>,
        auth.original_runtime.clone(),
    )
    .await?;
    let worker = Arc::clone(&service);
    let native = std::thread::spawn(move || {
        futures::executor::block_on(Originals::compile(
            worker.as_ref(),
            Box::new(Job::default()),
            Instant::now() + Duration::from_secs(2),
            CancellationToken::new(),
        ))
    });
    let result = tokio::time::timeout(
        Duration::from_secs(3),
        tokio::task::spawn_blocking(move || native.join()),
    )
    .await??
    .map_err(|_| "foreign native observer panicked")??;
    assert_eq!(result.value::<Vec<u8>>(), Some(&vec![7u8; 16]));
    drop(result);
    let cancel = CancellationToken::new();
    cancel.cancel();
    assert!(matches!(
        Originals::compile(
            service.as_ref(),
            Box::new(Job::default()),
            Instant::now() + Duration::from_secs(2),
            cancel
        )
        .await,
        Err(DriverError::ServiceUnavailable)
    ));
    service.shutdown().await?;
    auth.service.stop().await?;
    Ok(())
}

#[tokio::test]
async fn native_compilation_reserves_before_cpu_and_keeps_result_bytes_through_last_owner(
) -> Result<(), Box<dyn Error>> {
    let auth = crate::auth::tests::Fixture::new().await?;
    let directory = tempfile::tempdir()?;
    let settings = EngineeringSettings {
        validator_path: crate::engineering::tests::Validator::from_environment()?.path,
        asset_dir: directory.path().join("assets"),
        ..EngineeringSettings::default()
    };
    let service = EngineeringService::new(
        settings.clone(),
        auth.asset_reader(),
        auth.capture_store(),
        Handle::current(),
        Arc::clone(&auth.service) as Arc<dyn AuthenticationAuthority>,
        auth.original_runtime.clone(),
    )
    .await?;
    let available = service.models.available_permits();
    for job in [
        Job {
            bytes: 0,
            ..Job::default()
        },
        Job {
            work: settings.max_source_work + 1,
            ..Job::default()
        },
        Job {
            bytes: settings.max_model_bytes + 1,
            ..Job::default()
        },
    ] {
        assert!(Originals::compile(
            service.as_ref(),
            Box::new(job),
            Instant::now() + Duration::from_secs(2),
            CancellationToken::new()
        )
        .await
        .is_err());
    }
    let blocked = Arc::clone(&service.models).try_acquire_many_owned(u32::try_from(available)?)?;
    assert!(matches!(
        Originals::compile(
            service.as_ref(),
            Box::new(Job::default()),
            Instant::now() + Duration::from_secs(2),
            CancellationToken::new()
        )
        .await,
        Err(DriverError::ResourceExhausted { .. })
    ));
    drop(blocked);
    let output = Originals::compile(
        service.as_ref(),
        Box::new(Job::default()),
        Instant::now() + Duration::from_secs(2),
        CancellationToken::new(),
    )
    .await?;
    assert_eq!(output.value::<Vec<u8>>(), Some(&vec![7u8; 16]));
    assert_eq!(output.reserved_bytes, 16 + size_of::<Vec<u8>>());
    let retained = Arc::clone(&output);
    drop(output);
    joined(&service).await?;
    let observed = service.quota_snapshot()?;
    assert_eq!(observed.jobs.used.0, 0);
    assert_eq!(observed.jobs.peak.0, 1);
    assert_eq!(observed.model_bytes.used.0, retained.reserved_bytes as u64);
    assert!(observed.model_bytes.peak.0 >= observed.model_bytes.used.0);
    assert_eq!(observed.refused_model_pool.0, 1);
    assert_eq!(
        service.models.available_permits(),
        available - retained.reserved_bytes
    );
    drop(retained);
    assert_eq!(service.models.available_permits(), available);
    assert_eq!(service.quota_snapshot()?.model_bytes.used.0, 0);
    for job in [
        Job {
            output_bytes: 4097,
            ..Job::default()
        },
        Job {
            panic: true,
            ..Job::default()
        },
    ] {
        assert!(Originals::compile(
            service.as_ref(),
            Box::new(job),
            Instant::now() + Duration::from_secs(2),
            CancellationToken::new()
        )
        .await
        .is_err());
        joined(&service).await?;
        assert_eq!(service.models.available_permits(), available);
    }
    service.shutdown().await?;
    auth.service.stop().await?;
    Ok(())
}

/// Cache pressure may evict stored references but never the admission of an actual model reader.
#[tokio::test]
async fn native_compilation_reclaims_cached_models_without_releasing_live_graph_owners(
) -> Result<(), Box<dyn Error>> {
    let auth = crate::auth::tests::Fixture::new().await?;
    let principal = auth.ready().await?;
    let directory = tempfile::tempdir()?;
    let settings = EngineeringSettings {
        validator_path: crate::engineering::tests::Validator::from_environment()?.path,
        asset_dir: directory.path().join("assets"),
        max_model_bytes: 32 * 1024 * 1024,
        model_pool_bytes: 32 * 1024 * 1024,
        ..EngineeringSettings::default()
    };
    let service = EngineeringService::new(
        settings.clone(),
        auth.asset_reader(),
        auth.capture_store(),
        Handle::current(),
        Arc::clone(&auth.service) as Arc<dyn AuthenticationAuthority>,
        auth.original_runtime.clone(),
    )
    .await?;
    let source = service
        .import_scl(
            include_bytes!(
                "../../../../ng-gateway-protocols/iec61850/tests/fixtures/scl/engineering.scd"
            )
            .to_vec(),
            principal,
        )
        .await?;
    assert_eq!(service.models.available_permits(), 0);
    let compile = || {
        Originals::compile(
            service.as_ref(),
            Box::new(Job::default()),
            Instant::now() + Duration::from_secs(2),
            CancellationToken::new(),
        )
    };
    let output = compile().await?;
    joined(&service).await?;
    assert_eq!(
        service.models.available_permits(),
        settings.model_pool_bytes - output.reserved_bytes,
        "cache-only model reservation is reclaimed before native CPU execution"
    );
    let reclaimed = service.quota_snapshot()?;
    assert_eq!(reclaimed.cached_models.used.0, 0);
    assert_eq!(reclaimed.cached_models.peak.0, 1);
    assert_eq!(reclaimed.cache_evictions.0, 1);
    drop(output);
    let held = service
        .inspect_model(
            source.digest,
            ReadContext {
                deadline: Instant::now() + Duration::from_secs(2),
                cancel: CancellationToken::new(),
                max_bytes: settings.max_input_bytes,
                max_model_bytes: settings.max_model_bytes,
            },
        )
        .await?;
    assert!(matches!(
        compile().await,
        Err(DriverError::ResourceExhausted { .. })
    ));
    joined(&service).await?;
    assert_eq!(service.models.available_permits(), 0);
    let still_owned = service.quota_snapshot()?;
    assert_eq!(still_owned.cached_models.used.0, 0);
    assert_eq!(still_owned.cache_evictions.0, 2);
    assert_eq!(still_owned.model_bytes.used, still_owned.model_bytes.limit);
    assert_eq!(still_owned.refused_model_pool.0, 1);
    drop(held);
    assert_eq!(service.quota_snapshot()?.model_bytes.used.0, 0);
    assert_eq!(
        service.models.available_permits(),
        settings.model_pool_bytes
    );
    let resumed = compile().await?;
    assert_eq!(resumed.value::<Vec<u8>>(), Some(&vec![7u8; 16]));
    drop(resumed);
    service.shutdown().await?;
    auth.service.stop().await?;
    Ok(())
}

/// A real native payload observes that its original data receipt still exists at destruction.
struct HttpPayloadJob {
    /// Physical test backing retires before its observer handles.
    bytes: Vec<u8>,
    /// The same process counter is observed, never a matching numeric quota.
    original: ng_gateway_runtime::admission::ByteBudget,
    /// Native entry is reported before the blocking wait.
    entered: Option<oneshot::Sender<()>>,
    /// The controller releases the actual native thread.
    release: mpsc::Receiver<()>,
    /// Physical payload retirement is independent of the caller's wait handle.
    drops: Arc<std::sync::atomic::AtomicUsize>,
}
impl Drop for HttpPayloadJob {
    fn drop(&mut self) {
        assert!(self.original.used_bytes() >= self.bytes.capacity());
        self.drops.fetch_add(1, std::sync::atomic::Ordering::AcqRel);
    }
}
impl Compilation for HttpPayloadJob {
    fn max_bytes(&self) -> usize {
        4096
    }
    fn max_work(&self) -> usize {
        1
    }
    fn execute(mut self: Box<Self>, context: CompileContext<'_>) -> DriverResult<CompilationValue> {
        context.check()?;
        assert_eq!(self.bytes.len(), 1024 * 1024);
        let _ = self
            .entered
            .take()
            .ok_or_else(|| DriverError::ExecutionError("native entry was already sent".into()))?
            .send(());
        self.release
            .recv_timeout(Duration::from_secs(5))
            .map_err(|error| DriverError::ExecutionError(error.to_string()))?;
        context.check()?;
        Ok(CompilationValue {
            value: Box::new(7u8),
            retained_bytes: 1,
        })
    }
}

#[tokio::test]
async fn typed_http_receipt_survives_lost_observer_and_cancelled_stop_until_actual_native_payload_retires(
) -> Result<(), Box<dyn Error>> {
    let auth = crate::auth::tests::Fixture::new().await?;
    let directory = tempfile::tempdir()?;
    let service = EngineeringService::new(
        EngineeringSettings {
            asset_dir: directory.path().join("assets"),
            max_jobs: 1,
            validator_path: crate::engineering::tests::Validator::from_environment()?.path,
            ..EngineeringSettings::default()
        },
        auth.asset_reader(),
        auth.capture_store(),
        Handle::current(),
        Arc::clone(&auth.service) as Arc<dyn AuthenticationAuthority>,
        auth.original_runtime.clone(),
    )
    .await?;
    let original = auth.original_runtime.clone();
    let baseline = original.used_bytes();
    let input = crate::request_input_fixture::input(&original, || ())?;
    input.reserve(1024 * 1024 + size_of::<HttpPayloadJob>())?;
    let mut bytes = Vec::new();
    bytes.try_reserve_exact(1024 * 1024)?;
    assert_eq!(bytes.capacity(), 1024 * 1024);
    bytes.resize(1024 * 1024, 9);
    let drops = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let (entered, waiting) = oneshot::channel();
    let (release, gate) = mpsc::sync_channel(1);
    let job =
        <Box<HttpPayloadJob> as fallible_collections::FallibleBox<_>>::try_new(HttpPayloadJob {
            bytes,
            original: original.clone(),
            entered: Some(entered),
            release: gate,
            drops: Arc::clone(&drops),
        })
        .map_err(|_| std::io::Error::from(std::io::ErrorKind::OutOfMemory))?;
    let input = input.map(|()| super::Work::Compilation(job));
    let worker = Arc::clone(&service);
    let caller = tokio::spawn(async move { worker.submit_input(input, None).await });
    tokio::time::timeout(Duration::from_secs(2), waiting).await??;
    caller.abort();
    assert!(caller.await.is_err());
    assert_eq!(drops.load(std::sync::atomic::Ordering::Acquire), 0);
    assert!(original.used_bytes() >= baseline + 1024 * 1024);
    let closing = Arc::clone(&service);
    let stop = tokio::spawn(async move { closing.shutdown().await });
    tokio::task::yield_now().await;
    assert!(!stop.is_finished());
    stop.abort();
    assert!(stop.await.is_err());
    assert_eq!(drops.load(std::sync::atomic::Ordering::Acquire), 0);
    assert_eq!(service.jobs.available_permits(), 0);
    release.send(())?;
    tokio::time::timeout(Duration::from_secs(5), service.shutdown()).await??;
    assert_eq!(drops.load(std::sync::atomic::Ordering::Acquire), 1);
    assert_eq!(service.jobs.available_permits(), 1);
    assert!(original.used_bytes() <= baseline);
    auth.service.stop().await?;
    Ok(())
}

/// Runtime teardown retires the supervisor before the actual native payload.
#[test]
fn native_input_and_model_survive_engineering_supervisor_teardown() -> Result<(), Box<dyn Error>> {
    let host = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let auth = host.block_on(crate::auth::tests::Fixture::new())?;
    let original = auth.original_runtime.clone();
    let native = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let directory = tempfile::tempdir()?;
    let service = host.block_on(EngineeringService::new(
        EngineeringSettings {
            asset_dir: directory.path().join("assets"),
            max_jobs: 1,
            validator_path: crate::engineering::tests::Validator::from_environment()?.path,
            ..EngineeringSettings::default()
        },
        auth.asset_reader(),
        auth.capture_store(),
        native.handle().clone(),
        Arc::clone(&auth.service) as Arc<dyn AuthenticationAuthority>,
        original.clone(),
    ))?;
    let models_before = service.models.available_permits();
    let input = crate::request_input_fixture::input(&original, || ())?;
    input.reserve(1024 * 1024 + size_of::<HttpPayloadJob>())?;
    let mut bytes = Vec::new();
    bytes.try_reserve_exact(1024 * 1024)?;
    assert_eq!(bytes.capacity(), 1024 * 1024);
    bytes.resize(1024 * 1024, 9);
    let drops = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let (entered, entering) = oneshot::channel();
    let (release, gate) = mpsc::sync_channel(1);
    let compiler = Box::new(HttpPayloadJob {
        bytes,
        original,
        entered: Some(entered),
        release: gate,
        drops: Arc::clone(&drops),
    });
    let input = input.map(|()| super::Work::Compilation(compiler));
    let worker = Arc::clone(&service);
    let caller = native.spawn(async move { worker.submit_input(input, None).await });
    native.block_on(async { tokio::time::timeout(Duration::from_secs(2), entering).await })??;
    native.shutdown_background();
    host.block_on(async {
        assert!(caller.await.is_err());
        let mut tasks = service.tasks.lock().await;
        let terminal = tokio::time::timeout(Duration::from_secs(2), tasks.join_next())
            .await?
            .ok_or("engineering supervisor was not registered")?;
        assert!(terminal.is_err());
        assert!(tasks.is_empty());
        Ok::<_, Box<dyn Error>>(())
    })?;
    assert_eq!(drops.load(std::sync::atomic::Ordering::Acquire), 0);
    assert_eq!(service.jobs.available_permits(), 0);
    assert!(service.models.available_permits() < models_before);
    host.block_on(async {
        let closing = Arc::clone(&service);
        let mut stop = tokio::spawn(async move { closing.shutdown().await });
        assert!(tokio::time::timeout(Duration::from_millis(20), &mut stop)
            .await
            .is_err());
        assert!(service.stopping.load(std::sync::atomic::Ordering::Acquire));
        stop.abort();
        assert!(stop.await.is_err());
        let closing = Arc::clone(&service);
        let mut stop = tokio::spawn(async move { closing.shutdown().await });
        assert!(tokio::time::timeout(Duration::from_millis(20), &mut stop)
            .await
            .is_err());
        assert_eq!(drops.load(std::sync::atomic::Ordering::Acquire), 0);
        release.send(())?;
        tokio::time::timeout(Duration::from_secs(5), stop).await???;
        assert_eq!(drops.load(std::sync::atomic::Ordering::Acquire), 1);
        assert_eq!(service.jobs.available_permits(), 1);
        assert_eq!(service.models.available_permits(), models_before);
        auth.service.stop().await?;
        Ok::<_, Box<dyn Error>>(())
    })?;
    Ok(())
}

/// The real service publication mutex follows a running callback after its waiter is aborted.
#[tokio::test]
async fn native_publication_guard_and_authority_survive_waiter_abort() -> Result<(), Box<dyn Error>>
{
    let auth = crate::auth::tests::Fixture::new().await?;
    let directory = tempfile::tempdir()?;
    let service = EngineeringService::new(
        EngineeringSettings {
            asset_dir: directory.path().join("assets"),
            max_jobs: 1,
            validator_path: crate::engineering::tests::Validator::from_environment()?.path,
            ..EngineeringSettings::default()
        },
        auth.asset_reader(),
        auth.capture_store(),
        Handle::current(),
        Arc::clone(&auth.service) as Arc<dyn AuthenticationAuthority>,
        auth.original_runtime.clone(),
    )
    .await?;
    let mut job = super::Job::admit(&service.jobs, None)?;
    let publication = Arc::clone(&service.publication).lock_owned().await;
    let (entered, entering) = oneshot::channel();
    let (release, gate) = mpsc::sync_channel(1);
    let worker = Arc::clone(&service);
    let waiter = tokio::spawn(async move {
        job.blocking(&worker.runtime, &worker.original, publication, move |_| {
            let _ = entered.send(());
            gate.recv_timeout(Duration::from_secs(5))
        })
        .await
    });
    tokio::time::timeout(Duration::from_secs(2), entering).await??;
    waiter.abort();
    assert!(waiter.await.is_err());
    assert!(service.publication.try_lock().is_err());
    assert_eq!(service.jobs.available_permits(), 0);
    release.send(())?;
    let retired = tokio::time::timeout(
        Duration::from_secs(5),
        Arc::clone(&service.jobs.semaphore).acquire_owned(),
    )
    .await??;
    assert!(service.publication.try_lock().is_ok());
    drop(retired);
    service.shutdown().await?;
    auth.service.stop().await?;
    Ok(())
}

/// A callback error preserves the same authority for the following cleanup stage.
#[tokio::test]
async fn native_error_returns_authority_for_cleanup_and_panic_retires_it(
) -> Result<(), Box<dyn Error>> {
    let auth = crate::auth::tests::Fixture::new().await?;
    let directory = tempfile::tempdir()?;
    let service = EngineeringService::new(
        EngineeringSettings {
            asset_dir: directory.path().join("assets"),
            max_jobs: 1,
            validator_path: crate::engineering::tests::Validator::from_environment()?.path,
            ..EngineeringSettings::default()
        },
        auth.asset_reader(),
        auth.capture_store(),
        Handle::current(),
        Arc::clone(&auth.service) as Arc<dyn AuthenticationAuthority>,
        auth.original_runtime.clone(),
    )
    .await?;
    let models_before = service.models.available_permits();
    let mut job = super::Job::admit(&service.jobs, None)?;
    struct Payload {
        bytes: Vec<u8>,
        models: Arc<tokio::sync::Semaphore>,
        available_while_owned: usize,
        retired: Arc<std::sync::atomic::AtomicBool>,
    }
    impl Drop for Payload {
        fn drop(&mut self) {
            assert_eq!(self.bytes.len(), 1024);
            assert_eq!(self.models.available_permits(), self.available_while_owned);
            self.retired
                .store(true, std::sync::atomic::Ordering::Release);
        }
    }
    let retired = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let permit = service.reserve_model(4096)?;
    let payload = Payload {
        bytes: vec![1; 1024],
        models: Arc::clone(&service.models),
        available_while_owned: models_before - 4096,
        retired: Arc::clone(&retired),
    };
    let unpolled = job.blocking(&service.runtime, &service.original, permit, move |_| {
        drop(payload)
    });
    drop(unpolled);
    assert!(retired.load(std::sync::atomic::Ordering::Acquire));
    assert_eq!(service.models.available_permits(), models_before);
    assert!(job.authority.is_some());
    let permit = service.reserve_model(4096)?;
    let (result, permit) = job
        .blocking(&service.runtime, &service.original, permit, |_| {
            Err::<(), _>("native failure")
        })
        .await?;
    assert_eq!(result, Err("native failure"));
    assert_eq!(service.jobs.available_permits(), 0);
    assert_eq!(service.models.available_permits(), models_before - 4096);
    let failure = job
        .blocking::<_, _, ()>(&service.runtime, &service.original, permit, |_| {
            panic!("native cleanup panic")
        })
        .await;
    assert!(matches!(
        failure,
        Err(ng_gateway_domain::error::engineering::EngineeringError::Task(_))
    ));
    assert_eq!(service.jobs.available_permits(), 1);
    assert_eq!(service.models.available_permits(), models_before);
    assert!(job.authority.is_none());
    // An admitted submitter can still be waiting to acquire the registry mutex at shutdown.
    let registering = super::Job::admit(&service.jobs, None)?;
    let closing = Arc::clone(&service);
    let mut stop = tokio::spawn(async move { closing.shutdown().await });
    assert!(tokio::time::timeout(Duration::from_millis(20), &mut stop)
        .await
        .is_err());
    assert!(service.stopping.load(std::sync::atomic::Ordering::Acquire));
    let registry = service.tasks.try_lock()?;
    drop(registering);
    drop(registry);
    tokio::time::timeout(Duration::from_secs(5), stop).await???;
    auth.service.stop().await?;
    Ok(())
}

/// A catalog insert failure must remove the already-published file before releasing its job.
#[tokio::test]
async fn native_asset_insert_failure_removes_orphan_and_recovers_original_admission(
) -> Result<(), Box<dyn Error>> {
    let auth = crate::auth::tests::Fixture::new().await?;
    let principal = auth.ready().await?;
    let directory = tempfile::tempdir()?;
    let assets = directory.path().join("assets");
    let service = EngineeringService::new(
        EngineeringSettings {
            asset_dir: assets.clone(),
            max_jobs: 1,
            validator_path: crate::engineering::tests::Validator::from_environment()?.path,
            ..EngineeringSettings::default()
        },
        auth.asset_reader(),
        auth.capture_store(),
        Handle::current(),
        Arc::clone(&auth.service) as Arc<dyn AuthenticationAuthority>,
        auth.original_runtime.clone(),
    )
    .await?;
    let models_before = service.models.available_permits();
    auth.db.execute_unprepared("CREATE TRIGGER reject_test_asset_insert BEFORE INSERT ON engineering_asset BEGIN SELECT RAISE(ABORT, 'test asset insert failure'); END;").await?;
    let xml = include_bytes!(
        "../../../../ng-gateway-protocols/iec61850/tests/fixtures/scl/engineering.scd"
    );
    let failure = service
        .import_scl(xml.to_vec(), principal.clone())
        .await
        .err()
        .ok_or("catalog insert unexpectedly succeeded")?;
    assert!(matches!(
        &failure,
        ng_gateway_domain::error::NGError::Engineering(
            ng_gateway_domain::error::engineering::EngineeringError::Storage(_)
        )
    ));
    let source = failure
        .source()
        .and_then(Error::source)
        .and_then(|source| source.downcast_ref::<DbErr>())
        .ok_or("the original catalog database failure was lost")?;
    assert!(matches!(source,
        DbErr::Exec(RuntimeErr::SqlxError(error)) | DbErr::Query(RuntimeErr::SqlxError(error))
            if matches!(error.as_ref(), sqlx::Error::Database(cause)
                if cause.message() == "test asset insert failure")
    ));
    joined(&service).await?;
    assert_eq!(service.jobs.available_permits(), 1);
    assert_eq!(service.models.available_permits(), models_before);
    assert!(service.publication.try_lock().is_ok());
    assert_eq!(auth.asset_reader().usage().await?, (0, 0));
    for entry in std::fs::read_dir(&assets)? {
        let name = entry?.file_name();
        let name = name.to_string_lossy();
        assert!(!name.ends_with(".source") && !name.starts_with("asset-staging-"));
    }
    auth.db
        .execute_unprepared("DROP TRIGGER reject_test_asset_insert")
        .await?;
    let info = service.import_scl(xml.to_vec(), principal).await?;
    joined(&service).await?;
    assert_eq!(
        std::fs::read(assets.join(format!("{}.source", info.digest)))?,
        xml
    );
    assert_eq!(service.jobs.available_permits(), 1);
    service.shutdown().await?;
    assert_eq!(service.models.available_permits(), models_before);
    auth.service.stop().await?;
    Ok(())
}
