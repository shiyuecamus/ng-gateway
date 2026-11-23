//! Real SQLite restart, atomicity and lost-waiter evidence for irreversible CRL knowledge.

use super::*;
use ng_gateway_sdk::revocation::CrlNumber;
use sea_orm::{ConnectOptions, ConnectionTrait, Database, DatabaseBackend, Statement};
use std::{error::Error, time::Duration};
use tokio_util::sync::CancellationToken;

type Result<T> = std::result::Result<T, Box<dyn Error>>;

fn context() -> Context {
    Context {
        deadline: Instant::now() + Duration::from_secs(5),
        cancel: CancellationToken::new(),
    }
}
fn generation(scope: u8, number: &[u8], fingerprint: u8) -> Result<CrlGeneration> {
    let now = Utc::now().timestamp();
    Ok(CrlGeneration {
        scope: [scope; 32],
        number: CrlNumber::try_from(number)?,
        fingerprint: [fingerprint; 32],
        this_update: now - 1,
        next_update: now + 60,
    })
}
async fn database(path: &std::path::Path) -> Result<DatabaseConnection> {
    let mut options = ConnectOptions::new(format!("sqlite://{}?mode=rwc", path.display()));
    options.max_connections(1);
    let db = Database::connect(options).await?;
    ng_gateway_storage::boot::initialize(&db).await?;
    Ok(db)
}

