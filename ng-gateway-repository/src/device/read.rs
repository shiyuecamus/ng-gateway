//! DeviceInfo snapshots; native rows and owned SQL parameters stay in Repository.
use crate::persistence::{integer_enum::Status as StoredStatus, read_snapshot::ReadSnapshot};
use ng_gateway_domain::{
    domain::{
        common::{SortOrder, SortParams},
        device::DevicePageQuery,
    },
    enums::common::Status,
    error::storage::StorageError,
    ports::topology::{
        DeviceFields, DeviceRows, TopologyJsonDecoder, TopologyJsonError, TopologyPageBounds,
        TopologyReadError,
    },
};
use ng_gateway_models::query::PageWindowError;
use ng_gateway_runtime::{
    admission::{ByteBudget, ByteLease, DataLease},
    allocation::{Buffer, Shared},
};
use sea_orm::{
    sqlx::{
        self,
        sqlite::{SqliteArguments, SqliteRow},
        Arguments, Row, Sqlite, Type, ValueRef,
    },
    ConnAcquireErr, DatabaseConnection, DatabaseConnectionType, DbErr, QueryResult, RuntimeErr,
    TryGetError, TryGetable,
};
use serde_json::{Error as JsonError, Value};
use sqlx::{error as sqlx_error, types::Json, Error as SqlxError};
use std::mem;

const COLUMNS: &str = "id,channel_id,device_name,device_type,status,driver_config";

