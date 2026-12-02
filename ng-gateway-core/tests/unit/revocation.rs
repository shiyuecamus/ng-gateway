//! Real SQLite restart, atomicity and lost-waiter evidence for irreversible CRL knowledge.

use super::*;
use ng_gateway_native::revocation::RevocationProvider;
use ng_gateway_runtime::admission::ByteBudget;
use ng_gateway_sdk::{ffi::revocation::NativeRevocationAuthority, revocation::CrlNumber};
use ng_gateway_test_support::sqlite::InstalledSqlite;
use sea_orm::{ConnectionTrait, DatabaseBackend, Statement, TransactionTrait};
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
#[tokio::test]
async fn native_crl_check_reads_the_original_sqlite_floor_without_a_write() -> Result<()> {
    let directory = tempfile::tempdir()?;
    let path = directory.path().join("native-crl-floor.sqlite");
    let repository = InstalledSqlite::open_at(&path).await?;
    let service = Revocations::new(
        repository.revocation_store(),
        RevocationLimits::default(),
        tokio::runtime::Handle::current(),
    )
    .await?;
    let earlier = generation(18, &[0x7f; 20], 9)?;
    let installed = generation(18, &[0x80; 20], 10)?;
    service.admit(vec![installed], context()).await?;
    let original = ByteBudget::try_new(64 * 1024)?;
    let baseline = original.used_bytes();
    let provider = RevocationProvider::new(
        &original,
        tokio::runtime::Handle::current(),
        Arc::<Revocations>::clone(&service),
    )?;
    // SAFETY: The original authority publishes the exact retained table for this test.
    let sdk = ng_gateway_native::budget::HostBudgetProvider::retained_sdk(&original)?;
    let native = unsafe { NativeRevocationAuthority::from_abi(provider.callbacks(), &sdk) }
        .map_err(|status| format!("native CRL retain status {status}"))?;
    native.check(&[installed])?;
    assert!(matches!(
        native.check(&[earlier]),
        Err(DriverError::ValidationError(_))
    ));
    assert!(matches!(
        native.check(&[CrlGeneration {
            fingerprint: [0xff; 32],
            ..installed
        }]),
        Err(DriverError::ValidationError(_))
    ));
    let preview = generation(18, &[0xff; 20], 11)?;
    native.check(&[preview])?;
    assert_eq!(service.state.store.list(10).await?, vec![installed]);
    drop(provider);
    assert!(matches!(
        native.check(&[installed]),
        Err(DriverError::ServiceUnavailable)
    ));
    drop(native);
    drop(sdk);
    assert_eq!(original.used_bytes(), baseline);
    service.shutdown().await?;
    repository.close().await?;
    Ok(())
}

