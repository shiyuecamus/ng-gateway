//! Unique configuration keys are read through the installation's physical pool.

use crate::persistence::{
    device::{Column as DeviceColumn, Entity as Device},
    point::{Column as PointColumn, Entity as Point},
};
use async_trait::async_trait;
use ng_gateway_domain::{
    error::storage::StorageError, error::StorageResult,
    ports::configuration_conflicts::ConfigurationConflicts,
};
use sea_orm::{ColumnTrait, DatabaseConnection, EntityTrait, PaginatorTrait, QueryFilter};

pub(super) struct SqliteConfigurationConflicts {
    db: DatabaseConnection,
}

impl SqliteConfigurationConflicts {
    pub(super) fn new(db: DatabaseConnection) -> Self {
        Self { db }
    }
}

#[async_trait]
impl ConfigurationConflicts for SqliteConfigurationConflicts {
    async fn device_name_exists(&self, name: &str, excluded: Option<i32>) -> StorageResult<bool> {
        let query = match excluded {
            Some(id) => Device::find().filter(DeviceColumn::Id.ne(id)),
            None => Device::find(),
        };
        Ok(query
            .filter(DeviceColumn::DeviceName.eq(name))
            .count(&self.db)
            .await
            .map_err(StorageError::database)?
            > 0)
    }

    async fn point_key_exists(
        &self,
        device_id: i32,
        key: &str,
        excluded: Option<i32>,
    ) -> StorageResult<bool> {
        let query = match excluded {
            Some(id) => Point::find().filter(PointColumn::Id.ne(id)),
            None => Point::find(),
        };
        Ok(query
            .filter(PointColumn::DeviceId.eq(device_id))
            .filter(PointColumn::Key.eq(key))
            .count(&self.db)
            .await
            .map_err(StorageError::database)?
            > 0)
    }
}
