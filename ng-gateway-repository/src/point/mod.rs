pub(crate) mod read;

use crate::persistence::{
    device::{Column as DeviceColumn, Entity as Device},
    point::{
        ActiveModel as PointActiveModel, Column as PointColumn, Entity as Point,
        Model as PointModel,
    },
};
use ng_gateway_domain::error::{storage::StorageError, StorageResult};
use sea_orm::{
    prelude::Expr,
    sea_query::{ExprTrait, Query},
    ColumnTrait, ConnectionTrait, DatabaseTransaction, DbBackend, EntityTrait, QueryFilter,
};

/// Repository for point operations
pub(crate) struct PointRepository;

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
        points: Vec<PointActiveModel>,
        transaction: &DatabaseTransaction,
    ) -> StorageResult<u64> {
        let batch_rows =
            Self::insert_batch_rows_for_backend(transaction.get_database_backend()).max(1);
        let mut points = points.into_iter();
        let mut total = 0_u64;
        while !points.as_slice().is_empty() {
            let expected = u64::try_from(points.len().min(batch_rows))
                .map_err(|_| sea_orm::DbErr::Custom("bulk insert count overflow".into()))
                .map_err(StorageError::database)?;
            let affected = Point::insert_many(points.by_ref().take(batch_rows))
                .exec_without_returning(transaction)
                .await
                .map_err(StorageError::database)?;
            if affected != expected {
                return Err(
                    ng_gateway_domain::error::storage::StorageError::UnexpectedMutationCount {
                        entity: "point",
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

    /// Delete points by IDs
    pub(crate) async fn delete_by_ids(
        ids: Vec<i32>,
        transaction: &DatabaseTransaction,
    ) -> StorageResult<Vec<PointModel>> {
        if ids.is_empty() {
            return Ok(Vec::new());
        }

        let batch_size = Self::in_list_batch_for_backend(transaction.get_database_backend()).max(1);
        let mut deleted: Vec<PointModel> = Vec::with_capacity(ids.len());

        for chunk in ids.chunks(batch_size) {
            let removed = Point::delete_many()
                .filter(PointColumn::Id.is_in(chunk.to_vec()))
                .exec_with_returning(transaction)
                .await
                .map_err(StorageError::database)?;
            deleted.extend(removed);
        }

        Ok(deleted)
    }

    /// Delete all points by device ID
    pub(crate) async fn delete_by_device_id(
        device_id: i32,
        transaction: &DatabaseTransaction,
    ) -> StorageResult<Vec<PointModel>> {
        Point::delete_many()
            .filter(PointColumn::DeviceId.eq(device_id))
            .exec_with_returning(transaction)
            .await
            .map_err(StorageError::database)
    }

    /// Delete all points by channel ID using subquery
    pub(crate) async fn delete_by_channel_id(
        channel_id: i32,
        transaction: &DatabaseTransaction,
    ) -> StorageResult<()> {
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
            .exec(transaction)
            .await
            .map_err(StorageError::database)?;
        Ok(())
    }
}
