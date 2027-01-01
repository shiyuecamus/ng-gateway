//! Restore only bounded amounts of existing SQLite catalogue state at startup.

use ng_gateway_domain::{
    error::{
        storage::{StorageError, WriterError},
        NGError,
    },
    lifecycle::StartupContext,
    ports::{
        channel_activation::{ActivationProgress, ActivationUpdate},
        channel_restoration::{PendingRevision, ReactivationRuntime},
        topology::ChannelTopologyInput,
    },
    settings::{RuntimeSettings, Sqlite, SqliteWriterSettings},
};
use ng_gateway_repository::installation::SqliteRepository;
use ng_gateway_runtime::admission::ByteBudget;
use ng_gateway_sdk::sdk::{SDK_BOOT_CONTRACT, SDK_VERSION};
use ng_gateway_test_support::sqlite::{startup_context, InstalledSqlite};
use sea_orm::{ConnectionTrait, DatabaseBackend, DatabaseConnection, DbErr, Statement};
use std::error::Error;
use tokio_util::sync::CancellationToken;

async fn fixture_channels(db: &DatabaseConnection, channels: i32) -> Result<(), Box<dyn Error>> {
    db.execute_raw(Statement::from_sql_and_values(
        DatabaseBackend::Sqlite,
        "INSERT INTO driver(id,name,driver_type,source,version,boot_contract,sdk_version,os_type,os_arch,size,path,checksum,metadata) VALUES(1,'fixture','fixture',0,'1.0.0',?,?,2,1,1,'/fixture/driver',?,'{}')",
        [SDK_BOOT_CONTRACT.into(), SDK_VERSION.into(), "a".repeat(64).into()],
    ))
    .await?;
    for id in 1..=channels {
        db.execute_raw(Statement::from_sql_and_values(
            DatabaseBackend::Sqlite,
            "INSERT INTO channel(id,driver_id,name,connection_policy,driver_config) VALUES(?,1,?,'{}','{}')",
            [id.into(), format!("fixture-{id}").into()],
        ))
        .await?;
        db.execute_raw(Statement::from_sql_and_values(
            DatabaseBackend::Sqlite,
            "INSERT INTO channel_configuration(channel_id,desired_revision,applied_revision,state) VALUES(?,7,7,'active')",
            [id.into()],
        ))
        .await?;
    }
    Ok(())
}

async fn reopened(
    installed: &InstalledSqlite,
    max_work: usize,
    completion_work: usize,
) -> Result<(SqliteRepository, DatabaseConnection), Box<dyn Error>> {
    let writer = SqliteWriterSettings {
        max_work,
        completion_work,
        recovery_batch: 1,
        ..SqliteWriterSettings::default()
    };
    writer.validate()?;
    let config = Sqlite {
        path: installed.path().to_path_buf(),
        writer,
        ..Sqlite::default()
    };
    let original = ByteBudget::try_new(RuntimeSettings::default().storage_bytes)?;
    Ok(InstalledSqlite::open_with_pool(&config, original, [0x41; 32].into()).await?)
}

async fn catalogue(
    db: &DatabaseConnection,
) -> Result<Vec<(i32, String, i64, i64)>, Box<dyn Error>> {
    let rows = db
        .query_all_raw(Statement::from_string(
            DatabaseBackend::Sqlite,
            "SELECT channel_id,state,desired_revision,applied_revision FROM channel_configuration ORDER BY channel_id",
        ))
        .await?;
    Ok(rows
        .into_iter()
        .map(|row| {
            Ok((
                row.try_get("", "channel_id")?,
                row.try_get("", "state")?,
                row.try_get("", "desired_revision")?,
                row.try_get("", "applied_revision")?,
            ))
        })
        .collect::<Result<_, DbErr>>()?)
}

fn startup() -> Result<StartupContext, Box<dyn Error>> {
    Ok(startup_context(&ByteBudget::try_new(128 * 1024)?)?)
}

/// Observe whether the exact restored topology reached the existing validation boundary.
struct RestoreValidation {
    called: bool,
    stop: CancellationToken,
}

impl ReactivationRuntime for RestoreValidation {
    fn stop_signal(&self) -> CancellationToken {
        self.stop.clone()
    }

    fn validate(&mut self, _: ChannelTopologyInput) -> Result<(), NGError> {
        self.called = true;
        Ok(())
    }

    fn discard_validation(&mut self) {}

    fn check_stopping(&self) -> Result<(), NGError> {
        if self.stop.is_cancelled() {
            return Err(NGError::ServiceUnavailable);
        }
        Ok(())
    }
}