#[tokio::test]
async fn native_revocation_admission_retains_its_original_sqlite_commit_after_waiter_loss(
) -> Result<()> {
    let directory = tempfile::tempdir()?;
    let path = directory.path().join("native-crl-durable.sqlite");
    let (repository, db) = InstalledSqlite::open_at_with_pool(&path).await?;
    let runtime = tokio::runtime::Handle::current();
    let service = Revocations::new(
        repository.revocation_store(),
        RevocationLimits {
            max_pending: 1,
            ..RevocationLimits::default()
        },
        runtime.clone(),
    )
    .await?;
    let original = ByteBudget::try_new(256 * 1024)?;
    let baseline = original.used_bytes();
    let provider = RevocationProvider::new(
        &original,
        runtime.clone(),
        Arc::<Revocations>::clone(&service),
    )?;
    // SAFETY: This fixture retains the complete original authority through initial installation.
    let sdk = ng_gateway_native::budget::HostBudgetProvider::retained_sdk(&original)?;
    let native = unsafe { NativeRevocationAuthority::from_abi(provider.callbacks(), &sdk) }
        .map_err(|status| format!("native CRL admission installation status {status}"))?;
    let native = Arc::new(native);
    let initial = generation(31, &[0x80; 20], 1)?;
    let advanced = generation(31, &[0x81; 20], 2)?;
    native.admit(vec![initial], context()).await?;
    assert_eq!(service.state.store.list(10).await?, vec![initial]);
    assert!(matches!(
        native
            .admit(vec![advanced], Context::new(Instant::now()))
            .await,
        Err(DriverError::Timeout(_))
    ));
    assert_eq!(service.state.store.list(10).await?, vec![initial]);

    let held = db.begin().await?;
    let client = Arc::clone(&native);
    let waiter = tokio::spawn(async move { client.admit(vec![advanced], context()).await });
    tokio::time::timeout(Duration::from_secs(2), async {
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
    held.rollback().await?;
    service.shutdown().await?;
    assert_eq!(service.state.pending.available_permits(), 1);
    assert_eq!(service.state.store.list(10).await?, vec![advanced]);
    drop(native);
    drop(provider);
    drop(sdk);
    drop(service);
    drop(db);
    repository.close().await?;
    tokio::time::timeout(Duration::from_secs(2), async {
        while original.used_bytes() != baseline {
            tokio::task::yield_now().await;
        }
    })
    .await?;

    let reopened = InstalledSqlite::open_at(&path).await?;
    let restored = Revocations::new(
        reopened.revocation_store(),
        RevocationLimits::default(),
        runtime.clone(),
    )
    .await?;
    let restored_provider =
        RevocationProvider::new(&original, runtime, Arc::<Revocations>::clone(&restored))?;
    // SAFETY: This table belongs to the same original host restored from the private SQLite file.
    let restored_budget = ng_gateway_native::budget::HostBudgetProvider::retained_sdk(&original)?;
    let restored_native = unsafe {
        NativeRevocationAuthority::from_abi(restored_provider.callbacks(), &restored_budget)
    }
    .map_err(|status| format!("restored native CRL installation status {status}"))?;
    restored_native.check(&[advanced])?;
    assert!(matches!(
        restored_native.check(&[initial]),
        Err(DriverError::ValidationError(_))
    ));
    restored.shutdown().await?;
    reopened.close().await?;
    Ok(())
}

#[tokio::test]
async fn revocation_generations_survive_restart_and_reject_rollback_conflicts_and_partial_batches(
) -> Result<()> {
    let directory = tempfile::tempdir()?;
    let path = directory.path().join("revocations.sqlite");
    let (repository, db) = InstalledSqlite::open_at_with_pool(&path).await?;
    let service = Revocations::new(
        repository.revocation_store(),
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
    assert_eq!(service.state.store.list(10).await?.len(), 1);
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
    drop(db);
    repository.close().await?;
    let reopened = InstalledSqlite::open_at(&path).await?;
    let restored = Revocations::new(
        reopened.revocation_store(),
        RevocationLimits::default(),
        tokio::runtime::Handle::current(),
    )
    .await?;
    assert!(restored.admit(vec![original], context()).await.is_err());
    restored.admit(vec![latest], context()).await?;
    restored.shutdown().await?;
    reopened.close().await?;
    Ok(())
}

#[tokio::test]
async fn lost_revocation_waiter_retains_count_bytes_and_real_commit_owner() -> Result<()> {
    let directory = tempfile::tempdir()?;
    let (repository, db) =
        InstalledSqlite::open_at_with_pool(&directory.path().join("owned.sqlite")).await?;
    let service = Revocations::new(
        repository.revocation_store(),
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
    assert_eq!(service.state.store.list(10).await?, vec![candidate]);
    repository.close().await?;
    Ok(())
}

/// Native callbacks may be polled on a foreign runtime, with no host Tokio TLS context.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn revocation_callback_binds_its_timer_to_the_host_reactor_without_caller_runtime(
) -> Result<()> {
    let directory = tempfile::tempdir()?;
    let repository =
        InstalledSqlite::open_at(&directory.path().join("foreign-runtime.sqlite")).await?;
    let service = Revocations::new(
        repository.revocation_store(),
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
    repository.close().await?;
    Ok(())
}

/// Concurrent admissions always retain the highest floor; scope capacity never evicts it.
#[tokio::test]
async fn revocation_concurrency_capacity_and_invalid_time_preserve_the_committed_floor(
) -> Result<()> {
    let directory = tempfile::tempdir()?;
    let repository = InstalledSqlite::open_at(&directory.path().join("concurrent.sqlite")).await?;
    let service = Revocations::new(
        repository.revocation_store(),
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
    assert_eq!(service.state.store.list(1).await?, vec![high]);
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
    assert_eq!(service.state.store.list(1).await?, vec![high]);
    service.shutdown().await?;
    repository.close().await?;
    Ok(())
}

/// An unknown storage/commit outcome seals every cached acknowledgment until durable reload.
#[tokio::test]
async fn revocation_storage_failure_fences_cache_and_restart_reloads_only_committed_knowledge(
) -> Result<()> {
    let directory = tempfile::tempdir()?;
    let (repository, db) =
        InstalledSqlite::open_at_with_pool(&directory.path().join("fault.sqlite")).await?;
    let service = Revocations::new(
        repository.revocation_store(),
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
    assert!(matches!(
        service.admit(vec![newer], context()).await,
        Err(DriverError::ConfigurationError(message))
            if message.contains("injected revocation storage failure")
    ));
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
        repository.revocation_store(),
        RevocationLimits::default(),
        tokio::runtime::Handle::current(),
    )
    .await?;
    restored.admit(vec![base], context()).await?;
    assert_eq!(restored.state.store.list(10).await?, vec![base]);
    restored.admit(vec![newer], context()).await?;
    assert_eq!(restored.state.store.list(10).await?, vec![newer]);
    restored.shutdown().await?;
    repository.close().await?;
    Ok(())
}

#[tokio::test]
async fn read_only_review_never_advances_durable_or_cached_revocation_knowledge() -> Result<()> {
    let directory = tempfile::tempdir()?;
    let repository = InstalledSqlite::open_at(&directory.path().join("preview.sqlite")).await?;
    let service = Revocations::new(
        repository.revocation_store(),
        RevocationLimits::default(),
        tokio::runtime::Handle::current(),
    )
    .await?;
    let current = generation(1, &[1], 1)?;
    let newer = generation(1, &[2], 2)?;
    service.admit(vec![current], context()).await?;
    service.check(&[newer])?;
    assert_eq!(service.state.store.list(16).await?, vec![current]);
    service.check(&[current])?;
    service.admit(vec![newer], context()).await?;
    assert!(
        matches!(service.check(&[current]), Err(DriverError::ValidationError(message)) if message.contains("rollback"))
    );
    assert_eq!(service.state.store.list(16).await?, vec![newer]);
    let mut expired = newer;
    expired.next_update = Utc::now().timestamp();
    assert!(service.check(&[expired]).is_err());
    service.shutdown().await?;
    repository.close().await?;
    Ok(())
}
