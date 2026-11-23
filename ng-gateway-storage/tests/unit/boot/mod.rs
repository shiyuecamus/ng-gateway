use super::initialize;
use sea_orm::{
    ConnectOptions, ConnectionTrait, Database, DatabaseBackend, DatabaseConnection, DbErr,
    Statement,
};

async fn database() -> Result<DatabaseConnection, DbErr> {
    let mut options = ConnectOptions::new("sqlite::memory:");
    options.max_connections(1);
    Database::connect(options).await
}

#[tokio::test]
async fn fresh_boot_creates_final_schema_and_initial_data() -> Result<(), DbErr> {
    let db = database().await?;
    initialize(&db).await?;
    let tables = db
        .query_all_raw(Statement::from_string(
            DatabaseBackend::Sqlite,
            "SELECT name FROM sqlite_master WHERE type='table' AND name IN ('gateway_boot','seaql_migrations','channel_configuration','control_operation_discovery','auth_user_state') ORDER BY name",
        ))
        .await?;
    let names = tables
        .iter()
        .map(|row| row.try_get::<String>("", "name"))
        .collect::<Result<Vec<_>, _>>()?;
    assert_eq!(
        names,
        [
            "auth_user_state",
            "channel_configuration",
            "control_operation_discovery",
            "gateway_boot"
        ]
    );
    let app_columns = db
        .query_all_raw(Statement::from_string(
            DatabaseBackend::Sqlite,
            "PRAGMA table_info(app)",
        ))
        .await?
        .into_iter()
        .map(|row| row.try_get::<String>("", "name"))
        .collect::<Result<Vec<_>, _>>()?;
    for column in [
        "desired_revision",
        "applied_revision",
        "configuration_state",
        "activation_error",
        "configuration_updated_at",
    ] {
        assert!(app_columns.iter().any(|name| name == column), "{column}");
    }
    let user = db
        .query_one_raw(Statement::from_string(
            DatabaseBackend::Sqlite,
            "SELECT u.username,s.generation,s.bootstrap_required FROM user u JOIN auth_user_state s ON s.user_id=u.id WHERE u.id=1",
        ))
        .await?
        .ok_or_else(|| DbErr::RecordNotFound("boot administrator".into()))?;
    assert_eq!(user.try_get::<String>("", "username")?, "system_admin");
    assert_eq!(user.try_get::<i64>("", "generation")?, 1);
    assert_eq!(user.try_get::<i64>("", "bootstrap_required")?, 1);
    let capacity = db
        .query_one_raw(Statement::from_string(
            DatabaseBackend::Sqlite,
            "SELECT used_operations,used_bytes FROM control_operation_capacity WHERE singleton=1",
        ))
        .await?
        .ok_or_else(|| DbErr::RecordNotFound("boot control capacity".into()))?;
    assert_eq!(capacity.try_get::<i64>("", "used_operations")?, 0);
    assert_eq!(capacity.try_get::<i64>("", "used_bytes")?, 0);
    db.execute_raw(Statement::from_string(
        DatabaseBackend::Sqlite,
        "UPDATE user SET nickname='Operator Changed' WHERE id=1",
    ))
    .await?;
    initialize(&db).await?;
    let nickname = db
        .query_one_raw(Statement::from_string(
            DatabaseBackend::Sqlite,
            "SELECT nickname FROM user WHERE id=1",
        ))
        .await?
        .ok_or_else(|| DbErr::RecordNotFound("boot administrator".into()))?
        .try_get::<String>("", "nickname")?;
    assert_eq!(nickname, "Operator Changed");
    Ok(())
}

#[tokio::test]
async fn prior_database_is_rejected_without_mutation() -> Result<(), DbErr> {
    let db = database().await?;
    db.execute_raw(Statement::from_string(
        DatabaseBackend::Sqlite,
        "CREATE TABLE user(id INTEGER PRIMARY KEY)",
    ))
    .await?;
    assert!(initialize(&db).await.is_err());
    let tables = db
        .query_all_raw(Statement::from_string(
            DatabaseBackend::Sqlite,
            "SELECT name FROM sqlite_master WHERE type='table' AND name NOT LIKE 'sqlite_%'",
        ))
        .await?;
    assert_eq!(tables.len(), 1);
    assert_eq!(tables[0].try_get::<String>("", "name")?, "user");
    Ok(())
}

#[tokio::test]
async fn foreign_view_only_database_is_rejected_without_adoption() -> Result<(), DbErr> {
    for name in ["local_fixture_view", "gateway_boot", "sqliteX_fixture"] {
        let db = database().await?;
        db.execute_raw(Statement::from_string(
            DatabaseBackend::Sqlite,
            format!("CREATE VIEW {name} AS SELECT 7 AS value"),
        ))
        .await?;
        assert!(matches!(initialize(&db).await, Err(DbErr::Custom(message))
            if message.contains("not a boot installation")));
        let objects = db
            .query_all_raw(Statement::from_string(
                DatabaseBackend::Sqlite,
                "SELECT name,type FROM sqlite_schema",
            ))
            .await?;
        assert_eq!(objects.len(), 1);
        assert_eq!(objects[0].try_get::<String>("", "name")?, name);
        assert_eq!(objects[0].try_get::<String>("", "type")?, "view");
    }
    Ok(())
}

#[tokio::test]
async fn schema_drift_is_rejected() -> Result<(), DbErr> {
    for statement in [
        "CREATE TABLE unexpected_schema(id INTEGER PRIMARY KEY)",
        "CREATE VIEW sqliteX_fixture AS SELECT 1 AS value",
    ] {
        let db = database().await?;
        initialize(&db).await?;
        db.execute_raw(Statement::from_string(DatabaseBackend::Sqlite, statement))
            .await?;
        assert!(initialize(&db).await.is_err());
    }
    Ok(())
}

#[tokio::test]
async fn a_different_build_identity_is_rejected() -> Result<(), DbErr> {
    let db = database().await?;
    initialize(&db).await?;
    db.execute_raw(Statement::from_sql_and_values(
        DatabaseBackend::Sqlite,
        "UPDATE gateway_boot SET build_id=? WHERE name='boot'",
        ["f".repeat(64).into()],
    ))
    .await?;
    assert!(initialize(&db).await.is_err());
    Ok(())
}

#[tokio::test]
async fn file_backed_boot_reopens_without_reseeding() -> Result<(), Box<dyn std::error::Error>> {
    let directory = tempfile::tempdir()?;
    let url = format!(
        "sqlite:{}?mode=rwc",
        directory.path().join("gateway.db").display()
    );
    let mut options = ConnectOptions::new(url.clone());
    options.max_connections(1);
    let first = Database::connect(options).await?;
    initialize(&first).await?;
    first
        .execute_raw(Statement::from_string(
            DatabaseBackend::Sqlite,
            "UPDATE user SET nickname='Retained Operator' WHERE id=1",
        ))
        .await?;
    first.close().await?;

    let mut options = ConnectOptions::new(url);
    options.max_connections(1);
    let reopened = Database::connect(options).await?;
    initialize(&reopened).await?;
    let nickname = reopened
        .query_one_raw(Statement::from_string(
            DatabaseBackend::Sqlite,
            "SELECT nickname FROM user WHERE id=1",
        ))
        .await?
        .ok_or("boot user missing after reopen")?
        .try_get::<String>("", "nickname")?;
    assert_eq!(nickname, "Retained Operator");
    reopened.close().await?;
    Ok(())
}
