//! Complete menu projections, with owned query text and native argument receipts.

use futures_util::StreamExt;
use ng_gateway_error::storage::StorageError;
use ng_gateway_models::enums::{common::Status, menu::MenuType};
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
use std::mem::size_of;

const SELECT: &str = "SELECT id,parent_id,name,type,path,component,sort,title,icon,affix_tab,keep_alive,hide_in_menu,hide_children_in_menu FROM menu";

/// Keep original storage failures separate from receiving admission refusals.
#[derive(Debug, thiserror::Error)]
pub enum ReadError {
    /// Original query, acquisition or native field failure.
    #[error(transparent)]
    Storage(#[from] StorageError),
    /// The original byte domain or a fallible backing allocation refused growth.
    #[error("menu receiving capacity exhausted")]
    Capacity,
}

impl From<DbErr> for ReadError {
    fn from(error: DbErr) -> Self {
        Self::Storage(error.into())
    }
}

fn database(error: sqlx::Error) -> ReadError {
    DbErr::Query(RuntimeErr::SqlxError(error.into())).into()
}

fn acquire(error: sqlx::Error) -> ReadError {
    match error {
        sqlx::Error::PoolTimedOut => DbErr::ConnectionAcquire(ConnAcquireErr::Timeout),
        sqlx::Error::PoolClosed => DbErr::ConnectionAcquire(ConnAcquireErr::ConnectionClosed),
        other => DbErr::Conn(RuntimeErr::SqlxError(other.into())),
    }
    .into()
}

fn native(row: &QueryResult) -> Result<&SqliteRow, ReadError> {
    row.try_as_sqlite_row().ok_or_else(|| {
        DbErr::BackendNotSupported {
            db: "non-SQLite",
            ctx: "menu receiving snapshot",
        }
        .into()
    })
}

fn text<'a>(row: &'a QueryResult, column: &str) -> Result<Option<&'a str>, ReadError> {
    let row = native(row)?;
    let raw = row.try_get_raw(column).map_err(database)?;
    if !raw.is_null() && !<Option<String> as Type<Sqlite>>::compatible(&raw.type_info()) {
        return Err(database(sqlx::Error::ColumnDecode {
            index: format!("{column:?}"),
            source: sqlx::error::mismatched_types::<Sqlite, Option<String>>(&raw.type_info()),
        }));
    }
    row.try_get_unchecked(column).map_err(database)
}

fn deferred<T: TryGetable>(row: &QueryResult, column: &str) -> Result<Option<T>, ReadError> {
    match row.try_get_nullable("", column) {
        Ok(value) => Ok(Some(value)),
        Err(TryGetError::Null(_)) => Ok(None),
        Err(TryGetError::DbErr(error)) => Err(error.into()),
    }
}

fn required<T>(value: Option<T>, column: &str) -> Result<T, ReadError> {
    value.ok_or_else(|| DbErr::from(TryGetError::Null(format!("{column:?}"))).into())
}

/// Original menu fields resolved only after all native decoding attempts succeed.
pub struct MenuFields<'a> {
    /// Menu identity.
    pub id: i32,
    /// Original parent identity; no authorization ancestor is fabricated.
    pub parent_id: i32,
    /// Borrowed required name.
    pub name: &'a str,
    /// Original menu type decoder result.
    pub r#type: MenuType,
    /// Original nullable path.
    pub path: Option<&'a str>,
    /// Original nullable component.
    pub component: Option<&'a str>,
    /// Original nullable sort value.
    pub sort: Option<i32>,
    /// Original nullable title.
    pub title: Option<&'a str>,
    /// Original nullable icon.
    pub icon: Option<&'a str>,
    /// Original required fixed-tab flag.
    pub affix_tab: bool,
    /// Original required keep-alive flag.
    pub keep_alive: bool,
    /// Original required hidden-menu flag.
    pub hide_in_menu: bool,
    /// Original required hidden-children flag.
    pub hide_children_in_menu: bool,
}

/// Borrow a selected native row without exposing SQLx to Web.
pub struct MenuRow<'a>(&'a QueryResult);