#[tokio::test]
async fn revocation_generations_survive_restart_and_reject_rollback_conflicts_and_partial_batches(
) -> Result<()> {
    let directory = tempfile::tempdir()?;
    let path = directory.path().join("revocations.sqlite");
    let db = database(&path).await?;
    let service = Revocations::new(
        db.clone(),
        RevocationLimits::default(),
        tokio::runtime::Handle::current(),
    )
    .await?;
    let original = generation(1, &[1], 1)?;
    service.admit(vec![original], context()).await?;
    let latest = generation(1, &[0x80; 20], 2)?;
    service.admit(vec![latest], context()).await?;
    assert!(
        matches!(service.admit(vec![original],context()).await,Err(DriverError::ConfigurationError(message)) if message.contains("rollback"))
    );
    let conflict = CrlGeneration {
        fingerprint: [3; 32],
        ..latest
    };
    assert!(
        matches!(service.admit(vec![conflict],context()).await,Err(DriverError::ConfigurationError(message)) if message.contains("conflicting"))
    );
    let sibling = generation(2, &[1], 1)?;
    assert!(service
        .admit(vec![sibling, original], context())
        .await
        .is_err());
    assert_eq!(RevocationRepository::list(&db, 10).await?.len(), 1);
    service.admit(vec![latest], context()).await?;
    assert!(db
        .execute_raw(Statement::from_string(
            DatabaseBackend::Sqlite,
            "DELETE FROM security_crl_generation"
        ))
        .await
        .is_err());
    service.shutdown().await?;
    drop(service);
    db.close().await?;
    let reopened = database(&path).await?;
    let restored = Revocations::new(
        reopened,
        RevocationLimits::default(),
        tokio::runtime::Handle::current(),
    )
    .await?;
    assert!(restored.admit(vec![original], context()).await.is_err());
    restored.admit(vec![latest], context()).await?;
    restored.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn lost_revocation_waiter_retains_count_bytes_and_real_commit_owner() -> Result<()> {
    let directory = tempfile::tempdir()?;
    let db = database(&directory.path().join("owned.sqlite")).await?;
    let service = Revocations::new(
        db.clone(),
        RevocationLimits {
            max_pending: 1,
            ..RevocationLimits::default()
        },
        tokio::runtime::Handle::current(),
    )
    .await?;
    let held = db.begin().await?;
    let owner = Arc::clone(&service);
    let candidate = generation(7, &[2], 3)?;
    let waiter = tokio::spawn(async move { owner.admit(vec![candidate], context()).await });
    tokio::time::timeout(Duration::from_secs(1), async {
        loop {
            if service.state.floor.read().is_ok_and(|floor| floor.updating) {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await?;
    waiter.abort();
    assert!(waiter.await.is_err_and(|failure| failure.is_cancelled()));
    assert_eq!(service.state.pending.available_permits(), 0);
    assert!(service.state.bytes.available_permits() < service.state.limits.max_pending_bytes);
    held.rollback().await?;
    service.shutdown().await?;
    assert_eq!(service.state.pending.available_permits(), 1);
    assert_eq!(
        service.state.bytes.available_permits(),
        service.state.limits.max_pending_bytes
    );
    assert_eq!(RevocationRepository::list(&db, 10).await?, vec![candidate]);
    Ok(())
}

/// Native callbacks may be polled on a foreign runtime, with no host Tokio TLS context.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn revocation_callback_binds_its_timer_to_the_host_reactor_without_caller_runtime(
) -> Result<()> {
    let directory = tempfile::tempdir()?;
    let db = database(&directory.path().join("foreign-runtime.sqlite")).await?;
    let service = Revocations::new(
        db,
        RevocationLimits::default(),
        tokio::runtime::Handle::current(),
    )
    .await?;
    let owner = Arc::clone(&service);
    let candidate = generation(9, &[3], 5)?;
    let caller = std::thread::spawn(move || {
        futures::executor::block_on(owner.admit(vec![candidate], context()))
    });
    tokio::task::spawn_blocking(move || {
        caller
            .join()
            .map_err(|_| "foreign-runtime callback panicked")
    })
    .await???;
    service.admit(vec![candidate], context()).await?;
    service.shutdown().await?;
    Ok(())
}

/// Concurrent admissions always retain the highest floor; scope capacity never evicts it.
#[tokio::test]
async fn revocation_concurrency_capacity_and_invalid_time_preserve_the_committed_floor(
) -> Result<()> {
    let directory = tempfile::tempdir()?;
    let db = database(&directory.path().join("concurrent.sqlite")).await?;
    let service = Revocations::new(
        db.clone(),
        RevocationLimits {
            max_scopes: 1,
            ..RevocationLimits::default()
        },
        tokio::runtime::Handle::current(),
    )
    .await?;
    let base = generation(1, &[1], 1)?;
    service.admit(vec![base], context()).await?;
    let low = CrlGeneration {
        number: CrlNumber::try_from(&[2][..])?,
        fingerprint: [2; 32],
        ..base
    };
    let high = CrlGeneration {
        number: CrlNumber::try_from(&[3][..])?,
        fingerprint: [3; 32],
        ..base
    };
    let (lower, higher) = tokio::join!(
        service.admit(vec![low], context()),
        service.admit(vec![high], context())
    );
    higher?;
    if let Err(cause) = lower {
        assert!(
            matches!(cause,DriverError::ConfigurationError(message) if message.contains("rollback"))
        );
    }
    assert_eq!(RevocationRepository::list(&db, 1).await?, vec![high]);
    assert!(service
        .admit(vec![generation(2, &[1], 1)?], context())
        .await
        .is_err());
    let future = CrlGeneration {
        this_update: Utc::now().timestamp() + 5,
        next_update: Utc::now().timestamp() + 60,
        ..high
    };
    assert!(service.admit(vec![future], context()).await.is_err());
    let expired = CrlGeneration {
        next_update: Utc::now().timestamp(),
        ..high
    };
    assert!(service.admit(vec![expired], context()).await.is_err());
    service.admit(vec![high], context()).await?;
    assert_eq!(RevocationRepository::list(&db, 1).await?, vec![high]);
    service.shutdown().await?;
    Ok(())
}

/// An unknown storage/commit outcome seals every cached acknowledgment until durable reload.
#[tokio::test]
async fn revocation_storage_failure_fences_cache_and_restart_reloads_only_committed_knowledge(
) -> Result<()> {
    let directory = tempfile::tempdir()?;
    let db = database(&directory.path().join("fault.sqlite")).await?;
    let service = Revocations::new(
        db.clone(),
        RevocationLimits::default(),
        tokio::runtime::Handle::current(),
    )
    .await?;
    let base = generation(1, &[1], 1)?;
    service.admit(vec![base], context()).await?;
    db.execute_raw(Statement::from_string(DatabaseBackend::Sqlite,"CREATE TEMP TRIGGER injected_revocation_failure BEFORE UPDATE ON security_crl_generation BEGIN SELECT RAISE(ABORT,'injected revocation storage failure'); END")).await?;
    let newer = CrlGeneration {
        number: CrlNumber::try_from(&[2][..])?,
        fingerprint: [2; 32],
        ..base
    };
    assert!(service.admit(vec![newer], context()).await.is_err());
    assert!(matches!(
        service.admit(vec![base], context()).await,
        Err(DriverError::ServiceUnavailable)
    ));
    service.shutdown().await?;
    db.execute_raw(Statement::from_string(
        DatabaseBackend::Sqlite,
        "DROP TRIGGER injected_revocation_failure",
    ))
    .await?;
    let restored = Revocations::new(
        db.clone(),
        RevocationLimits::default(),
        tokio::runtime::Handle::current(),
    )
    .await?;
    restored.admit(vec![base], context()).await?;
    assert_eq!(RevocationRepository::list(&db, 10).await?, vec![base]);
    restored.admit(vec![newer], context()).await?;
    assert_eq!(RevocationRepository::list(&db, 10).await?, vec![newer]);
    restored.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn read_only_review_never_advances_durable_or_cached_revocation_knowledge() -> Result<()> {
    let directory = tempfile::tempdir()?;
    let db = database(&directory.path().join("preview.sqlite")).await?;
    let service = Revocations::new(
        db.clone(),
        RevocationLimits::default(),
        tokio::runtime::Handle::current(),
    )
    .await?;
    let current = generation(1, &[1], 1)?;
    let newer = generation(1, &[2], 2)?;
    service.admit(vec![current], context()).await?;
    service.check(&[newer])?;
    assert_eq!(RevocationRepository::list(&db, 16).await?, vec![current]);
    service.check(&[current])?;
    service.admit(vec![newer], context()).await?;
    assert!(
        matches!(service.check(&[current]), Err(DriverError::ValidationError(message)) if message.contains("rollback"))
    );
    assert_eq!(RevocationRepository::list(&db, 16).await?, vec![newer]);
    let mut expired = newer;
    expired.next_update = Utc::now().timestamp();
    assert!(service.check(&[expired]).is_err());
    service.shutdown().await?;
    Ok(())
}
