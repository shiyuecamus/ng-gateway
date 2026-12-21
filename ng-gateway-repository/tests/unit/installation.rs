use super::initialize;
use crate::installation::SqliteRepository;
use ng_gateway_domain::{
    enums::common::{EntityType, OsArch, OsType, SourceType},
    lifecycle::{host_build::HostBuildFingerprint, installation::DatabaseOpen},
    rbac::SYSTEM_ADMIN_ROLE_CODE,
    settings::Sqlite,
};
use ng_gateway_models::artifact_platform::{BinaryArch, BinaryOsType};
use ng_gateway_runtime::admission::ByteBudget;
use ng_gateway_sdk::sdk::{SDK_BOOT_CONTRACT, SDK_VERSION};
use ng_gateway_test_support::sqlite::{database_cause, InstalledSqlite};
use sea_orm::{
    sqlx, ConnAcquireErr, ConnectOptions, ConnectionTrait, Database, DatabaseBackend,
    DatabaseConnection, DbErr, RuntimeErr, Statement, TransactionTrait,
};
use sqlx::Error;
use std::error::Error as StdError;

async fn database() -> Result<DatabaseConnection, DbErr> {
    let mut options = ConnectOptions::new("sqlite::memory:");
    options.max_connections(1);
    Database::connect(options).await
}

#[tokio::test]
async fn fresh_boot_creates_final_schema_and_initial_data() -> Result<(), DbErr> {
    let db = database().await?;
    initialize(&db, DatabaseOpen::InitializeEmpty([0x41; 32].into())).await?;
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
    let discovery_indexes = db
        .query_all_raw(Statement::from_string(
            DatabaseBackend::Sqlite,
            "SELECT sql FROM sqlite_schema WHERE name IN ('control_discovery_unresolved','control_discovery_owner_unresolved')",
        ))
        .await?;
    assert_eq!(discovery_indexes.len(), 2);
    for index in discovery_indexes {
        let sql = index.try_get::<String>("", "sql")?;
        assert!(sql.ends_with(" WHERE state NOT IN ('serviceAccepted','partialServiceAccepted','partialProtocolCompleted','protocolSucceeded','protocolRejected','failedBeforeDispatch','cancelled','expired','resolvedByOperator')"), "{sql}");
    }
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
            "SELECT u.username,u.avatar,s.generation,s.bootstrap_required FROM user u JOIN auth_user_state s ON s.user_id=u.id WHERE u.id=1",
        ))
        .await?
        .ok_or_else(|| DbErr::RecordNotFound("boot administrator".into()))?;
    assert_eq!(user.try_get::<String>("", "username")?, "system_admin");
    assert_eq!(user.try_get::<Option<String>>("", "avatar")?, None);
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
    initialize(&db, DatabaseOpen::Run([0x41; 32].into())).await?;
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
    assert!(initialize(&db, DatabaseOpen::Client).await.is_err());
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
        assert!(
            matches!(initialize(&db, DatabaseOpen::Client).await, Err(DbErr::Custom(message))
            if message.contains("has no Gateway installation"))
        );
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
        initialize(&db, DatabaseOpen::InitializeEmpty([0x41; 32].into())).await?;
        db.execute_raw(Statement::from_string(DatabaseBackend::Sqlite, statement))
            .await?;
        // An editor can forge the stored observation but cannot change the
        // executable's independently qualified catalogue digest.
        let transaction = db.begin().await?;
        let forged = super::schema_hash(&transaction).await?;
        transaction.commit().await?;
        db.execute_raw(Statement::from_sql_and_values(
            DatabaseBackend::Sqlite,
            "UPDATE gateway_boot SET schema_hash=?",
            [forged.into()],
        ))
        .await?;
        assert!(initialize(&db, DatabaseOpen::Client).await.is_err());
    }
    Ok(())
}

#[tokio::test]
async fn compatible_build_reopens_and_preserves_creation_provenance() -> Result<(), DbErr> {
    let db = database().await?;
    initialize(&db, DatabaseOpen::InitializeEmpty([0x41; 32].into())).await?;
    let original = boot_identity(&db).await?;
    initialize(&db, DatabaseOpen::Run([0xcd; 32].into())).await?;
    assert_eq!(boot_identity(&db).await?, original);
    assert!(
        initialize(&db, DatabaseOpen::InitializeEmpty([0xcd; 32].into()))
            .await
            .is_err()
    );
    Ok(())
}

