//! Complete menu projections, with owned query text and native argument receipts.

use crate::persistence::integer_enum::MenuType;
use futures_util::StreamExt;
use ng_gateway_domain::{
    enums::common::Status,
    error::storage::StorageError,
    ports::menu::{MenuFields, MenuReadError, MenuRows},
};
use ng_gateway_runtime::{
    admission::{ByteBudget, ByteLease, DataLease},
    allocation::{Buffer, Shared},
};
use sea_orm::{
    sqlx::{
        self,
        sqlite::{SqliteArguments, SqliteRow},
        Arguments, Either, Executor, Row, Sqlite, Type, ValueRef,
    },
    ConnAcquireErr, DatabaseConnection, DatabaseConnectionType, DbErr, QueryResult, RuntimeErr,
    TryGetError, TryGetable,
};
use sqlx::{error as sqlx_error, Error as SqlxError};
use std::mem::size_of;

const SELECT: &str = "SELECT id,parent_id,name,type,path,component,sort,title,icon,affix_tab,keep_alive,hide_in_menu,hide_children_in_menu FROM menu";

fn storage(error: DbErr) -> MenuReadError {
    MenuReadError::Storage(StorageError::database(error))
}

fn database(error: SqlxError) -> MenuReadError {
    storage(DbErr::Query(RuntimeErr::SqlxError(error.into())))
}

fn acquire(error: SqlxError) -> MenuReadError {
    storage(match error {
        SqlxError::PoolTimedOut => DbErr::ConnectionAcquire(ConnAcquireErr::Timeout),
        SqlxError::PoolClosed => DbErr::ConnectionAcquire(ConnAcquireErr::ConnectionClosed),
        other => DbErr::Conn(RuntimeErr::SqlxError(other.into())),
    })
}

fn native(row: &QueryResult) -> Result<&SqliteRow, MenuReadError> {
    row.try_as_sqlite_row().ok_or_else(|| {
        storage(DbErr::BackendNotSupported {
            db: "non-SQLite",
            ctx: "menu receiving snapshot",
        })
    })
}

fn text<'a>(row: &'a QueryResult, column: &str) -> Result<Option<&'a str>, MenuReadError> {
    let row = native(row)?;
    let raw = row.try_get_raw(column).map_err(database)?;
    if !raw.is_null() && !<Option<String> as Type<Sqlite>>::compatible(&raw.type_info()) {
        return Err(database(SqlxError::ColumnDecode {
            index: format!("{column:?}"),
            source: sqlx_error::mismatched_types::<Sqlite, Option<String>>(&raw.type_info()),
        }));
    }
    row.try_get_unchecked(column).map_err(database)
}

fn deferred<T: TryGetable>(row: &QueryResult, column: &str) -> Result<Option<T>, MenuReadError> {
    match row.try_get_nullable("", column) {
        Ok(value) => Ok(Some(value)),
        Err(TryGetError::Null(_)) => Ok(None),
        Err(TryGetError::DbErr(error)) => Err(storage(error)),
    }
}

fn required<T>(value: Option<T>, column: &str) -> Result<T, MenuReadError> {
    value.ok_or_else(|| storage(DbErr::from(TryGetError::Null(format!("{column:?}")))))
}

/// Preserve DerivePartialModel's DbErr-first and deferred-NULL field order.
fn fields(row: &QueryResult) -> Result<MenuFields<'_>, MenuReadError> {
    let id = deferred(row, "id")?;
    let parent_id = deferred(row, "parent_id")?;
    let name = text(row, "name")?;
    let kind = deferred::<MenuType>(row, "type")?;
    let path = text(row, "path")?;
    let component = text(row, "component")?;
    let sort = deferred(row, "sort")?;
    let title = text(row, "title")?;
    let icon = text(row, "icon")?;
    let affix_tab = deferred(row, "affix_tab")?;
    let keep_alive = deferred(row, "keep_alive")?;
    let hide_in_menu = deferred(row, "hide_in_menu")?;
    let hide_children_in_menu = deferred(row, "hide_children_in_menu")?;
    Ok(MenuFields {
        id: required(id, "id")?,
        parent_id: required(parent_id, "parent_id")?,
        name: required(name, "name")?,
        r#type: required(kind, "type")?.into(),
        path,
        component,
        sort,
        title,
        icon,
        affix_tab: required(affix_tab, "affix_tab")?,
        keep_alive: required(keep_alive, "keep_alive")?,
        hide_in_menu: required(hide_in_menu, "hide_in_menu")?,
        hide_children_in_menu: required(hide_children_in_menu, "hide_children_in_menu")?,
    })
}

