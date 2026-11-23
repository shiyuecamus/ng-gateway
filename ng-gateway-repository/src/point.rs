pub mod read;

use crate::get_db_connection;
use ng_gateway_error::StorageResult;
use ng_gateway_models::{
    domain::point::PointPageParams,
    entities::{
        device::{Column as DeviceColumn, Entity as Device},
        point::{
            ActiveModel as PointActiveModel, Column as PointColumn, Entity as Point,
            Model as PointModel,
        },
    },
    enums::common::{AccessMode, DataPointType, DataType},
};
use ng_gateway_runtime::{admission::DataLease, allocation::Shared};
use sea_orm::{
    prelude::Expr,
    sea_query::{ExprTrait, Query},
    ActiveModelTrait, ColumnTrait, ConnectionTrait, DbBackend, EntityTrait, PaginatorTrait,
    QueryFilter, QueryOrder, QuerySelect,
};

/// Repository for point operations
pub struct PointRepository;

impl PointRepository {
    /// Maximum batch size for point insertion on SQLite.
    ///
    /// # Why
    /// SQLite has a hard limit on the number of bound variables per SQL statement.
    /// Many distributions compile SQLite with `SQLITE_MAX_VARIABLE_NUMBER = 999`.
    ///
    /// A point insert touches ~14-15 columns, therefore inserting thousands of points in
    /// a single `INSERT ... VALUES (...), (...), ...` statement will fail with:
    /// `too many SQL variables`.
    ///
    /// We keep this value conservative to remain compatible across SQLite builds and
    /// across schema evolution.
    const SQLITE_INSERT_BATCH_ROWS: usize = 100;

    /// Maximum batch size for point insertion on non-SQLite backends.
    ///
    /// This is primarily a safety valve to avoid generating extremely large SQL statements.
    const DEFAULT_INSERT_BATCH_ROWS: usize = 1000;

    /// Maximum `IN (...)` list size for SQLite queries.
    ///
    /// # Why
    /// SQLite limits the number of bound variables per statement (commonly 999).
    /// Queries like `... WHERE id IN (?, ?, ...)` will hit that limit when the list is large.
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

    /// Delete point rows by ids in batches to avoid exceeding backend SQL variable limits.
    async fn delete_by_ids_in_batches<C>(conn: &C, ids: Vec<i32>) -> StorageResult<Vec<PointModel>>
    where
        C: ConnectionTrait,
    {
        let batch_size = Self::in_list_batch_for_backend(conn.get_database_backend()).max(1);
        let mut deleted: Vec<PointModel> = Vec::with_capacity(ids.len());

        for chunk in ids.chunks(batch_size) {
            let removed = Point::delete_many()
                .filter(PointColumn::Id.is_in(chunk.to_vec()))
                .exec_with_returning(conn)
                .await?;
            deleted.extend(removed);
        }

        Ok(deleted)
    }

    /// Create new point
    pub async fn create<C>(point: PointActiveModel, db: Option<&C>) -> StorageResult<PointModel>
    where
        C: ConnectionTrait,
    {
        match db {
            Some(conn) => Ok(point.insert(conn).await?),
            None => {
                let conn = get_db_connection().await?;
                Ok(point.insert(&conn).await?)
            }
        }
    }

