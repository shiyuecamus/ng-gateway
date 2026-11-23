//! Complete RoleInfo snapshots, preserving original nullable/decode stage order.
use crate::native_text::{self, TextError};
use futures_util::StreamExt;
use ng_gateway_error::storage::StorageError;
use ng_gateway_models::enums::role::RoleType;
use ng_gateway_models::{domain::role::RolePageParams, enums::common::Status};
use ng_gateway_runtime::{
    admission::{ByteBudget, ByteLease, DataLease},
    allocation::{Buffer, Shared},
};
use sea_orm::{
    prelude::DateTimeUtc,
    sqlx::{self, sqlite::SqliteArguments, Arguments, Either, Executor, Row, Sqlite},
    ConnAcquireErr, DatabaseConnection, DatabaseConnectionType, DbErr, QueryResult, RuntimeErr,
    TryGetError, TryGetable,
};
const COLUMNS: &str =
    r#""id","name","code","sort","type","status","additional_info","created_at","updated_at""#;
/// Typed receiving/storage failures for this complete DTO surface.
#[derive(Debug, thiserror::Error)]
pub enum ReadError {
    /// Original storage/decoder error.
    #[error(transparent)]
    Storage(#[from] StorageError),
    /// Actual receiving capacity was refused.
    #[error("role receiving capacity exhausted")]
    Capacity,
    /// Named invalid paging repair, without an arbitrary page-size cap.
    #[error("page and pageSize must be positive and their offset must fit SQLite")]
    InvalidPage,
}
impl From<DbErr> for ReadError {
    fn from(error: DbErr) -> Self {
        Self::Storage(error.into())
    }
}
impl From<TextError> for ReadError {
    fn from(error: TextError) -> Self {
        match error {
            TextError::Storage(error) => Self::Storage(error),
            TextError::Capacity => Self::Capacity,
        }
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
fn deferred<T: TryGetable>(row: &QueryResult, column: &str) -> Result<Option<T>, ReadError> {
    match row.try_get_nullable("", column) {
        Ok(v) => Ok(Some(v)),
        Err(TryGetError::Null(_)) => Ok(None),
        Err(TryGetError::DbErr(e)) => Err(e.into()),
    }
}
/// Prefix attempts retain required NULL until JSON and both dates have decoded.
pub struct RolePrefix<'a> {
    /// Original id decode attempt.
    pub id: Option<i32>,
    /// Original name decode attempt.
    pub name: Option<&'a str>,
    /// Original code decode attempt.
    pub code: Option<&'a str>,
    /// Original sort decode attempt.
    pub sort: Option<i32>,
    /// Original type decode attempt.
    pub role_type: Option<RoleType>,
    /// Original status decode attempt.
    pub status: Option<Status>,
}
/// Resolved fields whose borrowed text remains attached to the snapshot.
pub struct RoleFields<'a> {
    /// Original id field.
    pub id: i32,
    /// Original name field.
    pub name: &'a str,
    /// Original code field.
    pub code: &'a str,
    /// Original sort field.
    pub sort: Option<i32>,
    /// Original type field.
    pub role_type: RoleType,
    /// Original status field.
    pub status: Status,
    /// SQL NULL stays None; JSON null stays Some(Value::Null).
    pub additional_info: Option<serde_json::Value>,
    /// Original nullable creation date.
    pub created_at: Option<DateTimeUtc>,
    /// Original nullable update date.
    pub updated_at: Option<DateTimeUtc>,
}
impl<'a> RolePrefix<'a> {
    /// Resolve required NULL in declaration order only after JSON/date attempts.
    pub fn finish(
        self,
        additional_info: Option<serde_json::Value>,
        dates: (Option<DateTimeUtc>, Option<DateTimeUtc>),
    ) -> Result<RoleFields<'a>, ReadError> {
        fn required<T>(value: Option<T>, column: &str) -> Result<T, ReadError> {
            value.ok_or_else(|| DbErr::from(TryGetError::Null(format!("{column:?}"))).into())
        }
        Ok(RoleFields {
            id: required(self.id, "id")?,
            name: required(self.name, "name")?,
            code: required(self.code, "code")?,
            sort: self.sort,
            role_type: required(self.role_type, "type")?,
            status: required(self.status, "status")?,
            additional_info,
            created_at: dates.0,
            updated_at: dates.1,
        })
    }
}
/// A borrowed native row; Web never receives SQLx or QueryResult.
pub struct RoleRow<'a> {
    row: &'a QueryResult,
    receiving: &'a Shared<DataLease>,
}
impl RoleRow<'_> {
    /// Try every prefix field in its original macro order.
    pub fn prefix(&self) -> Result<RolePrefix<'_>, ReadError> {
        Ok(RolePrefix {
            id: deferred(self.row, "id")?,
            name: native_text::text(self.row, "name")?,
            code: native_text::text(self.row, "code")?,
            sort: deferred(self.row, "sort")?,
            role_type: deferred(self.row, "type")?,
            status: deferred(self.row, "status")?,
        })
    }
    /// Borrow optional JSON with the original SQL type checks.
    pub fn additional_json(&self) -> Result<Option<&[u8]>, ReadError> {
        Ok(native_text::json(self.row, "additional_info")?)
    }
    /// Preserve the original column and native serde error object.
    pub fn json_error(error: serde_json::Error) -> StorageError {
        native_text::json_error("additional_info", error)
    }
    /// Try creation then update date, retaining input-bearing diagnostic text.
    pub fn dates(&self) -> Result<(Option<DateTimeUtc>, Option<DateTimeUtc>), ReadError> {
        let a = native_text::date(self.row, "created_at", self.receiving)?;
        let b = native_text::date(self.row, "updated_at", self.receiving)?;
        Ok((a, b))
    }
}
/// Original valid page metadata.
#[derive(Clone, Copy)]
pub struct PageBounds {
    /// Count before the independent row query.
    pub total: u64,
    /// Original floating-point ceiling page count.
    pub pages: u32,
    /// Positive one-based page.
    pub page: u32,
    /// Positive limit, not a receiving allocation size.
    pub page_size: u32,
}
/// Complete selected rows and their original receiving source.
pub struct RoleSnapshot {
    rows: Buffer<QueryResult>,
    receiving: Shared<DataLease>,
    pagination: Option<PageBounds>,
}
impl RoleSnapshot {
    /// Count then fetch, preserving inclusive naive-UTC time bounds and created_at DESC.
    pub async fn page(
        db: DatabaseConnection,
        params: RolePageParams,
        receiving: &Shared<DataLease>,
    ) -> Result<Self, ReadError> {
        let page = params
            .page
            .page
            .filter(|v| *v != 0)
            .ok_or(ReadError::InvalidPage)?;
        let page_size = params
            .page
            .page_size
            .filter(|v| *v != 0)
            .ok_or(ReadError::InvalidPage)?;
        let offset = i64::try_from(u64::from(page - 1) * u64::from(page_size))
            .map_err(|_| ReadError::InvalidPage)?;
        Self::sqlite(&db)?;
        let mut filter = String::new();
        for (present, clause) in [
            (params.name.is_some(), "name LIKE ?"),
            (params.status.is_some(), "status = ?"),
            (params.code.is_some(), "code LIKE ?"),
            (params.time_range.start_time.is_some(), "created_at >= ?"),
            (params.time_range.end_time.is_some(), "created_at <= ?"),
        ] {
            if present {
                filter.push_str(if filter.is_empty() {
                    " WHERE "
                } else {
                    " AND "
                });
                filter.push_str(clause);
            }
        }
        let total: i64 = {
            let mut connection = db
                .get_sqlite_connection_pool()
                .acquire()
                .await
                .map_err(acquire)?;
            sqlx::query_with::<Sqlite, _>(
                sqlx::AssertSqlSafe(format!("SELECT COUNT(*) FROM \"role\"{filter}")),
                Self::arguments(&params, receiving.budget())?,
            )
            .fetch_one(&mut *connection)
            .await
            .map_err(database)?
            .try_get(0)
            .map_err(database)?
        };
        let total = u64::try_from(total).map_err(|_| DbErr::Type("negative role count".into()))?;
        let mut arguments = Self::arguments(&params, receiving.budget())?;
        arguments
            .add(i64::from(page_size))
            .map_err(sqlx::Error::Encode)
            .map_err(database)?;
        arguments
            .add(offset)
            .map_err(sqlx::Error::Encode)
            .map_err(database)?;
        let mut rows = Buffer::default();
        Self::read_rows(
            &db,
            receiving.budget(),
            format!(
                "SELECT {COLUMNS} FROM \"role\"{filter} ORDER BY created_at DESC LIMIT ? OFFSET ?"
            ),
            arguments,
            &mut rows,
        )
        .await?;
        Ok(Self {
            rows,
            receiving: receiving.clone(),
            pagination: Some(PageBounds {
                total,
                pages: ((total as f64) / (page_size as f64)).ceil() as u32,
                page,
                page_size,
            }),
        })
    }
    /// Preserve the original absence of ORDER BY for list reads.
    pub async fn list(
        db: DatabaseConnection,
        receiving: &Shared<DataLease>,
    ) -> Result<Self, ReadError> {
        Self::sqlite(&db)?;
        let mut rows = Buffer::default();
        Self::read_rows(
            &db,
            receiving.budget(),
            format!("SELECT {COLUMNS} FROM \"role\""),
            SqliteArguments::default(),
            &mut rows,
        )
        .await?;
        Ok(Self {
            rows,
            receiving: receiving.clone(),
            pagination: None,
        })
    }
    /// Capture one row without decoding unrelated data on absence.
    pub async fn detail(
        db: DatabaseConnection,
        id: i32,
        receiving: &Shared<DataLease>,
    ) -> Result<Option<Self>, ReadError> {
        Self::sqlite(&db)?;
        let mut rows = Buffer::default();
        Self::read_rows(
            &db,
            receiving.budget(),
            format!("SELECT {COLUMNS} FROM \"role\" WHERE id=? LIMIT 1"),
            Self::identifier(id, receiving.budget())?,
            &mut rows,
        )
        .await?;
        Ok((!rows.is_empty()).then(|| Self {
            rows,
            receiving: receiving.clone(),
            pagination: None,
        }))
    }
    /// Decode all enabled canonical assignments; an empty result still means Some(empty).
    pub async fn assigned(
        db: DatabaseConnection,
        user_id: i32,
        receiving: &Shared<DataLease>,
    ) -> Result<Self, ReadError> {
        Self::sqlite(&db)?;
        let mut rows = Buffer::default();
        let sql = format!(
            r#"SELECT {COLUMNS} FROM "role" WHERE status=0 AND id IN (SELECT to_id FROM relation WHERE from_id=? AND from_type='USER' AND to_type='ROLE' AND type='contains')"#
        );
        Self::read_rows(
            &db,
            receiving.budget(),
            sql,
            Self::identifier(user_id, receiving.budget())?,
            &mut rows,
        )
        .await?;
        Ok(Self {
            rows,
            receiving: receiving.clone(),
            pagination: None,
        })
    }
    /// Borrow the original selected rows.
    pub fn rows(&self) -> impl ExactSizeIterator<Item = RoleRow<'_>> {
        self.rows.iter().map(move |row| RoleRow {
            row,
            receiving: &self.receiving,
        })
    }
    /// Page metadata exists only on the page constructor.
    pub fn pagination(&self) -> Option<PageBounds> {
        self.pagination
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
                ctx: "role receiving snapshot",
            }
            .into())
        }
    }
    fn identifier(id: i32, original: &ByteBudget) -> Result<SqliteArguments, ReadError> {
        let owner = Shared::try_new(original, || {
            DataLease::from(ByteLease::new(original.clone()))
        })
        .map_err(|_| ReadError::Capacity)?;
        let mut args = SqliteArguments::default();
        args.retain_data(&owner).map_err(|_| ReadError::Capacity)?;
        owner
            .grow(std::mem::size_of::<i32>())
            .map_err(|_| ReadError::Capacity)?;
        args.add(id)
            .map_err(sqlx::Error::Encode)
            .map_err(database)?;
        Ok(args)
    }
    fn arguments(
        params: &RolePageParams,
        original: &ByteBudget,
    ) -> Result<SqliteArguments, ReadError> {
        let owner = Shared::try_new(original, || {
            DataLease::from(ByteLease::new(original.clone()))
        })
        .map_err(|_| ReadError::Capacity)?;
        let mut args = SqliteArguments::default();
        args.retain_data(&owner).map_err(|_| ReadError::Capacity)?;
        args.reserve(7, 0);
        fn like(
            args: &mut SqliteArguments,
            owner: &Shared<DataLease>,
            text: &str,
        ) -> Result<(), ReadError> {
            let n = text.len().checked_add(2).ok_or(ReadError::Capacity)?;
            owner.grow(n).map_err(|_| ReadError::Capacity)?;
            let mut value = String::new();
            value
                .try_reserve_exact(n)
                .map_err(|_| ReadError::Capacity)?;
            if value.capacity() != n {
                return Err(ReadError::Capacity);
            }
            value.push('%');
            value.push_str(text);
            value.push('%');
            args.add(value)
                .map_err(sqlx::Error::Encode)
                .map_err(database)?;
            Ok(())
        }
        if let Some(value) = &params.name {
            like(&mut args, &owner, value)?;
        }
        if let Some(value) = params.status {
            owner
                .grow(std::mem::size_of::<i32>())
                .map_err(|_| ReadError::Capacity)?;
            args.add(value)
                .map_err(sqlx::Error::Encode)
                .map_err(database)?;
        }
        if let Some(value) = &params.code {
            like(&mut args, &owner, value)?;
        }
        for value in [params.time_range.start_time, params.time_range.end_time]
            .into_iter()
            .flatten()
        {
            args.add(native_text::time_parameter(value, &owner)?)
                .map_err(sqlx::Error::Encode)
                .map_err(database)?;
        }
        Ok(args)
    }
    fn push(
        rows: &mut Buffer<QueryResult>,
        original: &ByteBudget,
        row: QueryResult,
    ) -> Result<(), ReadError> {
        if rows.len() == rows.capacity() {
            let next = rows
                .capacity()
                .checked_mul(2)
                .ok_or(ReadError::Capacity)?
                .max(4);
            rows.try_grow_capacity(original, next)
                .map_err(|_| ReadError::Capacity)?;
        }
        rows.try_push_with(|| row).map_err(|_| ReadError::Capacity)
    }
    async fn read_rows(
        db: &DatabaseConnection,
        original: &ByteBudget,
        sql: String,
        arguments: SqliteArguments,
        rows: &mut Buffer<QueryResult>,
    ) -> Result<(), ReadError> {
        let mut connection = db
            .get_sqlite_connection_pool()
            .acquire()
            .await
            .map_err(acquire)?;
        let mut first_error = None;
        let mut completions = 0usize;
        {
            let mut results = (&mut *connection).fetch_many(sqlx::query_with::<Sqlite, _>(
                sqlx::AssertSqlSafe(sql),
                arguments,
            ));
            while let Some(result) = results.next().await {
                match result {
                    Ok(Either::Right(row)) if first_error.is_none() => {
                        if let Err(error) = Self::push(rows, original, row.into()) {
                            first_error = Some(error);
                        }
                    }
                    Ok(Either::Right(_)) => {}
                    Ok(Either::Left(_)) => completions = completions.saturating_add(1),
                    Err(error) if first_error.is_none() => first_error = Some(database(error)),
                    Err(_) => {}
                }
            }
        }
        if let Some(error) = first_error {
            return Err(error);
        }
        if completions != 1 {
            connection.close().await.map_err(database)?;
            return Err(database(sqlx::Error::Protocol(
                "role snapshot did not produce exactly one completion".into(),
            )));
        }
        Ok(())
    }
}