/// One application-owned SQL String retires before its exact backing receipt.
struct MenuSql {
    text: String,
    _credit: ByteLease,
}

impl MenuSql {
    fn new(original: &ByteBudget, bytes: usize) -> Result<Self, MenuReadError> {
        let credit = original.reserve(bytes).ok_or(MenuReadError::Capacity)?;
        let mut text = String::new();
        text.try_reserve_exact(bytes)
            .map_err(|_| MenuReadError::Capacity)?;
        if text.capacity() != bytes {
            return Err(MenuReadError::Capacity);
        }
        Ok(Self {
            text,
            _credit: credit,
        })
    }
}

/// The two real menu read queries own native rows until full receiving finishes.
pub(super) struct MenuSnapshot {
    rows: Buffer<QueryResult>,
}

impl MenuSnapshot {
    /// Preserve enabled/status selection and sort ASC without adding an id tie.
    pub(super) async fn with_status(
        db: DatabaseConnection,
        status: Status,
        receiving: &Shared<DataLease>,
    ) -> Result<Self, MenuReadError> {
        Self::sqlite(&db)?;
        let original = receiving.budget();
        let owner = Self::argument_owner(original, 1)?;
        let mut arguments = SqliteArguments::default();
        arguments
            .retain_data(&owner)
            .map_err(|_| MenuReadError::Capacity)?;
        arguments
            .add(status as i16)
            .map_err(SqlxError::Encode)
            .map_err(database)?;
        const SUFFIX: &str = " WHERE status=? ORDER BY sort ASC";
        let size = SELECT
            .len()
            .checked_add(SUFFIX.len())
            .ok_or(MenuReadError::Capacity)?;
        let mut sql = MenuSql::new(original, size)?;
        sql.text.push_str(SELECT);
        sql.text.push_str(SUFFIX);
        Self::read_rows(&db, original, sql, arguments).await
    }

    /// Preserve the original role-to-menu IN selection, including empty-id queries.
    pub(super) async fn assigned(
        db: DatabaseConnection,
        roles: &[i32],
        status: Status,
        receiving: &Shared<DataLease>,
    ) -> Result<Self, MenuReadError> {
        Self::sqlite(&db)?;
        let original = receiving.budget();
        let count = roles.len().checked_add(1).ok_or(MenuReadError::Capacity)?;
        let owner = Self::argument_owner(original, count)?;
        let mut arguments = SqliteArguments::default();
        arguments
            .retain_data(&owner)
            .map_err(|_| MenuReadError::Capacity)?;
        arguments.reserve(count, 0);
        const WHERE: &str = " WHERE id IN (SELECT to_id FROM relation WHERE ";
        const SUFFIX: &str =
            " AND from_type='ROLE' AND to_type='MENU' AND type='contains') AND status=?";
        let predicate = if roles.is_empty() {
            "1 = 2".len()
        } else {
            roles
                .len()
                .checked_mul(2)
                .and_then(|bytes| bytes.checked_sub(1))
                .and_then(|bytes| bytes.checked_add("from_id IN (".len() + 1))
                .ok_or(MenuReadError::Capacity)?
        };
        let size = SELECT
            .len()
            .checked_add(WHERE.len())
            .and_then(|bytes| bytes.checked_add(predicate))
            .and_then(|bytes| bytes.checked_add(SUFFIX.len()))
            .ok_or(MenuReadError::Capacity)?;
        let mut sql = MenuSql::new(original, size)?;
        sql.text.push_str(SELECT);
        sql.text.push_str(WHERE);
        if roles.is_empty() {
            sql.text.push_str("1 = 2");
        } else {
            sql.text.push_str("from_id IN (");
            for (index, id) in roles.iter().copied().enumerate() {
                if index != 0 {
                    sql.text.push(',');
                }
                sql.text.push('?');
                arguments
                    .add(id)
                    .map_err(SqlxError::Encode)
                    .map_err(database)?;
            }
            sql.text.push(')');
        }
        sql.text.push_str(SUFFIX);
        arguments
            .add(status as i16)
            .map_err(SqlxError::Encode)
            .map_err(database)?;
        Self::read_rows(&db, original, sql, arguments).await
    }