    /// Insert the declared rows in the caller's transaction and verify every affected-row footprint.
    pub(crate) async fn create_many(
        points: Vec<PointActiveModel>,
        transaction: &sea_orm::DatabaseTransaction,
    ) -> StorageResult<u64> {
        let batch_rows =
            Self::insert_batch_rows_for_backend(transaction.get_database_backend()).max(1);
        let mut points = points.into_iter();
        let mut total = 0_u64;
        while !points.as_slice().is_empty() {
            let expected = u64::try_from(points.len().min(batch_rows))
                .map_err(|_| sea_orm::DbErr::Custom("bulk insert count overflow".into()))?;
            let affected = Point::insert_many(points.by_ref().take(batch_rows))
                .exec_without_returning(transaction)
                .await?;
            if affected != expected {
                return Err(
                    ng_gateway_error::storage::StorageError::UnexpectedMutationCount {
                        entity: "point",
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

    /// Update existing point
    pub async fn update<C>(point: PointActiveModel, db: Option<&C>) -> StorageResult<PointModel>
    where
        C: ConnectionTrait,
    {
        match db {
            Some(conn) => Ok(point.update(conn).await?),
            None => {
                let conn = get_db_connection().await?;
                Ok(point.update(&conn).await?)
            }
        }
    }

    /// Delete point by ID
    pub async fn delete<C>(id: i32, db: Option<&C>) -> StorageResult<()>
    where
        C: ConnectionTrait,
    {
        match db {
            Some(conn) => {
                Point::delete_by_id(id).exec(conn).await?;
            }
            None => {
                let conn = get_db_connection().await?;
                Point::delete_by_id(id).exec(&conn).await?;
            }
        }
        Ok(())
    }

    /// Delete points by IDs
    pub async fn delete_by_ids<C>(ids: Vec<i32>, db: Option<&C>) -> StorageResult<Vec<PointModel>>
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

    /// Find point by ID
    pub async fn find_by_id(id: i32) -> StorageResult<Option<PointModel>> {
        let conn = get_db_connection().await?;
        Ok(Point::find_by_id(id).one(&conn).await?)
    }

    /// Find points by IDs
    pub async fn find_by_ids(ids: Vec<i32>) -> StorageResult<Vec<PointModel>> {
        let conn = get_db_connection().await?;
        Ok(Point::find()
            .filter(PointColumn::Id.is_in(ids))
            .all(&conn)
            .await?)
    }

    /// Find all points
    pub async fn find_all() -> StorageResult<Vec<PointModel>> {
        let conn = get_db_connection().await?;
        Ok(Point::find()
            .order_by_asc(PointColumn::Id)
            .all(&conn)
            .await?)
    }

    /// Find points by device ID
    pub async fn find_by_device_id(device_id: i32) -> StorageResult<Vec<PointModel>> {
        let conn = get_db_connection().await?;
        Ok(Point::find()
            .filter(PointColumn::DeviceId.eq(device_id))
            .order_by_asc(PointColumn::Id)
            .all(&conn)
            .await?)
    }

    /// Find point IDs by device ID (lightweight).
    ///
    /// This is intended for bulk operations like "clear points", where we only need IDs
    /// and want to avoid loading full models (potentially large columns).
    pub async fn find_ids_by_device_id(device_id: i32) -> StorageResult<Vec<i32>> {
        let conn = get_db_connection().await?;
        Ok(Point::find()
            .select_only()
            .column(PointColumn::Id)
            .filter(PointColumn::DeviceId.eq(device_id))
            .order_by_asc(PointColumn::Id)
            .into_tuple::<i32>()
            .all(&conn)
            .await?)
    }

    /// Find points by device IDs
    pub async fn find_by_device_ids<C>(
        device_ids: Vec<i32>,
        db: Option<&C>,
    ) -> StorageResult<Vec<PointModel>>
    where
        C: ConnectionTrait,
    {
        let points = match db {
            Some(conn) => {
                Point::find()
                    .filter(PointColumn::DeviceId.is_in(device_ids))
                    .order_by_asc(PointColumn::Id)
                    .all(conn)
                    .await?
            }
            None => {
                let conn = get_db_connection().await?;
                Point::find()
                    .filter(PointColumn::DeviceId.is_in(device_ids))
                    .order_by_asc(PointColumn::Id)
                    .all(&conn)
                    .await?
            }
        };
        Ok(points)
    }

    /// Find points by data point type
    pub async fn find_by_type(point_type: DataPointType) -> StorageResult<Vec<PointModel>> {
        let conn = get_db_connection().await?;
        Ok(Point::find()
            .filter(PointColumn::Type.eq(point_type))
            .order_by_asc(PointColumn::Id)
            .all(&conn)
            .await?)
    }

    /// Find points by data type
    pub async fn find_by_data_type(data_type: DataType) -> StorageResult<Vec<PointModel>> {
        let conn = get_db_connection().await?;
        Ok(Point::find()
            .filter(PointColumn::DataType.eq(data_type))
            .order_by_asc(PointColumn::Id)
            .all(&conn)
            .await?)
    }

    /// Find points by access mode
    pub async fn find_by_access_mode(access_mode: AccessMode) -> StorageResult<Vec<PointModel>> {
        let conn = get_db_connection().await?;
        Ok(Point::find()
            .filter(PointColumn::AccessMode.eq(access_mode))
            .order_by_asc(PointColumn::Id)
            .all(&conn)
            .await?)
    }

    /// Find readable points by device ID
    pub async fn find_readable_by_device_id(device_id: i32) -> StorageResult<Vec<PointModel>> {
        let conn = get_db_connection().await?;
        Ok(Point::find()
            .filter(PointColumn::DeviceId.eq(device_id))
            .filter(
                PointColumn::AccessMode
                    .eq(AccessMode::Read)
                    .or(PointColumn::AccessMode.eq(AccessMode::ReadWrite)),
            )
            .order_by_asc(PointColumn::Id)
            .all(&conn)
            .await?)
    }

    /// Find writable points by device ID
    pub async fn find_writable_by_device_id(device_id: i32) -> StorageResult<Vec<PointModel>> {
        let conn = get_db_connection().await?;
        Ok(Point::find()
            .filter(PointColumn::DeviceId.eq(device_id))
            .filter(
                PointColumn::AccessMode
                    .eq(AccessMode::Write)
                    .or(PointColumn::AccessMode.eq(AccessMode::ReadWrite)),
            )
            .order_by_asc(PointColumn::Id)
            .all(&conn)
            .await?)
    }

    /// Find point by device ID and name
    pub async fn find_by_device_and_name(
        device_id: i32,
        name: &str,
    ) -> StorageResult<Option<PointModel>> {
        let conn = get_db_connection().await?;
        Ok(Point::find()
            .filter(PointColumn::DeviceId.eq(device_id))
            .filter(PointColumn::Name.eq(name))
            .one(&conn)
            .await?)
    }

    /// Delete all points by device ID
    pub async fn delete_by_device_id<C>(
        device_id: i32,
        db: Option<&C>,
    ) -> StorageResult<Vec<PointModel>>
    where
        C: ConnectionTrait,
    {
        match db {
            Some(conn) => Ok(Point::delete_many()
                .filter(PointColumn::DeviceId.eq(device_id))
                .exec_with_returning(conn)
                .await?),
            None => {
                let conn = get_db_connection().await?;
                Ok(Point::delete_many()
                    .filter(PointColumn::DeviceId.eq(device_id))
                    .exec_with_returning(&conn)
                    .await?)
            }
        }
    }

    /// Count points by device ID
    pub async fn count_by_device_id(device_id: i32) -> StorageResult<u64> {
        let conn = get_db_connection().await?;
        let count = Point::find()
            .filter(PointColumn::DeviceId.eq(device_id))
            .count(&conn)
            .await?;
        Ok(count)
    }

    /// Count points by type
    pub async fn count_by_type(point_type: DataPointType) -> StorageResult<u64> {
        let conn = get_db_connection().await?;
        let count = Point::find()
            .filter(PointColumn::Type.eq(point_type))
            .count(&conn)
            .await?;
        Ok(count)
    }

    /// Check if point exists by ID
    pub async fn exists(id: i32) -> StorageResult<bool> {
        let conn = get_db_connection().await?;
        let count = Point::find_by_id(id).count(&conn).await?;
        Ok(count > 0)
    }

    /// Check if point exists by device ID and key
    pub async fn exists_by_device_and_key(device_id: i32, key: &str) -> StorageResult<bool> {
        let conn = get_db_connection().await?;
        let count = Point::find()
            .filter(PointColumn::DeviceId.eq(device_id))
            .filter(PointColumn::Key.eq(key))
            .count(&conn)
            .await?;
        Ok(count > 0)
    }

    /// Check if point exists by device ID and key excluding the given ID
    pub async fn exists_by_device_and_key_exclude_id(
        id: i32,
        device_id: i32,
        key: &str,
    ) -> StorageResult<bool> {
        let conn = get_db_connection().await?;
        let count = Point::find()
            .filter(PointColumn::Id.ne(id))
            .filter(PointColumn::DeviceId.eq(device_id))
            .filter(PointColumn::Key.eq(key))
            .count(&conn)
            .await?;
        Ok(count > 0)
    }

    /// Delete all points by channel ID using subquery
    pub async fn delete_by_channel_id<C>(channel_id: i32, db: Option<&C>) -> StorageResult<()>
    where
        C: ConnectionTrait,
    {
        match db {
            Some(conn) => {
                Point::delete_many()
                    .filter(
                        PointColumn::DeviceId.in_subquery(
                            Query::select()
                                .column(DeviceColumn::Id)
                                .from(Device)
                                .and_where(Expr::col(DeviceColumn::ChannelId).eq(channel_id))
                                .to_owned(),
                        ),
                    )
                    .exec(conn)
                    .await?;
            }
            None => {
                let conn = get_db_connection().await?;
                Point::delete_many()
                    .filter(
                        PointColumn::DeviceId.in_subquery(
                            Query::select()
                                .column(DeviceColumn::Id)
                                .from(Device)
                                .and_where(Expr::col(DeviceColumn::ChannelId).eq(channel_id))
                                .to_owned(),
                        ),
                    )
                    .exec(&conn)
                    .await?;
            }
        }
        Ok(())
    }

    /// Receive complete point pages in the caller's original byte domain.
    pub async fn page(
        params: PointPageParams,
        receiving: &Shared<DataLease>,
    ) -> Result<read::PointSnapshot, read::ReadError> {
        read::PointSnapshot::page(get_db_connection().await?, params, receiving).await
    }

    /// Receive the complete original id-ordered list.
    pub async fn list(
        receiving: &Shared<DataLease>,
    ) -> Result<read::PointSnapshot, read::ReadError> {
        read::PointSnapshot::list(get_db_connection().await?, receiving).await
    }

    /// Capture one complete point projection while keeping absent ids distinct.
    pub async fn detail(
        id: i32,
        receiving: &Shared<DataLease>,
    ) -> Result<Option<read::PointSnapshot>, read::ReadError> {
        read::PointSnapshot::detail(get_db_connection().await?, id, receiving).await
    }
}
