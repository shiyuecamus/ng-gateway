mod parameters;
pub mod read;

use crate::get_db_connection;
use ng_gateway_error::StorageResult;
use ng_gateway_models::{
    domain::{action::ActionPageParams, common::SortParams},
    entities::{
        action::{
            ActiveModel as ActionActiveModel, Column as ActionColumn, Entity as Action,
            Model as ActionModel,
        },
        device::{Column as DeviceColumn, Entity as Device},
    },
};
use ng_gateway_runtime::{
    admission::{ByteLease, DataLease},
    allocation::{BackingOwner, Shared},
};
use sea_orm::{
    prelude::Expr,
    sea_query::{ExprTrait, Query},
    ActiveModelTrait, ColumnTrait, ConnectionTrait, DatabaseConnection, DbBackend, EntityTrait,
    PaginatorTrait, QueryFilter, QueryOrder, QuerySelect,
};

/// Repository for action operations
pub struct ActionRepository;

impl ActionRepository {
    /// Read and receive all five persisted fields before exposing even a scalar projection.
    pub async fn read_by_id(
        db: &DatabaseConnection,
        id: i32,
        receiving: &Shared<DataLease>,
    ) -> Result<Option<BackingOwner<ActionModel, ByteLease>>, read::ReadError> {
        let Some(snapshot) = read::ActionSnapshot::detail(db.clone(), id, receiving).await? else {
            return Ok(None);
        };
        let value = snapshot
            .rows()
            .next()
            .ok_or_else(|| sea_orm::DbErr::Type("action detail snapshot lost its row".into()))?
            .receive(receiving)?;
        Ok(Some(value))
    }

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

    /// Delete action rows by ids in batches to avoid exceeding backend SQL variable limits.
    async fn delete_by_ids_in_batches<C>(conn: &C, ids: Vec<i32>) -> StorageResult<Vec<ActionModel>>
    where
        C: ConnectionTrait,
    {
        let batch_size = Self::in_list_batch_for_backend(conn.get_database_backend()).max(1);
        let mut deleted: Vec<ActionModel> = Vec::with_capacity(ids.len());

        for chunk in ids.chunks(batch_size) {
            let removed = Action::delete_many()
                .filter(ActionColumn::Id.is_in(chunk.to_vec()))
                .exec_with_returning(conn)
                .await?;
            deleted.extend(removed);
        }

        Ok(deleted)
    }

