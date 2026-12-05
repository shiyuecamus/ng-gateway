//! Private SQLite row representations and database mappings.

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
pub(crate) mod user;

use ng_gateway_domain::error::{storage::StorageError, PolicyError, StorageResult};
use sea_orm::{
    DatabaseConnection, DatabaseTransaction, DbErr, SqliteTransactionMode, TransactionOptions,
    TransactionTrait,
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
