use super::{
    transaction::{receipt, Event, Transaction},
    EngineeringService, Job, SourceCommit, SourceOwner,
};
use crate::{
    auth::tests::Fixture,
    engineering::{input::Source, worker_fixture::PRIVATE_HARNESS},
};
use bytes::Bytes;
use ng_gateway_domain::{
    authentication::AuthenticationAuthority,
    error::{engineering::EngineeringError, NGError, NGResult},
    ports::{engineering::Engineering, engineering_publication::CaptureBinding},
    settings::EngineeringSettings,
};
use ng_gateway_runtime::cancellation::Cancellation;
use ng_gateway_xsd::dialect::Dialect;
use ng_proto_iec61850::scl::Limits;
use std::{
    env,
    error::Error,
    fs,
    path::{Path, PathBuf},
    sync::{mpsc, Arc, Mutex},
    thread::Builder,
    time::Duration,
};
use tokio::{runtime::Handle, time::Instant};
use tokio_util::sync::CancellationToken;

async fn private_service(
    auth: &Fixture,
    directory: &Path,
) -> Result<(Arc<EngineeringService>, PathBuf), Box<dyn Error>> {
    let path = directory.join("private-worker");
    fs::copy(env::current_exe()?, &path)?;
    let service = PRIVATE_HARNESS
        .scope(
            path.clone(),
            EngineeringService::new(
                EngineeringSettings {
                    asset_dir: directory.join("assets"),
                    ..EngineeringSettings::default()
                },
                auth.asset_reader(),
                auth.capture_store(),
                Handle::current(),
                Arc::clone(&auth.service) as Arc<dyn AuthenticationAuthority>,
                auth.original_runtime.clone(),
            ),
        )
        .await?;
    assert!(
        service.status().scl_import_available,
        "{:?}",
        service.status()
    );
    Ok((service, path))
}

/// Retire only the private launch image before the original becomes visible.
/// Replay of this acquisition check cannot remove another file.
struct RevokeBeforePublication {
    image: Mutex<Option<PathBuf>>,
    original: PathBuf,
}

impl CaptureBinding for RevokeBeforePublication {
    fn check_runtime(&self) -> NGResult<()> {
        let mut image = self.image.lock().map_err(|_| NGError::ServiceUnavailable)?;
        if let Some(path) = image.take() {
            if self
                .original
                .try_exists()
                .map_err(|e| EngineeringError::io("inspect pending source", e))?
            {
                return Err(NGError::ConfigurationConflict(
                    "original was already visible".into(),
                ));
            }
            fs::remove_file(path)
                .map_err(|error| EngineeringError::io("remove private test image", error))?;
        }
        Ok(())
    }
}

