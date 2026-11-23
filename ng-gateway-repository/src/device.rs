pub mod read;

use crate::get_db_connection;
use ng_gateway_error::StorageResult;
use ng_gateway_models::{
    domain::{common::SortParams, device::DevicePageParams},
    entities::device::{
        ActiveModel as DeviceActiveModel, Column as DeviceColumn, Entity as Device,
        Model as DeviceModel,
    },
    enums::common::Status,
};
use sea_orm::{
    ActiveModelTrait, ColumnTrait, ConnectionTrait, DbBackend, EntityTrait, PaginatorTrait,
    QueryFilter, QueryOrder, QuerySelect,
};

/// Repository for device operations
pub struct DeviceRepository;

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

    #[inline]
    fn insert_batch_rows_for_backend(backend: DbBackend) -> usize {
        match backend {
            DbBackend::Sqlite => Self::SQLITE_INSERT_BATCH_ROWS,
            _ => Self::DEFAULT_INSERT_BATCH_ROWS,
        }
    }

    #[inline]
    fn in_list_batch_for_backend(backend: DbBackend) -> usize {
        match backend {
            DbBackend::Sqlite => Self::SQLITE_IN_LIST_BATCH,
            _ => Self::DEFAULT_IN_LIST_BATCH,
        }
    }

    /// Delete device rows by ids in batches to avoid exceeding backend SQL variable limits.
    async fn delete_by_ids_in_batches<C>(conn: &C, ids: Vec<i32>) -> StorageResult<Vec<DeviceModel>>
    where
        C: ConnectionTrait,
    {
        let batch_size = Self::in_list_batch_for_backend(conn.get_database_backend()).max(1);
        let mut deleted: Vec<DeviceModel> = Vec::with_capacity(ids.len());

        for chunk in ids.chunks(batch_size) {
            let removed = Device::delete_many()
                .filter(DeviceColumn::Id.is_in(chunk.to_vec()))
                .exec_with_returning(conn)
                .await?;
            deleted.extend(removed);
        }

        Ok(deleted)
    }

    /// Insert the declared rows in the caller's transaction and verify every affected-row footprint.
    pub(crate) async fn create_many(
        devices: Vec<DeviceActiveModel>,
        transaction: &sea_orm::DatabaseTransaction,
    ) -> StorageResult<u64> {
        let batch_rows =
            Self::insert_batch_rows_for_backend(transaction.get_database_backend()).max(1);
        let mut devices = devices.into_iter();
        let mut total = 0_u64;
        while !devices.as_slice().is_empty() {
            let expected = u64::try_from(devices.len().min(batch_rows))
                .map_err(|_| sea_orm::DbErr::Custom("bulk insert count overflow".into()))?;
            let affected = Device::insert_many(devices.by_ref().take(batch_rows))
                .exec_without_returning(transaction)
                .await?;
            if affected != expected {
                return Err(
                    ng_gateway_error::storage::StorageError::UnexpectedMutationCount {
                        entity: "device",
                        expected,
                        affected,
                    },
                );
            }
            total = total
                .checked_add(affected)
                .ok_or_else(|| sea_orm::DbErr::Custom("bulk affected count overflow".into()))?;
        }
        Ok(total)
    }

    /// Find devices by IDs
    pub async fn find_by_ids(ids: Vec<i32>) -> StorageResult<Vec<DeviceModel>> {
        let conn = get_db_connection().await?;
        Ok(Device::find()
            .filter(DeviceColumn::Id.is_in(ids))
            .all(&conn)
            .await?)
    }

    /// Delete devices by IDs and return deleted rows
    pub async fn delete_by_ids<C>(ids: Vec<i32>, db: Option<&C>) -> StorageResult<Vec<DeviceModel>>
    where
        C: ConnectionTrait,
    {
        if ids.is_empty() {
            return Ok(Vec::new());
        }

        match db {
            Some(conn) => Self::delete_by_ids_in_batches(conn, ids).await,
            None => {
                let conn = get_db_connection().await?;
                Self::delete_by_ids_in_batches(&conn, ids).await
            }
        }
    }

    /// Create new device
    pub async fn create<C>(device: DeviceActiveModel, db: Option<&C>) -> StorageResult<DeviceModel>
    where
        C: ConnectionTrait,
    {
        match db {
            Some(conn) => Ok(device.insert(conn).await?),
            None => {
                let conn = get_db_connection().await?;
                Ok(device.insert(&conn).await?)
            }
        }
    }

    /// Update existing device
    pub async fn update<C>(device: DeviceActiveModel, db: Option<&C>) -> StorageResult<DeviceModel>
    where
        C: ConnectionTrait,
    {
        match db {
            Some(conn) => Ok(device.update(conn).await?),
            None => {
                let conn = get_db_connection().await?;
                Ok(device.update(&conn).await?)
            }
        }
    }

    /// Delete device by ID
    pub async fn delete<C>(id: i32, db: Option<&C>) -> StorageResult<()>
    where
        C: ConnectionTrait,
    {
        match db {
            Some(conn) => {
                Device::delete_by_id(id).exec(conn).await?;
            }
            None => {
                let conn = get_db_connection().await?;
                Device::delete_by_id(id).exec(&conn).await?;
            }
        }
        Ok(())
    }

    /// Capture a device page under its original receiving owner.
    pub async fn page(
        params: DevicePageParams,
        receiving: &ng_gateway_runtime::allocation::Shared<
            ng_gateway_runtime::admission::DataLease,
        >,
    ) -> Result<read::DeviceSnapshot, read::ReadError> {
        read::DeviceSnapshot::page(get_db_connection().await?, params, receiving).await
    }

    /// Check if a device exists by name
    pub async fn exists_by_name(device_name: String) -> StorageResult<bool> {
        let conn = get_db_connection().await?;
        let count = Device::find()
            .filter(DeviceColumn::DeviceName.eq(device_name))
            .count(&conn)
            .await?;
        Ok(count > 0)
    }

    /// Check if a device exists by name excluding the given ID (for update)
    pub async fn exists_by_name_exclude_id(id: i32, device_name: String) -> StorageResult<bool> {
        let conn = get_db_connection().await?;
        let count = Device::find()
            .filter(DeviceColumn::Id.ne(id))
            .filter(DeviceColumn::DeviceName.eq(device_name))
            .count(&conn)
            .await?;
        Ok(count > 0)
    }

    /// Find device by ID
    pub async fn find_by_id(id: i32) -> StorageResult<Option<DeviceModel>> {
        let conn = get_db_connection().await?;
        let device = Device::find_by_id(id).one(&conn).await?;
        Ok(device)
    }

    /// Capture an optional info row without conflating absence with corrupt data.
    pub async fn detail(
        id: i32,
        receiving: &ng_gateway_runtime::allocation::Shared<
            ng_gateway_runtime::admission::DataLease,
        >,
    ) -> Result<Option<read::DeviceSnapshot>, read::ReadError> {
        read::DeviceSnapshot::detail(get_db_connection().await?, id, receiving).await
    }
    /// Capture all channel devices, retaining the original optional-sort semantics.
    pub async fn by_channel(
        channel_id: i32,
        sort: SortParams,
        receiving: &ng_gateway_runtime::allocation::Shared<
            ng_gateway_runtime::admission::DataLease,
        >,
    ) -> Result<read::DeviceSnapshot, read::ReadError> {
        read::DeviceSnapshot::by_channel(get_db_connection().await?, channel_id, sort, receiving)
            .await
    }

    /// Find device IDs by channel ID (lightweight).
    pub async fn find_ids_by_channel_id(channel_id: i32) -> StorageResult<Vec<i32>> {
        let conn = get_db_connection().await?;
        Ok(Device::find()
            .select_only()
            .column(DeviceColumn::Id)
            .filter(DeviceColumn::ChannelId.eq(channel_id))
            .order_by_asc(DeviceColumn::Id)
            .into_tuple::<i32>()
            .all(&conn)
            .await?)
    }

    /// Delete all devices by channel ID
    pub async fn delete_by_channel_id<C>(channel_id: i32, db: Option<&C>) -> StorageResult<()>
    where
        C: ConnectionTrait,
    {
        match db {
            Some(conn) => {
                Device::delete_many()
                    .filter(DeviceColumn::ChannelId.eq(channel_id))
                    .exec(conn)
                    .await?;
            }
            None => {
                let conn = get_db_connection().await?;
                Device::delete_many()
                    .filter(DeviceColumn::ChannelId.eq(channel_id))
                    .exec(&conn)
                    .await?;
            }
        }
        Ok(())
    }

    /// Count devices by channel ID
    pub async fn count_by_channel_id<C>(channel_id: i32, db: Option<&C>) -> StorageResult<u64>
    where
        C: ConnectionTrait,
    {
        match db {
            Some(conn) => {
                let count = Device::find()
                    .filter(DeviceColumn::ChannelId.eq(channel_id))
                    .count(conn)
                    .await?;
                Ok(count)
            }
            None => {
                let conn = get_db_connection().await?;
                let count = Device::find()
                    .filter(DeviceColumn::ChannelId.eq(channel_id))
                    .count(&conn)
                    .await?;
                Ok(count)
            }
        }
    }

    /// Count enabled devices
    pub async fn count_by_status<C>(status: Status, db: Option<&C>) -> StorageResult<u64>
    where
        C: ConnectionTrait,
    {
        match db {
            Some(conn) => {
                let count = Device::find()
                    .filter(DeviceColumn::Status.eq(status))
                    .count(conn)
                    .await?;
                Ok(count)
            }
            None => {
                let conn = get_db_connection().await?;
                let count = Device::find()
                    .filter(DeviceColumn::Status.eq(status))
                    .count(&conn)
                    .await?;
                Ok(count)
            }
        }
    }

    /// Check if device exists by ID
    pub async fn exists_by_id(id: i32) -> StorageResult<bool> {
        let conn = get_db_connection().await?;
        let count = Device::find_by_id(id).count(&conn).await?;
        Ok(count > 0)
    }
}
