//! A rejected foreign database is never adopted or silently rewritten.
use ng_gateway_domain::{
    error::{init::InitContextError, NGError},
    lifecycle::installation::DatabaseOpen,
    settings::Settings,
};
use ng_gateway_models::lifecycle::StartupStage;
use ng_gateway_repository::installation::SqliteRepository;
use ng_gateway_runtime::admission::ByteBudget;
use ng_gateway_test_support::sqlite::database_cause;
use sea_orm::{ConnectionTrait, Database, DatabaseBackend, DbErr, Statement};
use std::{error::Error, fs};

#[tokio::test]
async fn rejected_boot_retains_original_cause_after_pool_retirement() -> Result<(), Box<dyn Error>>
{
    let directory = tempfile::tempdir()?;
    let path = directory.path().join("foreign.db");
    let url = format!("sqlite:{}?mode=rwc", path.display());
    let database = Database::connect(&url).await?;
    database
        .execute_raw(Statement::from_string(
            DatabaseBackend::Sqlite,
            "CREATE TABLE foreign_data (id INTEGER PRIMARY KEY, value TEXT NOT NULL)".to_string(),
        ))
        .await?;
    database
        .execute_raw(Statement::from_string(
            DatabaseBackend::Sqlite,
            "INSERT INTO foreign_data(id,value) VALUES(7,'original')".to_string(),
        ))
        .await?;
    database.close().await?;
    let config = directory.path().join("gateway.toml");
    fs::write(
        &config,
        format!("[db.sqlite]\npath={:?}\n", path.to_string_lossy()),
    )?;
    let original = {
        let root = ByteBudget::control_bytes().expect("test root layout");
        ByteBudget::try_new(
            root.checked_add(16 * 1024 * 1024)
                .expect("test quota total"),
        )
        .expect("test budget admission")
    };
    let settings = Settings::new(config.to_string_lossy().into_owned())?;
    let result = SqliteRepository::open(
        &settings.db.sqlite,
        original.clone().into(),
        DatabaseOpen::Client,
    )
    .await;
    let error = match result {
        Err(InitContextError::Component {
            stage: "database boot",
            cause,
        }) => cause,
        _ => {
            return Err(
                "foreign database was adopted or lost its typed initialization error".into(),
            )
        }
    };
    let typed = error
        .downcast_ref::<NGError>()
        .ok_or("original initialization cause was formatted away")?;
    assert!(matches!(typed, NGError::ApplicationStartup(failure)
        if failure.stage == StartupStage::Database && failure.cleanup.is_none()
        && matches!(&failure.primary, NGError::StorageError(error)
            if matches!(database_cause(error), Some(DbErr::Custom(message))
                if message.contains("has no Gateway installation")))));
    let reopened = Database::connect(&url).await?;
    let row = reopened
        .query_one_raw(Statement::from_string(
            DatabaseBackend::Sqlite,
            "SELECT value FROM foreign_data WHERE id=7".to_string(),
        ))
        .await?
        .ok_or("foreign data disappeared")?;
    assert_eq!(row.try_get::<String>("", "value")?, "original");
    let tables = reopened
        .query_all_raw(Statement::from_string(
            DatabaseBackend::Sqlite,
            "SELECT name FROM sqlite_master WHERE type='table' AND name NOT LIKE 'sqlite_%'"
                .to_string(),
        ))
        .await?;
    assert_eq!(tables.len(), 1);
    reopened.close().await?;
    Ok(())
}
