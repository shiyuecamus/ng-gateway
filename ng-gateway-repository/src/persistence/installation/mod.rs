//! The sole database baseline for a fresh gateway installation.

mod auth;
mod base;
mod catalog;
mod channel;
mod control;
/// Schema and fixed SQLite predicates for durable control discovery.
pub(crate) mod discovery;
mod engineering;
mod lifecycle;
mod resource_quota;
mod revocation;
mod tables;

use ng_gateway_domain::lifecycle::{host_build::HostBuildFingerprint, installation::DatabaseOpen};
use rand::{rngs::SysRng, TryRng};
use sea_orm::{
    ConnectionTrait, DatabaseBackend, DatabaseConnection, DatabaseTransaction, DbErr, Statement,
    TransactionTrait,
};
use sha2::{Digest, Sha256};
use uuid::{Builder, Uuid};

const BOOT_NAME: &str = "boot";
const FORMAT_ID: &str = "ng-gateway.sqlite.4";
/// Bound foreign schema material to the known object count plus one rejection row.
// The new format removes label uniqueness, verifies bindings and owns broker receipts.
const CATALOG_LIMIT: i64 = 292 + 1;
/// Independently reviewed catalogue: the frozen v3 schema plus the format marker,
/// exact point endpoints, non-unique display names, feedback rules and denied broker intents.
const EXPECTED_SCHEMA_HASH: &str =
    "4bcee51ec4bb522f914fc6f5aa99307f532ef50b0807eb1a202d2b6fa8649202";
const SQLITE_INTERNAL_NAME_GLOB: &str = "sqlite_*";

/// Verify the selected format or explicitly initialize an empty installation.
pub(crate) async fn initialize(db: &DatabaseConnection, access: DatabaseOpen) -> Result<(), DbErr> {
    if db.get_database_backend() != DatabaseBackend::Sqlite {
        return Err(DbErr::Custom("boot requires SQLite".into()));
    }

    let transaction = db.begin().await?;
    let catalog = transaction
        .query_one_raw(Statement::from_sql_and_values(
            DatabaseBackend::Sqlite,
            "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE name NOT GLOB ?) AS has_user_objects,
                    EXISTS(SELECT 1 FROM sqlite_schema WHERE type='table' AND name='gateway_boot') AS has_boot_table",
            [SQLITE_INTERNAL_NAME_GLOB.into()],
        ))
        .await?
        .ok_or_else(|| DbErr::Custom("SQLite boot catalog is unavailable".into()))?;
    let host_build = match access {
        DatabaseOpen::InitializeEmpty(build) => {
            if catalog.try_get::<bool>("", "has_user_objects")? {
                return Err(DbErr::Custom(
                    "initialization requires an empty SQLite target".into(),
                ));
            }
            build
        }
        DatabaseOpen::Run(_) | DatabaseOpen::Client => {
            if !catalog.try_get::<bool>("", "has_boot_table")? {
                return Err(DbErr::Custom(
                    "database has no Gateway installation; initialize an empty target explicitly"
                        .into(),
                ));
            }
            verify_existing(&transaction).await?;
            return transaction.commit().await;
        }
    };

    let catalog = catalog::initializers();
    base::create_tables(&transaction, &catalog).await?;
    base::create_indexes(&transaction, &catalog).await?;
    channel::create(&transaction).await?;
    control::create(&transaction).await?;
    discovery::create(&transaction).await?;
    engineering::create(&transaction).await?;
    // SQLite must parse statement boundaries itself. A trigger body may contain
    // several statements on separate lines. Only this compiled DDL is trusted.
    transaction
        .execute_unprepared(include_str!("commissioning.sql"))
        .await?;
    resource_quota::create(&transaction).await?;
    revocation::create(&transaction).await?;
    base::create_updated_at_triggers(&transaction, &catalog).await?;
    base::seed_data(&transaction, &catalog).await?;
    auth::create(&transaction).await?;
    lifecycle::create(&transaction).await?;
    transaction.execute_raw(Statement::from_string(DatabaseBackend::Sqlite,
        "CREATE TABLE gateway_writer_witness (singleton INTEGER PRIMARY KEY CHECK(singleton=1), receipt BLOB CHECK(receipt IS NULL OR (typeof(receipt)='blob' AND length(receipt)=16)))"
    )).await?;
    transaction
        .execute_raw(Statement::from_string(
            DatabaseBackend::Sqlite,
            "INSERT INTO gateway_writer_witness(singleton) VALUES(1)",
        ))
        .await?;

    transaction
        .execute_raw(Statement::from_string(
            DatabaseBackend::Sqlite,
        format!("CREATE TABLE gateway_boot (name TEXT PRIMARY KEY NOT NULL CHECK(name='boot'), format_id TEXT NOT NULL CHECK(format_id='{FORMAT_ID}'), installation_id TEXT NOT NULL CHECK(length(installation_id)=36), build_id TEXT NOT NULL CHECK(length(build_id)=64), schema_hash TEXT NOT NULL CHECK(length(schema_hash)=64), created_at TEXT NOT NULL DEFAULT CURRENT_TIMESTAMP)"),
        ))
        .await?;
    let schema_hash = schema_hash(&transaction).await?;
    if schema_hash != EXPECTED_SCHEMA_HASH {
        return Err(DbErr::Custom(format!(
            "new Gateway catalogue differs from the compiled format: {schema_hash}"
        )));
    }
    transaction
        .execute_raw(Statement::from_sql_and_values(
            DatabaseBackend::Sqlite,
            "INSERT INTO gateway_boot(name,format_id,installation_id,build_id,schema_hash) VALUES(?,?,?,?,?)",
            [
                BOOT_NAME.into(),
                FORMAT_ID.into(),
                new_installation_id()?.to_string().into(),
                host_build.to_string().into(),
                schema_hash.into(),
            ],
        ))
        .await?;
    transaction.commit().await
}

