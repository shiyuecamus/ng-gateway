pub(crate) mod read;

use crate::persistence::device::{
    ActiveModel as DeviceActiveModel, Column as DeviceColumn, Entity as Device,
    Model as DeviceModel,
};
use ng_gateway_domain::error::{storage::StorageError, StorageResult};
use sea_orm::{
    ColumnTrait, ConnectionTrait, DatabaseTransaction, DbBackend, EntityTrait, QueryFilter,
};

/// Repository for device operations
pub(crate) struct DeviceRepository;

impl DeviceRepository {
    /// Maximum batch size for device insertion on SQLite.
    ///
    /// # Why
    /// SQLite limits the number of bound variables per statement (commonly 999).
    /// `insert_many` expands to a single multi-row INSERT, which can exceed the limit
    /// for larger imports.
    const SQLITE_INSERT_BATCH_ROWS: usize = 100;

    /// Maximum batch size for device insertion on non-SQLite backends.
    const DEFAULT_INSERT_BATCH_ROWS: usize = 1000;

    /// Maximum `IN (...)` list size for SQLite queries.
    const SQLITE_IN_LIST_BATCH: usize = 900;

    /// Maximum `IN (...)` list size for non-SQLite backends.
    const DEFAULT_IN_LIST_BATCH: usize = 5000;

    fn insert_batch_rows_for_backend(backend: DbBackend) -> usize {
        match backend {
            DbBackend::Sqlite => Self::SQLITE_INSERT_BATCH_ROWS,
            _ => Self::DEFAULT_INSERT_BATCH_ROWS,
        }
    }

    fn in_list_batch_for_backend(backend: DbBackend) -> usize {
        match backend {
            DbBackend::Sqlite => Self::SQLITE_IN_LIST_BATCH,
            _ => Self::DEFAULT_IN_LIST_BATCH,
        }
    }

    /// Insert the declared rows in the caller's transaction and verify every affected-row footprint.
    pub(crate) async fn create_many(
        devices: Vec<DeviceActiveModel>,
        transaction: &DatabaseTransaction,
    ) -> StorageResult<u64> {
        let batch_rows =
            Self::insert_batch_rows_for_backend(transaction.get_database_backend()).max(1);
        let mut devices = devices.into_iter();
        let mut total = 0_u64;
        while !devices.as_slice().is_empty() {
            let expected = u64::try_from(devices.len().min(batch_rows))
                .map_err(|_| sea_orm::DbErr::Custom("bulk insert count overflow".into()))
                .map_err(StorageError::database)?;
            let affected = Device::insert_many(devices.by_ref().take(batch_rows))
                .exec_without_returning(transaction)
                .await
                .map_err(StorageError::database)?;
            if affected != expected {
                return Err(
                    ng_gateway_domain::error::storage::StorageError::UnexpectedMutationCount {
                        entity: "device",
                        expected,
                        affected,
                    },
                );
            }
            total = total
                .checked_add(affected)
                .ok_or_else(|| sea_orm::DbErr::Custom("bulk affected count overflow".into()))
                .map_err(StorageError::database)?;
        }
        Ok(total)
    }

    /// Delete devices by IDs and return deleted rows
    pub(crate) async fn delete_by_ids(
        ids: Vec<i32>,
        transaction: &DatabaseTransaction,
    ) -> StorageResult<Vec<DeviceModel>> {
        if ids.is_empty() {
            return Ok(Vec::new());
        }

        let batch_size = Self::in_list_batch_for_backend(transaction.get_database_backend()).max(1);
        let mut deleted: Vec<DeviceModel> = Vec::with_capacity(ids.len());

        for chunk in ids.chunks(batch_size) {
            let removed = Device::delete_many()
                .filter(DeviceColumn::Id.is_in(chunk.to_vec()))
                .exec_with_returning(transaction)
                .await
                .map_err(StorageError::database)?;
            deleted.extend(removed);
        }

        Ok(deleted)
    }

    /// Delete all devices by channel ID
    pub(crate) async fn delete_by_channel_id(
        channel_id: i32,
        transaction: &DatabaseTransaction,
    ) -> StorageResult<()> {
        Device::delete_many()
            .filter(DeviceColumn::ChannelId.eq(channel_id))
            .exec(transaction)
            .await
            .map_err(StorageError::database)?;
        Ok(())
    }
}