    /// Create new action
    pub async fn create<C>(action: ActionActiveModel, db: Option<&C>) -> StorageResult<ActionModel>
    where
        C: ConnectionTrait,
    {
        match db {
            Some(conn) => Ok(action.insert(conn).await?),
            None => {
                let conn = get_db_connection().await?;
                Ok(action.insert(&conn).await?)
            }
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
                .map_err(|_| sea_orm::DbErr::Custom("bulk insert count overflow".into()))?;
            let affected = Action::insert_many(actions.by_ref().take(batch_rows))
                .exec_without_returning(transaction)
                .await?;
            if affected != expected {
                return Err(
                    ng_gateway_error::storage::StorageError::UnexpectedMutationCount {
                        entity: "action",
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

    /// Update existing action
    pub async fn update<C>(action: ActionActiveModel, db: Option<&C>) -> StorageResult<ActionModel>
    where
        C: ConnectionTrait,
    {
        match db {
            Some(conn) => Ok(action.update(conn).await?),
            None => {
                let conn = get_db_connection().await?;
                Ok(action.update(&conn).await?)
            }
        }
    }

    /// Delete action by ID
    pub async fn delete<C>(id: i32, db: Option<&C>) -> StorageResult<()>
    where
        C: ConnectionTrait,
    {
        match db {
            Some(conn) => {
                Action::delete_by_id(id).exec(conn).await?;
            }
            None => {
                let conn = get_db_connection().await?;
                Action::delete_by_id(id).exec(&conn).await?;
            }
        }
        Ok(())
    }

    /// Delete actions by IDs and return deleted rows
    pub async fn delete_by_ids<C>(ids: Vec<i32>, db: Option<&C>) -> StorageResult<Vec<ActionModel>>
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

    /// Find action by ID
    pub async fn find_by_id<C: ConnectionTrait>(
        db: &C,
        id: i32,
    ) -> StorageResult<Option<ActionModel>> {
        Ok(Action::find_by_id(id).one(db).await?)
    }

    /// Find actions by IDs
    pub async fn find_by_ids(ids: Vec<i32>) -> StorageResult<Vec<ActionModel>> {
        let conn = get_db_connection().await?;
        Ok(Action::find()
            .filter(ActionColumn::Id.is_in(ids))
            .all(&conn)
            .await?)
    }

    /// Find all actions
    pub async fn find_all() -> StorageResult<Vec<ActionModel>> {
        let conn = get_db_connection().await?;
        Ok(Action::find()
            .order_by_asc(ActionColumn::Id)
            .all(&conn)
            .await?)
    }

    /// Find actions by device ID
    pub async fn find_by_device_id(device_id: i32) -> StorageResult<Vec<ActionModel>> {
        let conn = get_db_connection().await?;
        Ok(Action::find()
            .filter(ActionColumn::DeviceId.eq(device_id))
            .order_by_asc(ActionColumn::Id)
            .all(&conn)
            .await?)
    }

    /// Find action IDs by device ID (lightweight).
    pub async fn find_ids_by_device_id(device_id: i32) -> StorageResult<Vec<i32>> {
        let conn = get_db_connection().await?;
        Ok(Action::find()
            .select_only()
            .column(ActionColumn::Id)
            .filter(ActionColumn::DeviceId.eq(device_id))
            .order_by_asc(ActionColumn::Id)
            .into_tuple::<i32>()
            .all(&conn)
            .await?)
    }

    /// Find actions by device IDs
    pub async fn find_by_device_ids<C>(
        device_ids: Vec<i32>,
        db: Option<&C>,
    ) -> StorageResult<Vec<ActionModel>>
    where
        C: ConnectionTrait,
    {
        let actions = match db {
            Some(conn) => {
                Action::find()
                    .filter(ActionColumn::DeviceId.is_in(device_ids))
                    .order_by_asc(ActionColumn::Id)
                    .all(conn)
                    .await?
            }
            None => {
                let conn = get_db_connection().await?;
                Action::find()
                    .filter(ActionColumn::DeviceId.is_in(device_ids))
                    .order_by_asc(ActionColumn::Id)
                    .all(&conn)
                    .await?
            }
        };
        Ok(actions)
    }

    /// Find action by device ID and name
    pub async fn find_by_device_and_name(
        device_id: i32,
        name: &str,
    ) -> StorageResult<Option<ActionModel>> {
        let conn = get_db_connection().await?;
        Ok(Action::find()
            .filter(ActionColumn::DeviceId.eq(device_id))
            .filter(ActionColumn::Name.eq(name))
            .one(&conn)
            .await?)
    }

    /// Delete all actions by device ID
    pub async fn delete_by_device_id<C>(
        device_id: i32,
        db: Option<&C>,
    ) -> StorageResult<Vec<ActionModel>>
    where
        C: ConnectionTrait,
    {
        match db {
            Some(conn) => Ok(Action::delete_many()
                .filter(ActionColumn::DeviceId.eq(device_id))
                .exec_with_returning(conn)
                .await?),
            None => {
                let conn = get_db_connection().await?;
                Ok(Action::delete_many()
                    .filter(ActionColumn::DeviceId.eq(device_id))
                    .exec_with_returning(&conn)
                    .await?)
            }
        }
    }

    /// Count actions by device ID
    pub async fn count_by_device_id(device_id: i32) -> StorageResult<u64> {
        let conn = get_db_connection().await?;
        Ok(Action::find()
            .filter(ActionColumn::DeviceId.eq(device_id))
            .count(&conn)
            .await?)
    }

    /// Check if action exists by ID
    pub async fn exists(id: i32) -> StorageResult<bool> {
        let conn = get_db_connection().await?;
        let count = Action::find_by_id(id).count(&conn).await?;
        Ok(count > 0)
    }

    /// Check if action exists by device ID and command
    pub async fn exists_by_device_and_command(
        device_id: i32,
        command: &str,
    ) -> StorageResult<bool> {
        let conn = get_db_connection().await?;
        let count = Action::find()
            .filter(ActionColumn::DeviceId.eq(device_id))
            .filter(ActionColumn::Command.eq(command))
            .count(&conn)
            .await?;
        Ok(count > 0)
    }

    /// Check if action exists by device ID and command excluding the given ID
    pub async fn exists_by_device_and_command_exclude_id(
        id: i32,
        device_id: i32,
        command: &str,
    ) -> StorageResult<bool> {
        let conn = get_db_connection().await?;
        let count = Action::find()
            .filter(ActionColumn::Id.ne(id))
            .filter(ActionColumn::DeviceId.eq(device_id))
            .filter(ActionColumn::Command.eq(command))
            .count(&conn)
            .await?;
        Ok(count > 0)
    }

    /// Delete all actions by channel ID using subquery
    pub async fn delete_by_channel_id<C>(channel_id: i32, db: Option<&C>) -> StorageResult<()>
    where
        C: ConnectionTrait,
    {
        match db {
            Some(conn) => {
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
                    .exec(conn)
                    .await?;
            }
            None => {
                let conn = get_db_connection().await?;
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
                    .exec(&conn)
                    .await?;
            }
        }
        Ok(())
    }

    /// Receive complete ActionInfo pages in the caller's original byte domain.
    pub async fn page(
        params: ActionPageParams,
        receiving: &Shared<DataLease>,
    ) -> Result<read::ActionSnapshot, read::ReadError> {
        read::ActionSnapshot::page(get_db_connection().await?, params, receiving).await
    }
    /// Receive the original complete id-ordered action list.
    pub async fn list(
        receiving: &Shared<DataLease>,
    ) -> Result<read::ActionSnapshot, read::ReadError> {
        read::ActionSnapshot::list(get_db_connection().await?, receiving).await
    }
    /// Capture one complete Info projection without conflating absence and persisted errors.
    pub async fn detail(
        id: i32,
        receiving: &Shared<DataLease>,
    ) -> Result<Option<read::ActionSnapshot>, read::ReadError> {
        read::ActionSnapshot::detail(get_db_connection().await?, id, receiving).await
    }
    /// Keep the original by-device selection without a separate device existence query.
    pub async fn by_device(
        device_id: i32,
        sort: SortParams,
        receiving: &Shared<DataLease>,
    ) -> Result<read::ActionSnapshot, read::ReadError> {
        read::ActionSnapshot::by_device(get_db_connection().await?, device_id, sort, receiving)
            .await
    }
}