async fn verify_existing(db: &DatabaseTransaction) -> Result<(), DbErr> {
    if schema_hash(db).await? != EXPECTED_SCHEMA_HASH {
        return Err(DbErr::Custom(
            "unsupported or modified Gateway database format".into(),
        ));
    }
    let rows = db
        .query_all_raw(Statement::from_string(
            DatabaseBackend::Sqlite,
            "SELECT name,format_id,installation_id,build_id,schema_hash FROM gateway_boot",
        ))
        .await?;
    if rows.len() != 1 {
        return Err(DbErr::Custom("boot marker is missing or invalid".into()));
    }
    let row = &rows[0];
    let installation_id = row.try_get::<String>("", "installation_id")?;
    if !Uuid::parse_str(&installation_id).is_ok_and(|id| !id.is_nil()) {
        return Err(DbErr::Custom(
            "boot installation identity is invalid".into(),
        ));
    }
    if row.try_get::<String>("", "name")? != BOOT_NAME
        || row.try_get::<String>("", "format_id")? != FORMAT_ID
        || row
            .try_get::<String>("", "build_id")?
            .parse::<HostBuildFingerprint>()
            .is_err()
        || row.try_get::<String>("", "schema_hash")? != EXPECTED_SCHEMA_HASH
    {
        return Err(DbErr::Custom(
            "boot database does not match this executable; create a fresh database".into(),
        ));
    }
    let integrity = db
        .query_one_raw(Statement::from_string(
            DatabaseBackend::Sqlite,
            "PRAGMA integrity_check(1)",
        ))
        .await?
        .ok_or_else(|| DbErr::Custom("database integrity unavailable".into()))?;
    if integrity.try_get_by_index::<String>(0)? != "ok"
        || db
            .query_one_raw(Statement::from_string(
                DatabaseBackend::Sqlite,
                "SELECT 1 FROM pragma_foreign_key_check LIMIT 1",
            ))
            .await?
            .is_some()
    {
        return Err(DbErr::Custom(
            "Gateway database integrity check failed".into(),
        ));
    }
    Ok(())
}

fn new_installation_id() -> Result<Uuid, DbErr> {
    let mut bytes = [0u8; 16];
    SysRng
        .try_fill_bytes(&mut bytes)
        .map_err(|_| DbErr::Custom("operating-system entropy is unavailable".into()))?;
    Ok(Builder::from_random_bytes(bytes).into_uuid())
}

async fn schema_hash(db: &DatabaseTransaction) -> Result<String, DbErr> {
    // Schema material is subject to the same per-statement limits as business
    // reads. Hash the original ordered bytes without extending the approved
    // object bound. The installation transaction fixes this small catalogue.
    let mut digest = Sha256::new();
    let mut offset = 0i64;
    let mut maximum = CATALOG_LIMIT;
    while offset < CATALOG_LIMIT {
        maximum = maximum.min(CATALOG_LIMIT - offset);
        let objects=super::read_page(db,&mut maximum,|limit|Statement::from_sql_and_values(
            DatabaseBackend::Sqlite,
            "SELECT type,name,tbl_name,sql FROM sqlite_schema WHERE name NOT GLOB ? ORDER BY type,name LIMIT ? OFFSET ?",
            [SQLITE_INTERNAL_NAME_GLOB.into(),limit.into(),offset.into()]
        )).await?;
        let complete = objects.len() < maximum as usize;
        for object in objects {
            offset += 1;
            for column in ["type", "name", "tbl_name", "sql"] {
                let value: Option<String> = object.try_get("", column)?;
                let bytes = value.as_deref().unwrap_or("").as_bytes();
                digest.update((bytes.len() as u64).to_be_bytes());
                digest.update(bytes);
            }
        }
        if complete {
            break;
        }
    }
    Ok(hex::encode(digest.finalize()))
}

#[cfg(test)]
#[path = "../../../tests/unit/installation.rs"]
mod tests;