#[tokio::test]
async fn startup_restores_more_than_one_ordinary_writer_quantum() -> Result<(), Box<dyn Error>> {
    let installed = InstalledSqlite::new().await?;
    let (repository, db) = InstalledSqlite::open_at_with_pool(installed.path()).await?;
    fixture_channels(&db, 23).await?;
    db.close().await?;
    repository.close().await?;

    // 32 ordinary work units can stage at most ten complete channels per transaction.
    let (repository, db) = reopened(&installed, 64, 32).await?;
    let revisions = repository
        .channel_restoration()
        .prepare_startup(&startup()?)
        .await?;
    assert_eq!(
        revisions
            .iter()
            .map(|row| (row.channel_id, row.revision))
            .collect::<Vec<_>>(),
        (1..=23).map(|id| (id, 7)).collect::<Vec<_>>(),
    );
    assert_eq!(
        catalogue(&db).await?,
        (1..=23)
            .map(|id| (id, "pending".into(), 7, 7))
            .collect::<Vec<_>>(),
    );
    db.close().await?;
    repository.close().await?;
    Ok(())
}

#[tokio::test]
async fn pending_startup_revisions_retain_the_installed_budget() -> Result<(), Box<dyn Error>> {
    let installed = InstalledSqlite::new().await?;
    let original = ByteBudget::try_new(RuntimeSettings::default().storage_bytes)?;
    let config = Sqlite {
        path: installed.path().to_path_buf(),
        ..Sqlite::default()
    };
    let (repository, db) =
        InstalledSqlite::open_with_pool(&config, original.clone(), [0x41; 32].into()).await?;
    fixture_channels(&db, 300).await?;
    let restoration = repository.channel_restoration();
    let revisions = restoration.prepare_startup(&startup()?).await?;
    assert_eq!(revisions.len(), 300);
    let retained = original.used_bytes();
    drop(revisions);
    let released = retained.saturating_sub(original.used_bytes());
    assert!(
        released >= 300 * size_of::<PendingRevision>(),
        "releasing startup revisions returned {released} bytes to the installed owner"
    );
    db.close().await?;
    repository.close().await?;
    Ok(())
}

#[tokio::test]
async fn large_channel_restore_checks_work_before_native_validation() -> Result<(), Box<dyn Error>>
{
    let installed = InstalledSqlite::new().await?;
    let (repository, db) = InstalledSqlite::open_at_with_pool(installed.path()).await?;
    fixture_channels(&db, 1).await?;
    db.execute_unprepared(
        "INSERT INTO device(id,channel_id,device_name,device_type) VALUES(1,1,'test','test')",
    )
    .await?;
    db.execute_unprepared("WITH RECURSIVE points(n) AS (SELECT 1 UNION ALL SELECT n+1 FROM points WHERE n<48) INSERT INTO point(device_id,name,key,driver_config) SELECT 1,'point-' || n,CAST(n AS TEXT),'{}' FROM points")
        .await?;
    db.close().await?;
    repository.close().await?;

    let (repository, db) = reopened(&installed, 64, 32).await?;
    let restoration = repository.channel_restoration();
    let context = startup()?;
    context.cancellation.cancel();
    assert!(matches!(
        restoration.prepare_startup(&context).await,
        Err(NGError::StartupInterrupted(_))
    ));
    assert_eq!(catalogue(&db).await?, vec![(1, "active".into(), 7, 7)]);

    let roster = restoration.prepare_startup(&startup()?).await?;
    assert_eq!(roster.len(), 1);
    let mut validation = RestoreValidation {
        called: false,
        stop: CancellationToken::new(),
    };
    assert!(matches!(
        restoration
            .prepare_reactivation(1, 7, &mut validation)
            .await,
        Err(NGError::StorageError(StorageError::Writer(
            WriterError::TooLarge
        )))
    ));
    assert!(!validation.called);
    assert_eq!(catalogue(&db).await?, vec![(1, "pending".into(), 7, 7)]);
    db.close().await?;
    repository.close().await?;
    Ok(())
}

#[tokio::test]
async fn later_page_failure_returns_no_activation_roster_and_restart_refences_every_channel(
) -> Result<(), Box<dyn Error>> {
    let installed = InstalledSqlite::new().await?;
    let (repository, db) = reopened(&installed, 64, 32).await?;
    fixture_channels(&db, 23).await?;
    db.execute_raw(Statement::from_string(
        DatabaseBackend::Sqlite,
        "CREATE TRIGGER interrupt_restore BEFORE UPDATE ON channel_configuration          WHEN OLD.channel_id=12 AND NEW.state='pending'          BEGIN SELECT RAISE(ABORT,'fixture restore failure'); END",
    ))
    .await?;
    assert!(repository
        .channel_restoration()
        .prepare_startup(&startup()?)
        .await
        .is_err());
    let expected =
        (1..=23).map(|id| (id, if id <= 10 { "pending" } else { "active" }.into(), 7, 7));
    assert_eq!(catalogue(&db).await?, expected.collect::<Vec<_>>());
    db.execute_raw(Statement::from_string(
        DatabaseBackend::Sqlite,
        "DROP TRIGGER interrupt_restore",
    ))
    .await?;
    db.close().await?;
    repository.close().await?;

    let (repository, db) = reopened(&installed, 64, 32).await?;
    let revisions = repository
        .channel_restoration()
        .prepare_startup(&startup()?)
        .await?;
    assert_eq!(revisions.len(), 23);
    assert_eq!(
        catalogue(&db).await?,
        (1..=23)
            .map(|id| (id, "pending".into(), 7, 7))
            .collect::<Vec<_>>(),
    );
    db.close().await?;
    repository.close().await?;
    Ok(())
}

