//! Complete UserInfo snapshots, preserving original nullable/decode stage order.
use crate::native_text::{self, TextError};
use futures_util::StreamExt;
use ng_gateway_error::storage::StorageError;
use ng_gateway_models::{domain::user::UserPageParams, enums::common::Status};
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
const COLUMNS: &str = r#""id","username","nickname","avatar","phone","email","status","additional_info","created_at","updated_at""#;
/// Typed receiving/storage failures for this complete DTO surface.
#[derive(Debug, thiserror::Error)]
pub enum ReadError {
    /// Original storage/decoder error.
    #[error(transparent)]
    Storage(#[from] StorageError),
    /// Actual receiving capacity was refused.
    #[error("user receiving capacity exhausted")]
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
pub struct UserPrefix<'a> {
    /// Original id decode attempt.
    pub id: Option<i32>,
    /// Original username decode attempt.
    pub username: Option<&'a str>,
    /// Original nickname decode attempt.
    pub nickname: Option<&'a str>,
    /// Original avatar decode attempt.
    pub avatar: Option<&'a str>,
    /// Original phone decode attempt.
    pub phone: Option<&'a str>,
    /// Original email decode attempt.
    pub email: Option<&'a str>,
    /// Original status decode attempt.
    pub status: Option<Status>,
}
/// Resolved fields whose borrowed text remains attached to the snapshot.
pub struct UserFields<'a> {
    /// Original id field.
    pub id: i32,
    /// Original username field.
    pub username: &'a str,
    /// Original nickname field.
    pub nickname: &'a str,
    /// Original avatar field.
    pub avatar: Option<&'a str>,
    /// Original phone field.
    pub phone: Option<&'a str>,
    /// Original email field.
    pub email: Option<&'a str>,
    /// Original status field.
    pub status: Status,
    /// SQL NULL stays None; JSON null stays Some(Value::Null).
    pub additional_info: Option<serde_json::Value>,
    /// Original nullable creation date.
    pub created_at: Option<DateTimeUtc>,
    /// Original nullable update date.
    pub updated_at: Option<DateTimeUtc>,
}
impl<'a> UserPrefix<'a> {
    /// Resolve required NULL in declaration order only after JSON/date attempts.
    pub fn finish(
        self,
        additional_info: Option<serde_json::Value>,
        dates: (Option<DateTimeUtc>, Option<DateTimeUtc>),
    ) -> Result<UserFields<'a>, ReadError> {
        fn required<T>(value: Option<T>, column: &str) -> Result<T, ReadError> {
            value.ok_or_else(|| DbErr::from(TryGetError::Null(format!("{column:?}"))).into())
        }
        Ok(UserFields {
            id: required(self.id, "id")?,
            username: required(self.username, "username")?,
            nickname: required(self.nickname, "nickname")?,
            avatar: self.avatar,
            phone: self.phone,
            email: self.email,
            status: required(self.status, "status")?,
            additional_info,
            created_at: dates.0,
            updated_at: dates.1,
        })
    }
}
/// A borrowed native row; Web never receives SQLx or QueryResult.
pub struct UserRow<'a> {
    row: &'a QueryResult,
    receiving: &'a Shared<DataLease>,
}
impl UserRow<'_> {
    /// Try every prefix field in its original macro order.
    pub fn prefix(&self) -> Result<UserPrefix<'_>, ReadError> {
        Ok(UserPrefix {
            id: deferred(self.row, "id")?,
            username: native_text::text(self.row, "username")?,
            nickname: native_text::text(self.row, "nickname")?,
            avatar: native_text::text(self.row, "avatar")?,
            phone: native_text::text(self.row, "phone")?,
            email: native_text::text(self.row, "email")?,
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
pub struct UserSnapshot {
    rows: Buffer<QueryResult>,
    receiving: Shared<DataLease>,
    pagination: Option<PageBounds>,
}
impl UserSnapshot {
    /// Count then fetch, preserving inclusive naive-UTC time bounds and created_at DESC.
    pub async fn page(
        db: DatabaseConnection,
        params: UserPageParams,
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
            (params.username.is_some(), "username LIKE ?"),
            (params.status.is_some(), "status = ?"),
            (params.email.is_some(), "email LIKE ?"),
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
                sqlx::AssertSqlSafe(format!("SELECT COUNT(*) FROM \"user\"{filter}")),
                Self::arguments(&params, receiving.budget())?,
            )
            .fetch_one(&mut *connection)
            .await
            .map_err(database)?
            .try_get(0)
            .map_err(database)?
        };
        let total = u64::try_from(total).map_err(|_| DbErr::Type("negative user count".into()))?;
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
                "SELECT {COLUMNS} FROM \"user\"{filter} ORDER BY created_at DESC LIMIT ? OFFSET ?"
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
            format!("SELECT {COLUMNS} FROM \"user\""),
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
            format!("SELECT {COLUMNS} FROM \"user\" WHERE id=? LIMIT 1"),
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
    /// Preserve the role-dialog's existence-only precheck, without decoding UserInfo.
    pub async fn exists(
        db: DatabaseConnection,
        id: i32,
        receiving: &Shared<DataLease>,
    ) -> Result<bool, ReadError> {
        Self::sqlite(&db)?;
        let mut connection = db
            .get_sqlite_connection_pool()
            .acquire()
            .await
            .map_err(acquire)?;
        let count: i64 = sqlx::query_with::<Sqlite, _>(
            sqlx::AssertSqlSafe(r#"SELECT COUNT(*) FROM "user" WHERE id=?"#),
            Self::identifier(id, receiving.budget())?,
        )
        .fetch_one(&mut *connection)
        .await
        .map_err(database)?
        .try_get(0)
        .map_err(database)?;
        Ok(count > 0)
    }
    /// Borrow the original selected rows.
    pub fn rows(&self) -> impl ExactSizeIterator<Item = UserRow<'_>> {
        self.rows.iter().map(move |row| UserRow {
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
                ctx: "user receiving snapshot",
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
        params: &UserPageParams,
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
        if let Some(value) = &params.username {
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
        if let Some(value) = &params.email {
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
                "user snapshot did not produce exactly one completion".into(),
            )));
        }
        Ok(())
    }
}