#[tokio::test]
async fn file_backed_boot_reopens_without_reseeding() -> Result<(), Box<dyn StdError>> {
    let directory = tempfile::tempdir()?;
    let path = directory.path().join("gateway.db");
    let settings = Sqlite {
        path: path.clone(),
        max_read_connections: 1,
        ..Sqlite::default()
    };
    let budget = ByteBudget::try_new(16 * 1024 * 1024)?;
    let native_baseline = budget.used_bytes();
    let fingerprint = "ab".repeat(32);
    let selected_host = fingerprint.parse::<HostBuildFingerprint>()?;
    assert_eq!(selected_host, [0xab; 32].into());
    assert!(fingerprint
        .to_ascii_uppercase()
        .parse::<HostBuildFingerprint>()
        .is_err());
    let first_repository = SqliteRepository::open(
        &settings,
        budget.clone().into(),
        DatabaseOpen::InitializeEmpty(selected_host),
    )
    .await?;
    let first = InstalledSqlite::fixture_connection(&settings).await?;
    let installation = boot_identity(&first).await?;
    assert_eq!(installation.1, fingerprint);
    check_integrity(&first).await?;
    let installed_policies = administrator_policies(&first).await?;
    let mut expected: Vec<_> = EntityType::all()
        .into_iter()
        .flat_map(|entity| {
            entity
                .operations()
                .into_iter()
                .map(move |operation| (entity.to_string(), operation.to_string()))
        })
        .collect();
    expected.sort_unstable();
    assert_eq!(installed_policies, expected);
    first
        .execute_raw(Statement::from_string(
            DatabaseBackend::Sqlite,
            "UPDATE user SET nickname='Retained Operator' WHERE id=1",
        ))
        .await?;
    drop(first);
    first_repository.close().await?;
    drop(first_repository);
    assert_eq!(budget.used_bytes(), native_baseline);

    let reopened_repository = SqliteRepository::open(
        &settings,
        budget.clone().into(),
        DatabaseOpen::Run([0xcd; 32].into()),
    )
    .await?;
    let reopened = reopened_repository.connection().clone();
    assert_eq!(boot_identity(&reopened).await?, installation);
    check_integrity(&reopened).await?;
    assert_eq!(administrator_policies(&reopened).await?, installed_policies);
    let nickname = reopened
        .query_one_raw(Statement::from_string(
            DatabaseBackend::Sqlite,
            "SELECT nickname FROM user WHERE id=1",
        ))
        .await?
        .ok_or("boot user missing after reopen")?
        .try_get::<String>("", "nickname")?;
    assert_eq!(nickname, "Retained Operator");
    drop(reopened);
    reopened_repository.close().await?;
    drop(reopened_repository);
    assert_eq!(budget.used_bytes(), native_baseline);
    Ok(())
}