impl MenuRow<'_> {
    /// Preserve DerivePartialModel's DbErr-first and deferred-NULL field order.
    pub fn fields(&self) -> Result<MenuFields<'_>, ReadError> {
        let id = deferred(self.0, "id")?;
        let parent_id = deferred(self.0, "parent_id")?;
        let name = text(self.0, "name")?;
        let kind = deferred(self.0, "type")?;
        let path = text(self.0, "path")?;
        let component = text(self.0, "component")?;
        let sort = deferred(self.0, "sort")?;
        let title = text(self.0, "title")?;
        let icon = text(self.0, "icon")?;
        let affix_tab = deferred(self.0, "affix_tab")?;
        let keep_alive = deferred(self.0, "keep_alive")?;
        let hide_in_menu = deferred(self.0, "hide_in_menu")?;
        let hide_children_in_menu = deferred(self.0, "hide_children_in_menu")?;
        Ok(MenuFields {
            id: required(id, "id")?,
            parent_id: required(parent_id, "parent_id")?,
            name: required(name, "name")?,
            r#type: required(kind, "type")?,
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
}

/// One application-owned SQL String retires before its exact backing receipt.
struct MenuSql {
    text: String,
    _credit: ByteLease,
}

impl MenuSql {
    fn new(original: &ByteBudget, bytes: usize) -> Result<Self, ReadError> {
        let credit = original.reserve(bytes).ok_or(ReadError::Capacity)?;
        let mut text = String::new();
        text.try_reserve_exact(bytes)
            .map_err(|_| ReadError::Capacity)?;
        if text.capacity() != bytes {
            return Err(ReadError::Capacity);
        }
        Ok(Self {
            text,
            _credit: credit,
        })
    }
}

/// The two real menu read queries own native rows until full receiving finishes.
pub struct MenuSnapshot {
    rows: Buffer<QueryResult>,
}

impl MenuSnapshot {
    /// Preserve enabled/status selection and sort ASC without adding an id tie.
    pub async fn with_status(
        db: DatabaseConnection,
        status: Status,
        receiving: &Shared<DataLease>,
    ) -> Result<Self, ReadError> {
        Self::sqlite(&db)?;
        let original = receiving.budget();
        let owner = Self::argument_owner(original, 1)?;
        let mut arguments = SqliteArguments::default();
        arguments
            .retain_data(&owner)
            .map_err(|_| ReadError::Capacity)?;
        arguments
            .add(status as i16)
            .map_err(sqlx::Error::Encode)
            .map_err(database)?;
        const SUFFIX: &str = " WHERE status=? ORDER BY sort ASC";
        let size = SELECT
            .len()
            .checked_add(SUFFIX.len())
            .ok_or(ReadError::Capacity)?;
        let mut sql = MenuSql::new(original, size)?;
        sql.text.push_str(SELECT);
        sql.text.push_str(SUFFIX);
        Self::read_rows(&db, original, sql, arguments).await
    }

    /// Preserve the original role-to-menu IN selection, including empty-id queries.
    pub async fn assigned(
        db: DatabaseConnection,
        roles: &[i32],
        status: Status,
        receiving: &Shared<DataLease>,
    ) -> Result<Self, ReadError> {
        Self::sqlite(&db)?;
        let original = receiving.budget();
        let count = roles.len().checked_add(1).ok_or(ReadError::Capacity)?;
        let owner = Self::argument_owner(original, count)?;
        let mut arguments = SqliteArguments::default();
        arguments
            .retain_data(&owner)
            .map_err(|_| ReadError::Capacity)?;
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
                .ok_or(ReadError::Capacity)?
        };
        let size = SELECT
            .len()
            .checked_add(WHERE.len())
            .and_then(|bytes| bytes.checked_add(predicate))
            .and_then(|bytes| bytes.checked_add(SUFFIX.len()))
            .ok_or(ReadError::Capacity)?;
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
                    .map_err(sqlx::Error::Encode)
                    .map_err(database)?;
            }
            sql.text.push(')');
        }
        sql.text.push_str(SUFFIX);
        arguments
            .add(status as i16)
            .map_err(sqlx::Error::Encode)
            .map_err(database)?;
        Self::read_rows(&db, original, sql, arguments).await
    }

    /// Borrow every selected record while the snapshot retains its native row leases.
    pub fn rows(&self) -> impl ExactSizeIterator<Item = MenuRow<'_>> {
        self.rows.iter().map(MenuRow)
    }

    fn argument_owner(original: &ByteBudget, count: usize) -> Result<Shared<DataLease>, ReadError> {
        let owner = Shared::try_new(original, || {
            DataLease::from(ByteLease::new(original.clone()))
        })
        .map_err(|_| ReadError::Capacity)?;
        // SQLx's i16 status encoder and i32 role encoder both store Int(i32).
        owner
            .grow(
                count
                    .checked_mul(size_of::<i32>())
                    .ok_or(ReadError::Capacity)?,
            )
            .map_err(|_| ReadError::Capacity)?;
        Ok(owner)
    }

    fn sqlite(db: &DatabaseConnection) -> Result<(), ReadError> {
        if matches!(
            &db.inner,
            DatabaseConnectionType::SqlxSqlitePoolConnection(_)
        ) {
            Ok(())
        } else {
            Err(DbErr::BackendNotSupported {
                db: "non-SQLite",
                ctx: "menu receiving snapshot",
            }
            .into())
        }
    }

    async fn read_rows(
        db: &DatabaseConnection,
        original: &ByteBudget,
        sql: MenuSql,
        arguments: SqliteArguments,
    ) -> Result<Self, ReadError> {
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
                                        first_error = Some(ReadError::Capacity);
                                    }
                                }
                                None => first_error = Some(ReadError::Capacity),
                            }
                        }
                        if first_error.is_none() && rows.try_push_with(|| row.into()).is_err() {
                            first_error = Some(ReadError::Capacity);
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
            return Err(database(sqlx::Error::Protocol(
                "menu snapshot omitted completion".into(),
            )));
        }
        Ok(Self { rows })
    }
}
