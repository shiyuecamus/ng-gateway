mod native_text;

pub mod auth_identity;
use ng_gateway_common::NGAppContext;
use ng_gateway_error::storage::StorageError;
use ng_gateway_models::DbManager;
use ng_gateway_storage::NGDbManager;
use sea_orm::DatabaseConnection;

pub mod action;
pub mod app;
pub mod app_configuration;
pub mod app_ext;
pub mod app_queue_quota;
pub mod app_sub;
pub mod auth_session;
pub mod branding;
pub mod channel;
pub mod channel_configuration;
pub mod configuration_change;
pub mod control_authority;
pub mod control_operation;
pub mod credentials;
pub mod device;
pub mod driver;
pub mod engineering_asset;
pub mod engineering_publication;
pub mod menu;
pub mod plugin;
pub mod point;
pub mod relation;
pub mod resource_alarm;
pub mod resource_quota;
pub mod revocation;
pub mod role;
pub mod sort;
pub mod user;

#[cfg(test)]
#[path = "../tests/unit/bulk_insert.rs"]
mod bulk_insert_tests;

#[inline]
pub async fn get_db_connection() -> Result<DatabaseConnection, StorageError> {
    let ctx = NGAppContext::instance()
        .await
        .map_err(|_| StorageError::StorageUnavailable)?;
    ctx.db_manager()
        .map_err(|_| StorageError::StorageUnavailable)?
        .downcast_ref::<NGDbManager>()
        .ok_or(StorageError::StorageUnavailable)?
        .get_connection()
}

#[cfg(test)]
#[path = "../tests/unit/control_model_receiving.rs"]
mod control_model_receiving_tests;
