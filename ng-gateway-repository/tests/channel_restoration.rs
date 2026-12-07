//! Restore only bounded amounts of existing SQLite catalogue state at startup.

use ng_gateway_domain::{
    error::{
        storage::{StorageError, WriterError},
        NGError,
    },
    settings::{RuntimeSettings, Sqlite, SqliteWriterSettings},
};
use ng_gateway_repository::installation::SqliteRepository;
use ng_gateway_runtime::admission::ByteBudget;
use ng_gateway_sdk::sdk::{SDK_BOOT_CONTRACT, SDK_VERSION};
use ng_gateway_test_support::sqlite::InstalledSqlite;
use sea_orm::{ConnectionTrait, DatabaseBackend, DatabaseConnection, Statement};
use std::error::Error;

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
        .collect::<Result<_, sea_orm::DbErr>>()?)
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
    let revisions = repository.channel_restoration().prepare_startup().await?;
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
        .prepare_startup()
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
    let revisions = repository.channel_restoration().prepare_startup().await?;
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
        .prepare_startup()
        .await?
        .is_empty());
    fixture_channels(&db, 1).await?;
    assert!(matches!(
        repository.channel_restoration().prepare_startup().await,
        Err(NGError::StorageError(StorageError::Writer(
            WriterError::TooLarge
        )))
    ));
    assert_eq!(catalogue(&db).await?, vec![(1, "active".into(), 7, 7)]);
    db.close().await?;
    repository.close().await?;
    Ok(())
}
