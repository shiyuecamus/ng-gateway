mod parameters;
pub mod read;

use crate::persistence::{
    action::{
        ActiveModel as ActionActiveModel, Column as ActionColumn, Entity as Action,
        Model as ActionModel,
    },
    device::{Column as DeviceColumn, Entity as Device},
};
use ng_gateway_domain::error::{storage::StorageError, StorageResult};
use sea_orm::{
    prelude::Expr,
    sea_query::{ExprTrait, Query},
    ColumnTrait, ConnectionTrait, DatabaseTransaction, DbBackend, EntityTrait, QueryFilter,
};

/// Repository for action operations
pub(crate) struct ActionRepository;

impl ActionRepository {
    /// Maximum batch size for action insertion on SQLite.
    ///
    /// # Why
    /// SQLite limits the number of bound variables per statement (commonly 999).
    /// `insert_many` expands to a single multi-row INSERT, which can exceed the limit
    /// for larger imports.
    const SQLITE_INSERT_BATCH_ROWS: usize = 100;

    /// Maximum batch size for action insertion on non-SQLite backends.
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
        actions: Vec<ActionActiveModel>,
        transaction: &sea_orm::DatabaseTransaction,
    ) -> StorageResult<u64> {
        let batch_rows =
            Self::insert_batch_rows_for_backend(transaction.get_database_backend()).max(1);
        let mut actions = actions.into_iter();
        let mut total = 0_u64;
        while !actions.as_slice().is_empty() {
            let expected = u64::try_from(actions.len().min(batch_rows))
                .map_err(|_| sea_orm::DbErr::Custom("bulk insert count overflow".into()))
                .map_err(StorageError::database)?;
            let affected = Action::insert_many(actions.by_ref().take(batch_rows))
                .exec_without_returning(transaction)
                .await
                .map_err(StorageError::database)?;
            if affected != expected {
                return Err(
                    ng_gateway_domain::error::storage::StorageError::UnexpectedMutationCount {
                        entity: "action",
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

    /// Delete original action rows by ID and return each successfully decoded row.
    pub(crate) async fn delete_ids(
        ids: Vec<i32>,
        transaction: &DatabaseTransaction,
    ) -> StorageResult<Vec<ActionModel>> {
        if ids.is_empty() {
            return Ok(Vec::new());
        }
        let batch_size = Self::in_list_batch_for_backend(transaction.get_database_backend()).max(1);
        let mut deleted: Vec<ActionModel> = Vec::with_capacity(ids.len());

        for chunk in ids.chunks(batch_size) {
            let removed = Action::delete_many()
                .filter(ActionColumn::Id.is_in(chunk.to_vec()))
                .exec_with_returning(transaction)
                .await
                .map_err(StorageError::database)?;
            deleted.extend(removed);
        }

        Ok(deleted)
    }

    /// Delete and decode the action rows of one device in the caller's transaction.
    pub(crate) async fn delete_device_actions(
        device_id: i32,
        transaction: &DatabaseTransaction,
    ) -> StorageResult<Vec<ActionModel>> {
        Action::delete_many()
            .filter(ActionColumn::DeviceId.eq(device_id))
            .exec_with_returning(transaction)
            .await
            .map_err(StorageError::database)
    }

    /// Delete the channel's action rows before its devices in the caller's transaction.
    pub(crate) async fn delete_channel_actions(
        channel_id: i32,
        transaction: &DatabaseTransaction,
    ) -> StorageResult<()> {
        Action::delete_many()
            .filter(
                ActionColumn::DeviceId.in_subquery(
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