#[tokio::test]
async fn writer_below_one_revision_proves_empty_or_fails_before_mutation(
) -> Result<(), Box<dyn Error>> {
    let installed = InstalledSqlite::new().await?;
    let (repository, db) = reopened(&installed, 2, 1).await?;
    assert!(repository
        .channel_restoration()
        .prepare_startup(&startup()?)
        .await?
        .is_empty());
    fixture_channels(&db, 1).await?;
    assert!(matches!(
        repository
            .channel_restoration()
            .prepare_startup(&startup()?)
            .await,
        Err(NGError::StorageError(StorageError::Writer(
            WriterError::TooLarge
        )))
    ));
    assert_eq!(catalogue(&db).await?, vec![(1, "active".into(), 7, 7)]);
    db.close().await?;
    repository.close().await?;
    Ok(())
}

#[tokio::test]
async fn late_acknowledgement_cannot_complete_a_retry_or_another_boot() -> Result<(), Box<dyn Error>>
{
    let installed = InstalledSqlite::new().await?;
    let (repository, db) = InstalledSqlite::open_at_with_pool(installed.path()).await?;
    fixture_channels(&db, 1).await?;
    let store = repository.channel_activation_store();
    let original = store.update(1, 7, ActivationUpdate::Activating).await?;
    store
        .update(
            1,
            7,
            ActivationUpdate::Failed(original, "simulated installation error"),
        )
        .await?;
    let next = store.update(1, 7, ActivationUpdate::Activating).await?;
    assert_eq!(next.number, original.number + 1);
    assert!(store.progress(original).await.is_err());
    assert_eq!(store.progress(next).await?, ActivationProgress::Installing);
    let stale = store.update(1, 7, ActivationUpdate::Active(original)).await;
    assert!(matches!(
        stale.map_err(NGError::from),
        Err(NGError::ConfigurationConflict(_))
    ));
    assert_eq!(catalogue(&db).await?, vec![(1, "activating".into(), 7, 7)]);
    store
        .update(1, 7, ActivationUpdate::Confirming(next))
        .await?;
    store
        .update(
            1,
            7,
            ActivationUpdate::Blocked(next, "grant store unavailable"),
        )
        .await?;
    assert_eq!(store.progress(next).await?, ActivationProgress::Blocked);
    assert!(store
        .update(1, 7, ActivationUpdate::Activating)
        .await
        .is_err());
    assert_eq!(catalogue(&db).await?, vec![(1, "blocked".into(), 7, 7)]);
    drop(store);
    db.close().await?;
    repository.close().await?;
    let (repository, db) = reopened(&installed, 64, 32).await?;
    repository
        .channel_restoration()
        .prepare_startup(&startup()?)
        .await?;
    let store = repository.channel_activation_store();
    let restored = store.update(1, 7, ActivationUpdate::Activating).await?;
    assert_eq!(restored.number, next.number + 1);
    assert_ne!(restored.boot_id, next.boot_id);
    assert!(store.progress(next).await.is_err());
    store
        .update(
            1,
            7,
            ActivationUpdate::Blocked(restored, "simulated interruption"),
        )
        .await?;
    store
        .update(1, 7, ActivationUpdate::Confirming(restored))
        .await?;
    assert_eq!(
        store.progress(restored).await?,
        ActivationProgress::Confirming
    );
    let old = store.update(1, 7, ActivationUpdate::Active(next)).await;
    assert!(matches!(
        old.map_err(NGError::from),
        Err(NGError::ConfigurationConflict(_))
    ));
    store
        .update(1, 7, ActivationUpdate::Active(restored))
        .await?;
    assert_eq!(store.progress(restored).await?, ActivationProgress::Active);
    assert!(store
        .update(1, 7, ActivationUpdate::Blocked(restored, "late"))
        .await
        .is_err());
    assert_eq!(store.progress(restored).await?, ActivationProgress::Active);
    let attempts=db.query_all_raw(Statement::from_string(DatabaseBackend::Sqlite,
        "SELECT phase,finished_ms FROM activation_attempt WHERE channel_id=1 AND revision=7 ORDER BY attempt")).await?;
    let states = attempts
        .iter()
        .map(|row| row.try_get::<String>("", "phase"))
        .collect::<Result<Vec<_>, _>>()?;
    assert_eq!(states, ["failed", "interrupted", "active"]);
    for row in attempts {
        assert!(row.try_get::<i64>("", "finished_ms")? > 0);
    }
    db.close().await?;
    repository.close().await?;
    Ok(())
}
