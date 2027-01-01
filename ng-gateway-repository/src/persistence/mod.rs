//! Private SQLite row representations and database mappings.

pub(super) mod access;
pub(super) mod app;
pub(super) mod app_configuration;
pub(super) mod app_ext;
pub(super) mod app_sub;
pub(crate) mod artifact_catalog;
pub(super) mod auth_session;
mod auth_write;
pub(super) mod branding;
pub(super) mod casbin;
pub(super) mod configuration_state;
pub(super) mod control_verification;
pub(super) mod engineering_asset;
pub(super) mod installation;
pub(super) mod integer_enum;
pub(super) mod menu;
pub(super) mod plugin;
pub(super) mod read_snapshot;
pub(super) mod resource_quota;
pub(super) mod role;

pub(super) mod action;
pub(super) mod channel;
pub(super) mod channel_configuration;
pub(super) mod device;
pub(super) mod driver;
pub(super) mod point;
pub(crate) mod relation;
pub(super) mod topology;
pub(crate) mod user;

use ng_gateway_domain::error::{storage::StorageError, PolicyError, StorageResult};
use sea_orm::{
    sqlx::{sqlite::SqliteResultLimitError, Error as SqlxError},
    ConnectionTrait, DatabaseConnection, DatabaseTransaction, DbErr, QueryResult, RuntimeErr,
    SqliteTransactionMode, Statement, TransactionOptions, TransactionTrait,
};

/// Reserve the SQLite writer before taking the snapshot used by a mutation.
pub(super) async fn begin_writer(db: &DatabaseConnection) -> StorageResult<DatabaseTransaction> {
    // A deferred read-to-write upgrade cannot wait safely behind a competing writer.
    db.begin_with_options(TransactionOptions {
        sqlite_transaction_mode: Some(SqliteTransactionMode::Immediate),
        ..TransactionOptions::default()
    })
    .await
    .map_err(StorageError::database)
}

/// Preserve the original SQLite diagnostic category for persisted policies.
pub(crate) fn policy_error(cause: PolicyError) -> DbErr {
    match cause {
        PolicyError::Invalid(message) => DbErr::Type(message),
        PolicyError::Json(error) => DbErr::Json(error.to_string()),
    }
}

fn smaller_page(cause: &DbErr) -> bool {
    let DbErr::Query(RuntimeErr::SqlxError(driver)) = cause else {
        return false;
    };
    let SqlxError::Decode(cause) = driver.as_ref() else {
        return false;
    };
    matches!(
        cause.downcast_ref::<SqliteResultLimitError>(),
        Some(
            SqliteResultLimitError::Rows { .. }
                | SqliteResultLimitError::Bytes { .. }
                | SqliteResultLimitError::RetainedData { .. }
        )
    )
}

/// A refused query has produced no externally visited rows. Retry its same
/// keyset boundary in this snapshot, reducing only the per-query page size.
/// Permanent errors and a single oversized row are terminal.
pub(super) async fn read_page(
    db: &impl ConnectionTrait,
    maximum: &mut i64,
    build: impl Fn(i64) -> Statement,
) -> Result<Vec<QueryResult>, DbErr> {
    loop {
        match db.query_all_raw(build(*maximum)).await {
            Ok(rows) => return Ok(rows),
            Err(cause) if *maximum > 1 && smaller_page(&cause) => *maximum /= 2,
            Err(cause) => return Err(cause),
        }
    }
}