/// Verify the original selection, native identity input, and storage failures on an installed file.
#[tokio::test]
async fn startup_driver_catalog() -> Result<(), Box<dyn StdError>> {
    let directory = tempfile::tempdir()?;
    let path = directory.path().join("driver-catalog.db");
    let config = Sqlite {
        path: path.to_str().ok_or("fixture path must be UTF-8")?.into(),
        max_read_connections: 1,
        ..Sqlite::default()
    };
    let budget = ByteBudget::try_new(16 * 1024 * 1024)?;
    let fingerprint = [0x97; 32].into();
    let os = BinaryOsType::Mac;
    let architecture = BinaryArch::Arm64;
    let checksum = "a".repeat(64);
    let installed = SqliteRepository::open(
        &config,
        budget.clone().into(),
        DatabaseOpen::InitializeEmpty(fingerprint),
    )
    .await?;
    assert!(installed
        .driver_artifacts()
        .startup(os, architecture)
        .await?
        .is_empty());
    let db = InstalledSqlite::fixture_connection(&config).await?;
    for (id, driver_type, version, source, target_os, target_arch, digest) in [
        (
            96,
            "modbus",
            "1.1",
            SourceType::Custom,
            os,
            architecture,
            checksum.as_str(),
        ),
        (
            13,
            "modbus",
            "1.0",
            SourceType::BuiltIn,
            os,
            architecture,
            "invalid",
        ),
        (
            41,
            "modbus",
            "1.0",
            SourceType::Custom,
            BinaryOsType::Linux,
            architecture,
            checksum.as_str(),
        ),
        (
            7,
            "modbus",
            "1.0",
            SourceType::Custom,
            os,
            BinaryArch::X86_64,
            checksum.as_str(),
        ),
    ] {
        let inserted = db.execute_raw(Statement::from_sql_and_values(
            DatabaseBackend::Sqlite,
            "INSERT INTO driver (id,name,driver_type,source,version,boot_contract,sdk_version,os_type,os_arch,size,path,checksum,metadata) VALUES (?, 'fixture', ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, '{}')",
            [
                id.into(), driver_type.into(), (source as i16).into(), version.into(),
                SDK_BOOT_CONTRACT.into(), SDK_VERSION.into(), (target_os as i16).into(),
                (target_arch as i16).into(), 4_294_967_296i64.into(),
                format!("/fixture/driver-{id}").into(), digest.into(),
            ],
        )).await?;
        assert_eq!(inserted.rows_affected(), 1);
    }
    let selected = installed
        .driver_artifacts()
        .startup(os, architecture)
        .await?;
    assert_eq!(
        selected.iter().map(|driver| driver.id).collect::<Vec<_>>(),
        [13, 96]
    );
    assert_eq!(selected[0].source, SourceType::BuiltIn);
    assert_eq!(
        selected[0]
            .identity
            .validate()
            .err()
            .ok_or("invalid persisted identity was accepted")?
            .0,
        "checksum must be a lowercase SHA-256 digest",
    );
    let valid = &selected[1];
    assert_eq!(valid.path, "/fixture/driver-96");
    assert_eq!(valid.source, SourceType::Custom);
    assert_eq!(valid.identity.driver_type, "modbus");
    assert_eq!(valid.identity.version, "1.1");
    assert_eq!(valid.identity.boot_contract, SDK_BOOT_CONTRACT);
    assert_eq!(valid.identity.sdk_version, SDK_VERSION);
    assert_eq!(valid.identity.os_type, OsType::from(os));
    assert_eq!(valid.identity.os_arch, OsArch::from(architecture));
    assert_eq!(valid.identity.size, 4_294_967_296);
    assert_eq!(valid.identity.checksum, checksum);
    valid.identity.validate()?;
    drop(db);
    installed.close().await?;
    assert!(matches!(
        installed.driver_artifacts().startup(os, architecture).await,
        Err(error) if matches!(database_cause(&error),
            Some(DbErr::ConnectionAcquire(ConnAcquireErr::ConnectionClosed)))
    ));

    let reopened =
        SqliteRepository::open(&config, budget.into(), DatabaseOpen::Run(fingerprint)).await?;
    let persisted = reopened
        .driver_artifacts()
        .startup(os, architecture)
        .await?;
    assert_eq!(
        persisted.iter().map(|driver| driver.id).collect::<Vec<_>>(),
        [13, 96]
    );
    assert_eq!(persisted[1].identity, valid.identity);
    let db = InstalledSqlite::fixture_connection(&config).await?;
    db.execute_raw(Statement::from_string(
        DatabaseBackend::Sqlite,
        "UPDATE driver SET metadata='not-json' WHERE id=96",
    ))
    .await?;
    assert!(matches!(
        reopened.driver_artifacts().startup(os, architecture).await,
        Err(error) if matches!(database_cause(&error), Some(DbErr::Query(RuntimeErr::SqlxError(error)))
            if matches!(error.as_ref(), Error::ColumnDecode { index, .. } if index.contains("metadata")))
    ));
    drop(db);
    reopened.close().await?;
    Ok(())
}