/// Preserve storage errors separately from receiving admission and invalid pagination.
#[derive(Debug, thiserror::Error)]
pub(crate) enum ReadError {
    /// Original database or storage error.
    #[error(transparent)]
    Storage(#[from] StorageError),
    /// Original receiving domain refused actual backing.
    #[error("device receiving capacity exhausted")]
    Capacity,
    /// The observed count cannot be represented by the page metadata.
    #[error(transparent)]
    PageCount(#[from] PageWindowError),
}
impl From<DbErr> for ReadError {
    fn from(error: DbErr) -> Self {
        Self::Storage(StorageError::database(error))
    }
}
fn database(error: SqlxError) -> ReadError {
    DbErr::Query(RuntimeErr::SqlxError(error.into())).into()
}
fn acquire(error: SqlxError) -> ReadError {
    match error {
        SqlxError::PoolTimedOut => DbErr::ConnectionAcquire(ConnAcquireErr::Timeout),
        SqlxError::PoolClosed => DbErr::ConnectionAcquire(ConnAcquireErr::ConnectionClosed),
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
        return Err(database(SqlxError::ColumnDecode {
            index: format!("{column:?}"),
            source: sqlx_error::mismatched_types::<Sqlite, Option<String>>(&raw.type_info()),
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
struct DevicePrefix<'a> {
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
impl<'a> DevicePrefix<'a> {
    /// Resolve original required-field NULL errors in declaration order after JSON.
    fn finish(self, driver_config: Option<Value>) -> Result<DeviceFields<'a>, ReadError> {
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
struct DeviceRow<'a>(&'a QueryResult);
impl<'a> DeviceRow<'a> {
    /// Decode fixed/text fields in the original macro's order, deferring required NULL.
    fn prefix(&self) -> Result<DevicePrefix<'a>, ReadError> {
        Ok(DevicePrefix {
            id: deferred(self.0, "id")?,
            channel_id: deferred(self.0, "channel_id")?,
            device_name: text(self.0, "device_name")?,
            device_type: text(self.0, "device_type")?,
            status: deferred::<StoredStatus>(self.0, "status")?.map(Into::into),
        })
    }
    /// Borrow original optional JSON bytes after the native SQL type check.
    fn driver_json(&self) -> Result<Option<&[u8]>, ReadError> {
        let row = native(self.0)?;
        let raw = row.try_get_raw("driver_config").map_err(database)?;
        if raw.is_null() {
            return Ok(None);
        }
        if !<Json<Value> as Type<Sqlite>>::compatible(&raw.type_info()) {
            return Err(database(SqlxError::ColumnDecode {
                index: format!("{:?}", "driver_config"),
                source: sqlx_error::mismatched_types::<Sqlite, Option<Value>>(&raw.type_info()),
            }));
        }
        row.try_get_unchecked("driver_config")
            .map(Some)
            .map_err(database)
    }
    /// Retain native full-slice serde diagnostics at the original SQL column.
    fn json_error(error: JsonError) -> StorageError {
        StorageError::database(DbErr::Query(RuntimeErr::SqlxError(
            SqlxError::ColumnDecode {
                index: format!("{:?}", "driver_config"),
                source: Box::new(error),
            }
            .into(),
        )))
    }
}
/// Selected rows retain actual SQLite data and independently admitted reference storage.
pub(crate) struct DeviceSnapshot {
    rows: Buffer<QueryResult>,
    pagination: Option<TopologyPageBounds>,
}
impl DeviceSnapshot {
    /// Count then fetch a page, preserving the four filters and original ordering.
    pub(crate) async fn page(
        db: DatabaseConnection,
        params: DevicePageQuery,
        receiving: &Shared<DataLease>,
    ) -> Result<Self, ReadError> {
        let window = params.window;
        let page_size = window.page_size();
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
        let connection = db
            .get_sqlite_connection_pool()
            .acquire()
            .await
            .map_err(acquire)?;
        let (total, rows) = ReadSnapshot::page(connection, database, async |snapshot| {
            let total: i64 = {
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
                .fetch_one(&mut *snapshot.connection)
                .await
                .map_err(database)?
                .try_get(0)
                .map_err(database)?
            };
            let total =
                u64::try_from(total).map_err(|_| DbErr::Type("negative device count".into()))?;
            let order = Self::order(&params.sort, "device_name", "id ASC");
            let mut arguments = Self::arguments(
                params.device_name.as_deref(),
                params.device_type.as_deref(),
                params.channel_id,
                params.status,
                receiving.budget(),
            )?;
            arguments
                .add(i64::from(page_size))
                .map_err(SqlxError::Encode)
                .map_err(database)?;
            arguments
                .add(window.offset())
                .map_err(SqlxError::Encode)
                .map_err(database)?;
            let rows = Self::select_rows(
                snapshot,
                receiving.budget(),
                format!("SELECT {COLUMNS} FROM device{filter} ORDER BY {order} LIMIT ? OFFSET ?"),
                arguments,
            )
            .await?;
            Ok((total, rows))
        })
        .await?;
        Ok(Self {
            rows,
            pagination: Some(TopologyPageBounds {
                total,
                pages: window.page_count(total)?,
                page: window.page(),
                page_size,
            }),
        })
    }
    /// Read the complete channel set in the original name/id default order.
    pub(crate) async fn by_channel(
        db: DatabaseConnection,
        channel_id: i32,
        sort: SortParams,
        receiving: &Shared<DataLease>,
    ) -> Result<Self, ReadError> {
        Self::sqlite(&db)?;
        let mut rows = Buffer::default();
        let sql = format!(
            "SELECT {COLUMNS} FROM device WHERE channel_id = ? ORDER BY {}",
            Self::order(&sort, "device_name", "device_name ASC, id ASC")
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
    pub(crate) async fn detail(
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
    fn order(sort: &SortParams, name_field: &str, default: &'static str) -> &'static str {
        match (
            sort.sort_by.as_deref(),
            sort.sort_order == Some(SortOrder::Desc),
        ) {
            (Some(field), false) if field == name_field => "device_name ASC, id ASC",
            (Some(field), true) if field == name_field => "device_name DESC, id ASC",
            (Some("id"), false) => "id ASC",
            (Some("id"), true) => "id DESC",
            _ => default,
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
                .map_err(SqlxError::Encode)
                .map_err(database)?;
        }
        for id in [channel_id, status].into_iter().flatten() {
            owner
                .grow(mem::size_of::<i32>())
                .map_err(|_| ReadError::Capacity)?;
            arguments
                .add(id)
                .map_err(SqlxError::Encode)
                .map_err(database)?;
        }
        Ok(arguments)
    }

    async fn read_rows(
        db: &DatabaseConnection,
        original: &ByteBudget,
        sql: String,
        arguments: SqliteArguments,
        rows: &mut Buffer<QueryResult>,
    ) -> Result<(), ReadError> {
        let connection = db
            .get_sqlite_connection_pool()
            .acquire()
            .await
            .map_err(acquire)?;
        *rows = ReadSnapshot::statement(connection, database, async |snapshot| {
            Self::select_rows(snapshot, original, sql, arguments).await
        })
        .await?;
        Ok(())
    }

    async fn select_rows(
        snapshot: &mut ReadSnapshot<'_>,
        original: &ByteBudget,
        sql: String,
        arguments: SqliteArguments,
    ) -> Result<Buffer<QueryResult>, ReadError> {
        snapshot
            .rows(
                original,
                sqlx::AssertSqlSafe(sql),
                arguments,
                || ReadError::Capacity,
                database,
                "device snapshot did not produce exactly one completion",
            )
            .await
    }
}

impl DeviceRows for DeviceSnapshot {
    fn pagination(&self) -> Option<TopologyPageBounds> {
        self.pagination
    }

    fn fields_at(
        &self,
        index: usize,
        decode: &mut TopologyJsonDecoder<'_>,
    ) -> Option<Result<DeviceFields<'_>, TopologyReadError>> {
        let row = DeviceRow(self.rows.get(index)?);
        Some((|| {
            let prefix = row.prefix()?;
            let config =
                row.driver_json()?
                    .map(decode)
                    .transpose()
                    .map_err(|error| match error {
                        TopologyJsonError::Capacity => TopologyReadError::Capacity,
                        TopologyJsonError::Decode(error) => DeviceRow::json_error(error).into(),
                    })?;
            Ok(prefix.finish(config)?)
        })())
    }
}

impl From<ReadError> for TopologyReadError {
    fn from(error: ReadError) -> Self {
        match error {
            ReadError::Storage(error) => Self::Storage(error),
            ReadError::Capacity => Self::Capacity,
            ReadError::PageCount(error) => Self::PageCount(error),
        }
    }
}
