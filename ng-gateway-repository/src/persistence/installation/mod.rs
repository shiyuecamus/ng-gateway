//! The sole database baseline for a fresh gateway installation.

mod auth;
mod base;
mod catalog;
mod channel;
mod control;
/// Schema and fixed SQLite predicates for durable control discovery.
pub(crate) mod discovery;
mod engineering;
mod resource_quota;
mod revocation;
mod tables;

use ng_gateway_domain::lifecycle::host_build::HostBuildFingerprint;
use rand::{rngs::SysRng, TryRng};
use sea_orm::{
    ConnectionTrait, DatabaseBackend, DatabaseConnection, DatabaseTransaction, DbErr, Statement,
    TransactionTrait,
};
use sha2::{Digest, Sha256};
use uuid::Uuid;

const BOOT_NAME: &str = "boot";
const SQLITE_INTERNAL_NAME_GLOB: &str = "sqlite_*";

/// Initialize an empty SQLite database or verify an existing boot database.
/// The marker binds this schema to the host fingerprint selected at startup.
pub(crate) async fn initialize(
    db: &DatabaseConnection,
    host_build: HostBuildFingerprint,
) -> Result<(), DbErr> {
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
    // A view alone makes the database nonempty. Existing boots require a real marker table.
    if catalog.try_get::<bool>("", "has_user_objects")? {
        if !catalog.try_get::<bool>("", "has_boot_table")? {
            return Err(DbErr::Custom(
                "database is not a boot installation; create a fresh database".into(),
            ));
        }
        verify_existing(&transaction, host_build).await?;
        transaction.commit().await?;
        return Ok(());
    }

    let catalog = catalog::initializers();
    base::create_tables(&transaction, &catalog).await?;
    base::create_indexes(&transaction, &catalog).await?;
    channel::create(&transaction).await?;
    control::create(&transaction).await?;
    discovery::create(&transaction).await?;
    engineering::create(&transaction).await?;
    resource_quota::create(&transaction).await?;
    revocation::create(&transaction).await?;
    base::create_updated_at_triggers(&transaction, &catalog).await?;
    base::seed_data(&transaction, &catalog).await?;
    auth::create(&transaction).await?;

    transaction
        .execute_raw(Statement::from_string(
            DatabaseBackend::Sqlite,
            "CREATE TABLE gateway_boot (name TEXT PRIMARY KEY NOT NULL CHECK(name='boot'), installation_id TEXT NOT NULL CHECK(length(installation_id)=36), build_id TEXT NOT NULL CHECK(length(build_id)=64), schema_hash TEXT NOT NULL CHECK(length(schema_hash)=64), created_at TEXT NOT NULL DEFAULT CURRENT_TIMESTAMP)",
        ))
        .await?;
    let schema_hash = schema_hash(&transaction).await?;
    transaction
        .execute_raw(Statement::from_sql_and_values(
            DatabaseBackend::Sqlite,
            "INSERT INTO gateway_boot(name,installation_id,build_id,schema_hash) VALUES(?,?,?,?)",
            [
                BOOT_NAME.into(),
                new_installation_id()?.to_string().into(),
                host_build.to_string().into(),
                schema_hash.into(),
            ],
        ))
        .await?;
    transaction.commit().await
}

async fn verify_existing(
    db: &DatabaseTransaction,
    host_build: HostBuildFingerprint,
) -> Result<(), DbErr> {
    let rows = db
        .query_all_raw(Statement::from_string(
            DatabaseBackend::Sqlite,
            "SELECT name,installation_id,build_id,schema_hash FROM gateway_boot",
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
        || !row
            .try_get::<String>("", "build_id")?
            .parse::<HostBuildFingerprint>()
            .is_ok_and(|stored| stored == host_build)
        || row.try_get::<String>("", "schema_hash")? != schema_hash(db).await?
    {
        return Err(DbErr::Custom(
            "boot database does not match this executable; create a fresh database".into(),
        ));
    }
    Ok(())
}

fn new_installation_id() -> Result<Uuid, DbErr> {
    let mut bytes = [0u8; 16];
    SysRng
        .try_fill_bytes(&mut bytes)
        .map_err(|_| DbErr::Custom("operating-system entropy is unavailable".into()))?;
    Ok(uuid::Builder::from_random_bytes(bytes).into_uuid())
}

async fn schema_hash(db: &DatabaseTransaction) -> Result<String, DbErr> {
    let objects = db
        .query_all_raw(Statement::from_sql_and_values(
            DatabaseBackend::Sqlite,
            "SELECT type,name,tbl_name,sql FROM sqlite_schema WHERE name NOT GLOB ? ORDER BY type,name",
            [SQLITE_INTERNAL_NAME_GLOB.into()],
        ))
        .await?;
    let mut digest = Sha256::new();
    for object in objects {
        for column in ["type", "name", "tbl_name", "sql"] {
            let value: Option<String> = object.try_get("", column)?;
            let bytes = value.as_deref().unwrap_or("").as_bytes();
            digest.update((bytes.len() as u64).to_be_bytes());
            digest.update(bytes);
        }
    }
    Ok(hex::encode(digest.finalize()))
}

#[cfg(test)]
#[path = "../../../tests/unit/installation.rs"]
mod tests;