    fn argument_owner(
        original: &ByteBudget,
        count: usize,
    ) -> Result<Shared<DataLease>, MenuReadError> {
        let owner = Shared::try_new(original, || {
            DataLease::from(ByteLease::new(original.clone()))
        })
        .map_err(|_| MenuReadError::Capacity)?;
        // SQLx's i16 status encoder and i32 role encoder both store Int(i32).
        owner
            .grow(
                count
                    .checked_mul(size_of::<i32>())
                    .ok_or(MenuReadError::Capacity)?,
            )
            .map_err(|_| MenuReadError::Capacity)?;
        Ok(owner)
    }

    fn sqlite(db: &DatabaseConnection) -> Result<(), MenuReadError> {
        if matches!(
            &db.inner,
            DatabaseConnectionType::SqlxSqlitePoolConnection(_)
        ) {
            Ok(())
        } else {
            Err(storage(DbErr::BackendNotSupported {
                db: "non-SQLite",
                ctx: "menu receiving snapshot",
            }))
        }
    }

    async fn read_rows(
        db: &DatabaseConnection,
        original: &ByteBudget,
        sql: MenuSql,
        arguments: SqliteArguments,
    ) -> Result<Self, MenuReadError> {
        let mut connection = db
            .get_sqlite_connection_pool()
            .acquire()
            .await
            .map_err(acquire)?;
        let mut rows: Buffer<QueryResult> = Buffer::default();
        let mut first_error = None;
        let mut completions = 0usize;
        {
            // The native query borrows MenuSql's text; stream/cancellation drops it
            // before the original String and its local receipt. SQLite's private
            // statement-cache control copy is a separate existing boundary.
            let mut results = (&mut *connection).fetch_many(sqlx::query_with::<Sqlite, _>(
                sqlx::AssertSqlSafe(sql.text.as_str()),
                arguments,
            ));
            while let Some(result) = results.next().await {
                match result {
                    Ok(Either::Right(row)) if first_error.is_none() => {
                        if rows.len() == rows.capacity() {
                            let capacity = rows.capacity().checked_mul(2).map(|value| value.max(4));
                            match capacity {
                                Some(capacity) => {
                                    if rows.try_grow_capacity(original, capacity).is_err() {
                                        first_error = Some(MenuReadError::Capacity);
                                    }
                                }
                                None => first_error = Some(MenuReadError::Capacity),
                            }
                        }
                        if first_error.is_none() && rows.try_push_with(|| row.into()).is_err() {
                            first_error = Some(MenuReadError::Capacity);
                        }
                    }
                    Ok(Either::Right(_)) => {}
                    Ok(Either::Left(_)) => completions = completions.saturating_add(1),
                    Err(error) if first_error.is_none() => first_error = Some(database(error)),
                    Err(_) => {}
                }
            }
        }
        drop(sql);
        if let Some(error) = first_error {
            return Err(error);
        }
        if completions != 1 {
            connection.close().await.map_err(database)?;
            return Err(database(SqlxError::Protocol(
                "menu snapshot omitted completion".into(),
            )));
        }
        Ok(Self { rows })
    }
}

impl MenuRows for MenuSnapshot {
    fn fields_at(&self, index: usize) -> Option<Result<MenuFields<'_>, MenuReadError>> {
        self.rows.get(index).map(fields)
    }
}