#[tokio::test]
async fn silent_image_loss_before_source_sync_cannot_commit_without_another_observer(
) -> Result<(), Box<dyn Error>> {
    let directory = tempfile::tempdir()?;
    let auth = Fixture::new().await?;
    let principal = auth.ready().await?;
    let assets = directory.path().join("assets");
    let (service, path) = private_service(&auth, directory.path()).await?;
    let source = Source::parse_scl(
        Bytes::from_static(include_bytes!(
            "../../../../ng-gateway-protocols/iec61850/tests/fixtures/scl/engineering.scd"
        )),
        Limits::default(),
    )?;
    let digest = source.digest;
    let (profile, _) = source.scl_input().ok_or("SCL fixture")?;
    let worker = service.validator()?;
    let signal = CancellationToken::new();
    let deadline = Instant::now() + Duration::from_millis(service.settings.request_timeout_ms);
    worker
        .validate(
            Dialect::Scl(profile),
            source.original.clone(),
            service.settings.max_input_bytes,
            &signal,
            deadline,
        )
        .await?;
    let decision = service.authorize_import(&principal).await?;
    let retirement = Arc::new(RevokeBeforePublication {
        image: Mutex::new(Some(path)),
        original: assets.join(format!("{digest}.source")),
    });
    let prior = receipt(&auth.db).await?;
    let trace = Transaction::observe(&auth.writer, |_| true).await?;
    let outcome = service
        .persist(
            &mut Job::admit(&service.jobs, None)?,
            SourceOwner {
                source,
                _model: None,
                _source_admission: None,
            },
            &signal,
            deadline,
            SourceCommit {
                principal: &principal,
                policy_revision: decision.policy_revision,
                binding: Some(Arc::clone(&retirement) as Arc<dyn CaptureBinding>),
            },
        )
        .await;
    let usage = auth.asset_reader().usage().await?;
    let present = assets.join(format!("{digest}.source")).try_exists()?;
    let no_authority = !service.status().scl_import_available;
    assert!(trace.finish().await?.is_empty());
    assert_eq!(receipt(&auth.db).await?, prior);
    assert!(retirement.image.lock().map_err(|_| "image")?.is_none());
    service.shutdown().await?;
    auth.service.stop().await?;
    let rejected = matches!(
        outcome,
        Err(NGError::Engineering(
            EngineeringError::ValidatorUnavailable(_)
        ))
    );
    assert_eq!(
        (rejected, no_authority, usage, present),
        (true, true, (0, 0), false)
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn image_revoked_after_catalog_insert_rolls_back_the_original() -> Result<(), Box<dyn Error>>
{
    let directory = tempfile::tempdir()?;
    let auth = Fixture::new().await?;
    let principal = auth.ready().await?;
    let assets = directory.path().join("assets");
    let (service, path) = private_service(&auth, directory.path()).await?;
    let pending = Source::parse_scl(
        Bytes::from_static(include_bytes!(
            "../../../../ng-gateway-protocols/iec61850/tests/fixtures/scl/engineering.scd"
        )),
        Limits::default(),
    )?;
    let digest = pending.digest;
    let (profile, _) = pending.scl_input().ok_or("SCL test profile")?;
    let worker = Arc::clone(service.validator()?);
    let signal = CancellationToken::new();
    let deadline = Instant::now() + Duration::from_millis(service.settings.request_timeout_ms);
    worker
        .validate(
            Dialect::Scl(profile),
            pending.original.clone(),
            service.settings.max_input_bytes,
            &signal,
            deadline,
        )
        .await?;
    let decision = service.authorize_import(&principal).await?;
    let (resume, rx) = mpsc::sync_channel(1);
    let (ready, inserted) = mpsc::sync_channel(1);
    let prior = receipt(&auth.db).await?;
    let trace = Transaction::observe(&auth.writer, move |event| {
        event != Event::Insert
            || (ready.try_send(()).is_ok() && rx.recv_timeout(Duration::from_secs(5)).is_ok())
    })
    .await?;
    // A suspended synchronous SQLite callback must not own the local
    // Tokio queue that would wake the observer.
    let handle = Handle::current();
    let file = assets.join(format!("{digest}.source"));
    let expected = pending.original.clone();
    let observer = Builder::new().spawn(move || {
        inserted.recv_timeout(Duration::from_secs(5))?;
        if fs::read(file)? != expected.as_ref() {
            return Err("published file was not the validated original".into());
        }
        fs::remove_file(path)?;
        let retired = handle.block_on(
            worker.check_authority(&Cancellation::from(CancellationToken::new()), deadline),
        );
        resume.send(())?;
        Ok::<_, Box<dyn Error + Send + Sync>>(matches!(
            retired,
            Err(EngineeringError::ValidatorUnavailable(_))
        ))
    })?;
    let result = service
        .persist(
            &mut Job::admit(&service.jobs, None)?,
            SourceOwner {
                source: pending,
                _model: None,
                _source_admission: None,
            },
            &signal,
            deadline,
            SourceCommit {
                principal: &principal,
                policy_revision: decision.policy_revision,
                binding: None,
            },
        )
        .await;
    let events = trace.finish().await?;
    assert!(observer
        .join()
        .map_err(|_| "observer panicked")?
        .map_err(|e| e.to_string())?);
    assert_eq!(events, [Event::Insert, Event::Rollback]);
    assert_eq!(receipt(&auth.db).await?, prior);
    assert!(auth.asset_reader().get(digest).await?.is_none());
    let usage = auth.asset_reader().usage().await?;
    let present = assets.join(format!("{digest}.source")).try_exists()?;
    assert!(
        matches!(
            &result,
            Err(NGError::Engineering(
                EngineeringError::ValidatorUnavailable(_)
            ))
        ),
        "unexpected insert result {result:?}, usage={usage:?}, file={present}"
    );
    assert_eq!(usage, (0, 0));
    assert!(!present);
    assert!(!service
        .cache
        .lock()
        .map_err(|_| "cache")?
        .entries
        .contains_key(&digest));
    service.shutdown().await?;
    auth.service.stop().await?;
    Ok(())
}

#[tokio::test]
async fn losing_an_image_retires_only_schema_capabilities() -> Result<(), Box<dyn Error>> {
    let directory = tempfile::tempdir()?;
    let auth = Fixture::new().await?;
    let principal = auth.ready().await?;
    let (service, path) = private_service(&auth, directory.path()).await?;
    let bytes = include_bytes!(
        "../../../../ng-gateway-protocols/iec61850/tests/fixtures/scl/engineering.scd"
    );
    let imported = service
        .import_scl(bytes.to_vec(), principal.clone())
        .await?;
    assert_eq!(
        service
            .preview(imported.digest, 0, 1)
            .await?
            .page
            .total_servers,
        1
    );
    assert!(service
        .cache
        .lock()
        .map_err(|_| "cache")?
        .entries
        .contains_key(&imported.digest));
    let before = auth.asset_reader().usage().await?;
    let worker = service.validator()?;
    let pending = Source::parse_scl(
        Bytes::from([bytes.as_slice(), b"\n"].concat()),
        Limits::default(),
    )?;
    let (profile, _) = pending.scl_input().ok_or("test SCL")?;
    let signal = CancellationToken::new();
    worker
        .validate(
            Dialect::Scl(profile),
            pending.original.clone(),
            service.settings.max_input_bytes,
            &signal,
            Instant::now() + Duration::from_millis(service.settings.request_timeout_ms),
        )
        .await?;
    let decision = service.authorize_import(&principal).await?;
    let stop = CancellationToken::new();
    stop.cancel();
    let deadline = Instant::now() + Duration::from_secs(5);
    assert!(matches!(
        worker
            .check_authority(&Cancellation::from(stop), deadline)
            .await,
        Err(EngineeringError::Stopping)
    ));
    let active = Cancellation::from(CancellationToken::new());
    worker.check_authority(&active, deadline).await?;
    assert!(service.validator_quota_snapshot().validator_ready);
    assert!(service.status().scl_import_available);
    fs::remove_file(&path)?;
    assert!(matches!(
        worker.check_authority(&active, deadline).await,
        Err(EngineeringError::ValidatorUnavailable(_))
    ));
    fs::copy(env::current_exe()?, &path)?;
    assert!(service.validator().is_err());
    assert!(!service.validator_quota_snapshot().validator_ready);
    let status = service.status();
    assert!(
        status.store_available && status.document_import_available && status.mms_capture_available
    );
    assert!(
        !status.scl_import_available
            && !status.nsd_import_available
            && !status.goose_source_plan_available
    );
    assert!(status
        .unavailable_reason
        .is_some_and(|message| message.contains("image disappeared")));
    let digest = pending.digest;
    let committed = service
        .persist(
            &mut Job::admit(&service.jobs, None)?,
            SourceOwner {
                source: pending,
                _model: None,
                _source_admission: None,
            },
            &signal,
            Instant::now() + Duration::from_millis(service.settings.request_timeout_ms),
            SourceCommit {
                principal: &principal,
                policy_revision: decision.policy_revision,
                binding: None,
            },
        )
        .await;
    let cached = service.preview(imported.digest, 0, 1).await;
    let rejected = matches!(
        committed,
        Err(NGError::Engineering(
            EngineeringError::ValidatorUnavailable(_)
        ))
    );
    let blocked = matches!(
        cached,
        Err(NGError::Engineering(
            EngineeringError::ValidatorUnavailable(_)
        ))
    );
    let after = auth.asset_reader().usage().await?;
    let present = directory
        .path()
        .join("assets")
        .join(format!("{digest}.source"))
        .exists();
    assert_eq!(
        service.original(imported.digest).await?.bytes.as_ref(),
        bytes
    );
    let attachment = service
        .import_document(b"still readable".to_vec(), principal)
        .await?;
    assert_eq!(
        service.original(attachment.digest).await?.bytes.as_ref(),
        b"still readable"
    );
    let cached_pending = service
        .cache
        .lock()
        .map_err(|_| "cache")?
        .entries
        .contains_key(&digest);
    service.shutdown().await?;
    auth.service.stop().await?;
    assert_eq!(
        (rejected, blocked, after, present, cached_pending),
        (true, true, before, false, false)
    );
    Ok(())
}
