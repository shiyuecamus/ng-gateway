//! The actual host engineering owner admits and joins native source CPU jobs.

use super::EngineeringService;
use ng_gateway_models::{
    authentication::AuthenticationAuthority, domain::engineering::Engineering,
    settings::EngineeringSettings,
};
use ng_gateway_sdk::{
    engineering::{
        Compilation, CompilationOutput, CompilationValue, CompileContext, Originals, ReadContext,
    },
    error::{DriverError, DriverResult},
};
use std::{
    error::Error,
    mem::size_of,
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
    fn execute(self: Box<Self>, context: CompileContext) -> DriverResult<CompilationValue> {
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
        auth.db.clone(),
        Handle::current(),
        Arc::clone(&auth.service) as Arc<dyn AuthenticationAuthority>,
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
        auth.db.clone(),
        Handle::current(),
        Arc::clone(&auth.service) as Arc<dyn AuthenticationAuthority>,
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
        auth.db.clone(),
        Handle::current(),
        Arc::clone(&auth.service) as Arc<dyn AuthenticationAuthority>,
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
        auth.db.clone(),
        Handle::current(),
        Arc::clone(&auth.service) as Arc<dyn AuthenticationAuthority>,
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
    assert!(output.reserved_bytes >= 16 + size_of::<Vec<u8>>() + size_of::<CompilationOutput>());
    let retained = Arc::clone(&output);
    drop(output);
    joined(&service).await?;
    assert_eq!(
        service.models.available_permits(),
        available - retained.reserved_bytes
    );
    drop(retained);
    assert_eq!(service.models.available_permits(), available);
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
        auth.db.clone(),
        Handle::current(),
        Arc::clone(&auth.service) as Arc<dyn AuthenticationAuthority>,
    )
    .await?;
    let source = service
        .import_scl(
            include_bytes!(
                "../../../ng-gateway-protocols/iec61850/tests/fixtures/scl/engineering.scd"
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
    drop(output);
    let held = Originals::model(
        service.as_ref(),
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
    drop(held);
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