#[tokio::test]
async fn credentials_survive_catalog_reopen() -> Result<(), Box<dyn StdError>> {
    let directory = tempfile::tempdir()?;
    let path = directory.path().join("credentials.db");
    let config = Sqlite {
        path: path.to_str().ok_or("fixture path must be UTF-8")?.into(),
        max_read_connections: 1,
        ..Sqlite::default()
    };
    let budget = ByteBudget::try_new(16 * 1024 * 1024)?;
    let fingerprint = [0x41; 32].into();
    let installed = SqliteRepository::open(
        &config,
        budget.clone().into(),
        DatabaseOpen::InitializeEmpty(fingerprint),
    )
    .await?;
    let db = InstalledSqlite::fixture_connection(&config).await?;
    let schema = db
        .query_one_raw(Statement::from_string(
            DatabaseBackend::Sqlite,
            "SELECT sql FROM sqlite_schema WHERE type='table' AND name='credentials'",
        ))
        .await?
        .ok_or("missing installed credentials table")?
        .try_get::<String>("", "sql")?;
    // This inert row belongs only to the file-backed boot fixture.
    let inserted = db
        .execute_raw(Statement::from_sql_and_values(
            DatabaseBackend::Sqlite,
            "INSERT INTO credentials(access_token, client_id) VALUES (?, ?)",
            ["fixture-only".into(), "inert-device".into()],
        ))
        .await?;
    assert_eq!(inserted.rows_affected(), 1);
    drop(db);
    installed.close().await?;

    let reopened =
        SqliteRepository::open(&config, budget.into(), DatabaseOpen::Run(fingerprint)).await?;
    let db = reopened.connection().clone();
    let actual = db
        .query_one_raw(Statement::from_string(
            DatabaseBackend::Sqlite,
            "SELECT sql FROM sqlite_schema WHERE type='table' AND name='credentials'",
        ))
        .await?
        .ok_or("missing reopened credentials table")?
        .try_get::<String>("", "sql")?;
    assert_eq!(actual, schema);
    let rows = db
        .query_all_raw(Statement::from_string(
            DatabaseBackend::Sqlite,
            "SELECT id,type,access_token,client_id,certificate,username,password FROM credentials",
        ))
        .await?;
    let [row] = rows.as_slice() else {
        return Err("credentials catalog did not retain exactly one original row".into());
    };
    assert!(row.try_get::<i32>("", "id")? > 0);
    assert_eq!(row.try_get::<i16>("", "type")?, 0);
    assert_eq!(row.try_get::<String>("", "access_token")?, "fixture-only");
    assert_eq!(row.try_get::<String>("", "client_id")?, "inert-device");
    for name in ["certificate", "username", "password"] {
        assert_eq!(row.try_get::<Option<String>>("", name)?, None);
    }
    drop(rows);
    drop(db);
    reopened.close().await?;
    Ok(())
}

async fn administrator_policies(db: &DatabaseConnection) -> Result<Vec<(String, String)>, DbErr> {
    db.query_all_raw(Statement::from_string(
        DatabaseBackend::Sqlite,
        "SELECT ptype,v0,v1,v2,v3,v4,v5 FROM casbin ORDER BY v1,v2",
    ))
    .await?
    .into_iter()
    .map(|rule| {
        assert_eq!(rule.try_get::<String>("", "ptype")?, "p");
        assert_eq!(rule.try_get::<String>("", "v0")?, SYSTEM_ADMIN_ROLE_CODE);
        assert_eq!(rule.try_get::<String>("", "v3")?, "resource");
        assert_eq!(rule.try_get::<Option<String>>("", "v4")?, None);
        assert_eq!(rule.try_get::<Option<String>>("", "v5")?, None);
        Ok((rule.try_get("", "v1")?, rule.try_get("", "v2")?))
    })
    .collect()
}

async fn boot_identity(db: &DatabaseConnection) -> Result<(String, String, String), DbErr> {
    let row = db
        .query_one_raw(Statement::from_string(
            DatabaseBackend::Sqlite,
            "SELECT installation_id,build_id,schema_hash FROM gateway_boot WHERE name='boot'",
        ))
        .await?
        .ok_or_else(|| DbErr::RecordNotFound("gateway boot identity".into()))?;
    Ok((
        row.try_get("", "installation_id")?,
        row.try_get("", "build_id")?,
        row.try_get("", "schema_hash")?,
    ))
}

async fn check_integrity(db: &DatabaseConnection) -> Result<(), DbErr> {
    let integrity = db
        .query_all_raw(Statement::from_string(
            DatabaseBackend::Sqlite,
            "SELECT integrity_check FROM pragma_integrity_check",
        ))
        .await?
        .into_iter()
        .map(|row| row.try_get::<String>("", "integrity_check"))
        .collect::<Result<Vec<_>, _>>()?;
    assert_eq!(integrity, ["ok"]);
    let foreign_keys = db
        .query_all_raw(Statement::from_string(
            DatabaseBackend::Sqlite,
            "SELECT * FROM pragma_foreign_key_check",
        ))
        .await?;
    assert!(
        foreign_keys.is_empty(),
        "boot database has foreign key violations"
    );
    Ok(())
}
