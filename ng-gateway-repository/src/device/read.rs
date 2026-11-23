//! DeviceInfo snapshots; native rows and owned SQL parameters stay in Repository.
use futures_util::StreamExt;
use ng_gateway_error::storage::StorageError;
use ng_gateway_models::{
    domain::{
        common::{SortOrder, SortParams},
        device::DevicePageParams,
    },
    enums::common::Status,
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

const COLUMNS: &str = "id,channel_id,device_name,device_type,status,driver_config";

/// Preserve storage errors separately from receiving admission and invalid pagination.
#[derive(Debug, thiserror::Error)]
pub enum ReadError {
    /// Original database or storage error.
    #[error(transparent)]
    Storage(#[from] StorageError),
    /// Original receiving domain refused actual backing.
    #[error("device receiving capacity exhausted")]
    Capacity,
    /// Named repair for zero/missing paging and SQLite offset overflow.
    #[error("page and pageSize must be positive and their offset must fit SQLite")]
    InvalidPage,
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
            ctx: "device receiving snapshot",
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

/// Required NULL remains deferred until optional JSON has also decoded.
pub struct DevicePrefix<'a> {
    /// Original optional attempt at required device id.
    pub id: Option<i32>,
    /// Original optional attempt at required channel id.
    pub channel_id: Option<i32>,
    /// Borrowed required name, retaining SQL NULL until final resolution.
    pub device_name: Option<&'a str>,
    /// Borrowed required type, retaining SQL NULL until final resolution.
    pub device_type: Option<&'a str>,
    /// Original ActiveEnum status decoder result.
    pub status: Option<Status>,
}
/// Fully resolved fields; Web copies only the two borrowed strings.
pub struct DeviceFields<'a> {
    /// Persisted device id.
    pub id: i32,
    /// Persisted channel id.
    pub channel_id: i32,
    /// Borrowed device name.
    pub device_name: &'a str,
    /// Borrowed device type.
    pub device_type: &'a str,
    /// Persisted status.
    pub status: Status,
    /// SQL NULL is None; JSON literal null remains Some(Value::Null).
    pub driver_config: Option<serde_json::Value>,
}
impl<'a> DevicePrefix<'a> {
    /// Resolve original required-field NULL errors in declaration order after JSON.
    pub fn finish(
        self,
        driver_config: Option<serde_json::Value>,
    ) -> Result<DeviceFields<'a>, ReadError> {
        fn required<T>(value: Option<T>, column: &str) -> Result<T, ReadError> {
            value.ok_or_else(|| DbErr::from(TryGetError::Null(format!("{column:?}"))).into())
        }
        Ok(DeviceFields {
            id: required(self.id, "id")?,
            channel_id: required(self.channel_id, "channel_id")?,
            device_name: required(self.device_name, "device_name")?,
            device_type: required(self.device_type, "device_type")?,
            status: required(self.status, "status")?,
            driver_config,
        })
    }
}
/// Borrowed selected row; no SQLx or QueryResult type crosses the repository API.
pub struct DeviceRow<'a>(&'a QueryResult);
impl DeviceRow<'_> {
    /// Decode fixed/text fields in the original macro's order, deferring required NULL.
    pub fn prefix(&self) -> Result<DevicePrefix<'_>, ReadError> {
        Ok(DevicePrefix {
            id: deferred(self.0, "id")?,
            channel_id: deferred(self.0, "channel_id")?,
            device_name: text(self.0, "device_name")?,
            device_type: text(self.0, "device_type")?,
            status: deferred(self.0, "status")?,
        })
    }
    /// Borrow original optional JSON bytes after the native SQL type check.
    pub fn driver_json(&self) -> Result<Option<&[u8]>, ReadError> {
        let row = native(self.0)?;
        let raw = row.try_get_raw("driver_config").map_err(database)?;
        if raw.is_null() {
            return Ok(None);
        }
        if !<sqlx::types::Json<serde_json::Value> as Type<Sqlite>>::compatible(&raw.type_info()) {
            return Err(database(sqlx::Error::ColumnDecode {
                index: format!("{:?}", "driver_config"),
                source: sqlx::error::mismatched_types::<Sqlite, Option<serde_json::Value>>(
                    &raw.type_info(),
                ),
            }));
        }
        row.try_get_unchecked("driver_config")
            .map(Some)
            .map_err(database)
    }
    /// Retain native full-slice serde diagnostics at the original SQL column.
    pub fn json_error(error: serde_json::Error) -> StorageError {
        StorageError::DBError(DbErr::Query(RuntimeErr::SqlxError(
            sqlx::Error::ColumnDecode {
                index: format!("{:?}", "driver_config"),
                source: Box::new(error),
            }
            .into(),
        )))
    }
}
/// Original page wire metadata for valid paging.
#[derive(Clone, Copy)]
pub struct PageBounds {
    /// Count observed before the nontransactional row query.
    pub total: u64,
    /// Original floating-point ceiling page count.
    pub pages: u32,
    /// Positive one-based page.
    pub page: u32,
    /// Positive page size, never used as receiving preallocation.
    pub page_size: u32,
}
/// Selected rows retain actual SQLite data and independently admitted reference storage.
pub struct DeviceSnapshot {
    rows: Buffer<QueryResult>,
    pagination: Option<PageBounds>,
}
impl DeviceSnapshot {
    /// Count then fetch a page, preserving original filter, order and ignored timeRange semantics.
    pub async fn page(
        db: DatabaseConnection,
        params: DevicePageParams,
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
            (params.device_name.is_some(), "device_name LIKE ?"),
            (params.device_type.is_some(), "device_type LIKE ?"),
            (params.channel_id.is_some(), "channel_id = ?"),
            (params.status.is_some(), "status = ?"),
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
                sqlx::AssertSqlSafe(format!("SELECT COUNT(*) FROM device{filter}")),
                Self::arguments(
                    params.device_name.as_deref(),
                    params.device_type.as_deref(),
                    params.channel_id,
                    params.status,
                    receiving.budget(),
                )?,
            )
            .fetch_one(&mut *connection)
            .await
            .map_err(database)?
            .try_get(0)
            .map_err(database)?
        };
        let total =
            u64::try_from(total).map_err(|_| DbErr::Type("negative device count".into()))?;
        let order = Self::order(&params.sort, false);
        let mut arguments = Self::arguments(
            params.device_name.as_deref(),
            params.device_type.as_deref(),
            params.channel_id,
            params.status,
            receiving.budget(),
        )?;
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
            format!("SELECT {COLUMNS} FROM device{filter} ORDER BY {order} LIMIT ? OFFSET ?"),
            arguments,
            &mut rows,
        )
        .await?;
        Ok(Self {
            rows,
            pagination: Some(PageBounds {
                total,
                pages: ((total as f64) / (page_size as f64)).ceil() as u32,
                page,
                page_size,
            }),
        })
    }
    /// Read the complete channel set in the original name/id default order.
    pub async fn by_channel(
        db: DatabaseConnection,
        channel_id: i32,
        sort: SortParams,
        receiving: &Shared<DataLease>,
    ) -> Result<Self, ReadError> {
        Self::sqlite(&db)?;
        let mut rows = Buffer::default();
        let sql = format!(
            "SELECT {COLUMNS} FROM device WHERE channel_id = ? ORDER BY {}",
            Self::order(&sort, true)
        );
        Self::read_rows(
            &db,
            receiving.budget(),
            sql,
            Self::arguments(None, None, Some(channel_id), None, receiving.budget())?,
            &mut rows,
        )
        .await?;
        Ok(Self {
            rows,
            pagination: None,
        })
    }
    /// Capture one row; an absent id remains distinct from persisted decode errors.
    pub async fn detail(
        db: DatabaseConnection,
        id: i32,
        receiving: &Shared<DataLease>,
    ) -> Result<Option<Self>, ReadError> {
        Self::sqlite(&db)?;
        let arguments = Self::arguments(None, None, Some(id), None, receiving.budget())?;
        let mut rows = Buffer::default();
        Self::read_rows(
            &db,
            receiving.budget(),
            format!("SELECT {COLUMNS} FROM device WHERE id = ? LIMIT 1"),
            arguments,
            &mut rows,
        )
        .await?;
        Ok((!rows.is_empty()).then_some(Self {
            rows,
            pagination: None,
        }))
    }
    /// Borrow each row until the native snapshot retires.
    pub fn rows(&self) -> impl ExactSizeIterator<Item = DeviceRow<'_>> {
        self.rows.iter().map(DeviceRow)
    }
    /// Page metadata is present only on page snapshots.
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
                ctx: "device receiving snapshot",
            }
            .into())
        }
    }
    fn order(sort: &SortParams, by_channel: bool) -> &'static str {
        match (
            sort.sort_by.as_deref(),
            sort.sort_order == Some(SortOrder::Desc),
        ) {
            (Some("deviceName"), false) => "device_name ASC, id ASC",
            (Some("deviceName"), true) => "device_name DESC, id ASC",
            (Some("id"), false) => "id ASC",
            (Some("id"), true) => "id DESC",
            _ if by_channel => "device_name ASC, id ASC",
            _ => "id ASC",
        }
    }
    fn arguments(
        name: Option<&str>,
        kind: Option<&str>,
        channel_id: Option<i32>,
        status: Option<i32>,
        original: &ByteBudget,
    ) -> Result<SqliteArguments, ReadError> {
        let owner = Shared::try_new(original, || {
            DataLease::from(ByteLease::new(original.clone()))
        })
        .map_err(|_| ReadError::Capacity)?;
        let mut arguments = SqliteArguments::default();
        arguments
            .retain_data(&owner)
            .map_err(|_| ReadError::Capacity)?;
        arguments.reserve(6, 0);
        for text in [name, kind].into_iter().flatten() {
            let size = text.len().checked_add(2).ok_or(ReadError::Capacity)?;
            owner.grow(size).map_err(|_| ReadError::Capacity)?;
            let mut value = String::new();
            value
                .try_reserve_exact(size)
                .map_err(|_| ReadError::Capacity)?;
            if value.capacity() != size {
                return Err(ReadError::Capacity);
            }
            value.push('%');
            value.push_str(text);
            value.push('%');
            arguments
                .add(value)
                .map_err(sqlx::Error::Encode)
                .map_err(database)?;
        }
        for id in [channel_id, status].into_iter().flatten() {
            owner
                .grow(std::mem::size_of::<i32>())
                .map_err(|_| ReadError::Capacity)?;
            arguments
                .add(id)
                .map_err(sqlx::Error::Encode)
                .map_err(database)?;
        }
        Ok(arguments)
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
                "device snapshot did not produce exactly one completion".into(),
            )));
        }
        Ok(())
    }
}
