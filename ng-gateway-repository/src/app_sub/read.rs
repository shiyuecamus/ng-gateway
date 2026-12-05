//! Complete subscription projections retain native rows, query text, and argument receipts.

use crate::persistence::{app_sub::Ids, read_snapshot::ReadSnapshot};
use ng_gateway_domain::{
    domain::app_sub::{AppSubInfo, AppSubPageQuery, DeviceDirectoryQuery},
    error::storage::StorageError,
    ports::app_sub::{
        AppSubIdsDecoder, AppSubJsonError, AppSubPageBounds, AppSubReadError as ReadError,
        AppSubRows,
    },
};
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
use sqlx::{error as sqlx_error, types::Json, Error as SqlxError};
use std::mem::size_of;

/// The complete original AppSubInfo projection in declaration order.
const SELECT: &str = "SELECT id,app_id,all_devices,device_ids,priority FROM app_sub";
/// The count uses the same filter and snapshot as the selected rows.
const COUNT: &str = "SELECT COUNT(*) FROM app_sub";

/// Keep SQLx query errors in the original storage category.
fn database(error: SqlxError) -> ReadError {
    StorageError::database(DbErr::Query(RuntimeErr::SqlxError(error.into()))).into()
}

/// Preserve acquisition failures without changing the pool error category.
fn acquire(error: SqlxError) -> ReadError {
    let error = match error {
        SqlxError::PoolTimedOut => DbErr::ConnectionAcquire(ConnAcquireErr::Timeout),
        SqlxError::PoolClosed => DbErr::ConnectionAcquire(ConnAcquireErr::ConnectionClosed),
        other => DbErr::Conn(RuntimeErr::SqlxError(other.into())),
    };
    StorageError::database(error).into()
}

/// Reject unsupported row backends before borrowing selected SQLite data.
fn native(row: &QueryResult) -> Result<&SqliteRow, ReadError> {
    row.try_as_sqlite_row().ok_or_else(|| {
        StorageError::database(DbErr::BackendNotSupported {
            db: "non-SQLite",
            ctx: "subscription receiving snapshot",
        })
        .into()
    })
}

/// Preserve immediate DbErr while deferring a required field's NULL.
fn deferred<T: TryGetable>(row: &QueryResult, column: &str) -> Result<Option<T>, ReadError> {
    match row.try_get_nullable("", column) {
        Ok(value) => Ok(Some(value)),
        Err(TryGetError::Null(_)) => Ok(None),
        Err(TryGetError::DbErr(error)) => Err(StorageError::database(error).into()),
    }
}

/// Resolve a required NULL only after all original decoding attempts complete.
fn required<T>(value: Option<T>, column: &str) -> Result<T, ReadError> {
    value.ok_or_else(|| {
        StorageError::database(DbErr::from(TryGetError::Null(format!("{column:?}")))).into()
    })
}

/// Borrow fourth-field JSON using the exact original typed native SQL check.
fn ids_json(row: &QueryResult) -> Result<Option<&[u8]>, ReadError> {
    let row = native(row)?;
    let raw = row.try_get_raw("device_ids").map_err(database)?;
    if raw.is_null() {
        return Ok(None);
    }
    if !<Option<Json<Ids>> as Type<Sqlite>>::compatible(&raw.type_info()) {
        return Err(database(SqlxError::ColumnDecode {
            index: format!("{:?}", "device_ids"),
            source: sqlx_error::mismatched_types::<Sqlite, Option<Json<Ids>>>(&raw.type_info()),
        }));
    }
    row.try_get_unchecked("device_ids")
        .map(Some)
        .map_err(database)
}

/// One owned SQL String is destroyed before its exact local backing receipt.
struct AppSubSql {
    /// Application-owned SQL storage borrowed by the active fetch stream.
    text: String,
    /// Declared after text so its actual backing retires before admission.
    _credit: ByteLease,
}

impl AppSubSql {
    /// Reserve actual query backing before allocating or appending any SQL text.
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

    /// Build a fixed selection in one admitted String.
    fn selected(original: &ByteBudget, suffix: &str) -> Result<Self, ReadError> {
        let bytes = SELECT
            .len()
            .checked_add(suffix.len())
            .ok_or(ReadError::Capacity)?;
        let mut sql = Self::new(original, bytes)?;
        sql.text.push_str(SELECT);
        sql.text.push_str(suffix);
        Ok(sql)
    }

    /// Build the one optional exact filter without an intermediate SQL String.
    fn page(
        original: &ByteBudget,
        params: &AppSubPageQuery,
        count: bool,
    ) -> Result<Self, ReadError> {
        let prefix = if count { COUNT } else { SELECT };
        let filter = if params.app_id.is_some() {
            " WHERE app_id = ?"
        } else {
            ""
        };
        let suffix = if count {
            ""
        } else {
            " ORDER BY id ASC LIMIT ? OFFSET ?"
        };
        let bytes = prefix
            .len()
            .checked_add(filter.len())
            .and_then(|bytes| bytes.checked_add(suffix.len()))
            .ok_or(ReadError::Capacity)?;
        let mut sql = Self::new(original, bytes)?;
        sql.text.push_str(prefix);
        sql.text.push_str(filter);
        sql.text.push_str(suffix);
        Ok(sql)
    }
}

/// Complete native rows and admitted reference storage for the two Info reads.
pub(super) struct AppSubSnapshot {
    /// Complete native rows and their admitted reference backing.
    rows: Buffer<QueryResult>,
    /// Fixed page metadata, present only for the page query.
    pagination: Option<AppSubPageBounds>,
}

impl AppSubSnapshot {
    /// Capture the count and filtered rows in one read transaction.
    pub(super) async fn page(
        db: &DatabaseConnection,
        params: AppSubPageQuery,
        receiving: &Shared<DataLease>,
    ) -> Result<Self, ReadError> {
        let window = params.window;
        let page_size = window.page_size();
        Self::sqlite(db)?;
        let original = receiving.budget();
        let connection = db
            .get_sqlite_connection_pool()
            .acquire()
            .await
            .map_err(acquire)?;
        let (total, rows) = ReadSnapshot::page(connection, database, async |snapshot| {
            let total = {
                let sql = AppSubSql::page(original, &params, true)?;
                let arguments = Self::arguments(params.app_id, None, original)?;
                let rows = Self::select_rows(snapshot, original, sql, arguments).await?;
                if rows.len() != 1 {
                    return Err(database(SqlxError::Protocol(
                        "subscription count snapshot is not singular".into(),
                    )));
                }
                let row = rows.first().ok_or_else(|| {
                    database(SqlxError::Protocol(
                        "subscription count snapshot lost its row".into(),
                    ))
                })?;
                let count: i64 = row.try_get_by_index(0).map_err(StorageError::database)?;
                u64::try_from(count).map_err(|_| {
                    StorageError::database(DbErr::Type("negative subscription count".into()))
                })?
            };
            let sql = AppSubSql::page(original, &params, false)?;
            let arguments = Self::arguments(
                params.app_id,
                Some((i64::from(page_size), window.offset())),
                original,
            )?;
            let rows = Self::select_rows(snapshot, original, sql, arguments).await?;
            Ok((total, rows))
        })
        .await?;
        Ok(Self {
            rows,
            pagination: Some(AppSubPageBounds {
                total,
                pages: window.page_count(total)?,
                page: window.page(),
                page_size,
            }),
        })
    }

    /// Preserve the complete original list in id ASC order.
    pub(super) async fn list(
        db: &DatabaseConnection,
        receiving: &Shared<DataLease>,
    ) -> Result<Self, ReadError> {
        Self::sqlite(db)?;
        let original = receiving.budget();
        let sql = AppSubSql::selected(original, " ORDER BY id ASC")?;
        let owner = Self::argument_owner(original)?;
        let mut arguments = SqliteArguments::default();
        arguments
            .retain_data(&owner)
            .map_err(|_| ReadError::Capacity)?;
        let rows = Self::read_rows(db, original, sql, arguments).await?;
        Ok(Self {
            rows,
            pagination: None,
        })
    }

    /// Create a native argument receipt in the actual original receiving domain.
    fn argument_owner(original: &ByteBudget) -> Result<Shared<DataLease>, ReadError> {
        Shared::try_new(original, || {
            DataLease::from(ByteLease::new(original.clone()))
        })
        .map_err(|_| ReadError::Capacity)
    }

    /// Admit every copied native parameter before its first bind.
    fn arguments(
        app_id: Option<i32>,
        paging: Option<(i64, i64)>,
        original: &ByteBudget,
    ) -> Result<SqliteArguments, ReadError> {
        let owner = Self::argument_owner(original)?;
        let mut arguments = SqliteArguments::default();
        arguments
            .retain_data(&owner)
            .map_err(|_| ReadError::Capacity)?;
        arguments.reserve(3, 0);
        if let Some(app_id) = app_id {
            owner
                .grow(size_of::<i32>())
                .map_err(|_| ReadError::Capacity)?;
            arguments
                .add(app_id)
                .map_err(SqlxError::Encode)
                .map_err(database)?;
        }
        if let Some((page_size, offset)) = paging {
            owner
                .grow(2 * size_of::<i64>())
                .map_err(|_| ReadError::Capacity)?;
            arguments
                .add(page_size)
                .map_err(SqlxError::Encode)
                .map_err(database)?;
            arguments
                .add(offset)
                .map_err(SqlxError::Encode)
                .map_err(database)?;
        }
        Ok(arguments)
    }

    /// Guard the public SQLite getter rather than panicking for unsupported backends.
    fn sqlite(db: &DatabaseConnection) -> Result<(), ReadError> {
        if matches!(
            &db.inner,
            DatabaseConnectionType::SqlxSqlitePoolConnection(_)
        ) {
            Ok(())
        } else {
            Err(StorageError::database(DbErr::BackendNotSupported {
                db: "non-SQLite",
                ctx: "subscription receiving snapshot",
            })
            .into())
        }
    }

    /// Drain every result and completion before exposing native rows for field decoding.
    async fn read_rows(
        db: &DatabaseConnection,
        original: &ByteBudget,
        sql: AppSubSql,
        arguments: SqliteArguments,
    ) -> Result<Buffer<QueryResult>, ReadError> {
        let connection = db
            .get_sqlite_connection_pool()
            .acquire()
            .await
            .map_err(acquire)?;
        ReadSnapshot::statement(connection, database, async |snapshot| {
            Self::select_rows(snapshot, original, sql, arguments).await
        })
        .await
    }

    async fn select_rows(
        snapshot: &mut ReadSnapshot<'_>,
        original: &ByteBudget,
        sql: AppSubSql,
        arguments: SqliteArguments,
    ) -> Result<Buffer<QueryResult>, ReadError> {
        snapshot
            .rows(
                original,
                sqlx::AssertSqlSafe(sql.text.as_str()),
                arguments,
                || ReadError::Capacity,
                database,
                "subscription snapshot did not produce exactly one completion",
            )
            .await
    }
}

impl AppSubRows for AppSubSnapshot {
    fn pagination(&self) -> Option<AppSubPageBounds> {
        self.pagination
    }

    fn fields_at(
        &self,
        index: usize,
        decode_ids: &mut AppSubIdsDecoder<'_>,
    ) -> Option<Result<AppSubInfo, ReadError>> {
        let row = self.rows.get(index)?;
        Some((|| {
            // Attempt the native prefix immediately, but defer required NULLs.
            let id = deferred(row, "id")?;
            let app_id = deferred(row, "app_id")?;
            let all_devices = deferred(row, "all_devices")?;
            let device_ids = ids_json(row)?
                .map(|bytes| {
                    decode_ids(bytes).map_err(|error| match error {
                        AppSubJsonError::Capacity => ReadError::Capacity,
                        AppSubJsonError::Decode(error) => database(SqlxError::ColumnDecode {
                            index: format!("{:?}", "device_ids"),
                            source: Box::new(error),
                        }),
                    })
                })
                .transpose()?;
            let priority = deferred(row, "priority")?;
            Ok(AppSubInfo {
                id: required(id, "id")?,
                app_id: required(app_id, "app_id")?,
                all_devices: required(all_devices, "all_devices")?,
                device_ids,
                priority: required(priority, "priority")?,
            })
        })())
    }
}

/// Append fixed-width arguments in SELECT/WHERE/LIMIT order, retaining their real source budget.
fn directory_arguments(
    original: &ByteBudget,
    query: DeviceDirectoryQuery,
    last_id: Option<i32>,
) -> Result<SqliteArguments, ReadError> {
    let owner = AppSubSnapshot::argument_owner(original)?;
    let mut args = SqliteArguments::default();
    args.retain_data(&owner).map_err(|_| ReadError::Capacity)?;
    let count = 2 + usize::from(query.channel_id.is_some()) + usize::from(last_id.is_some());
    owner
        .grow(count * size_of::<i64>())
        .map_err(|_| ReadError::Capacity)?;
    args.reserve(count, 0);
    let mut bind = |value: i64| args.add(value).map_err(SqlxError::Encode).map_err(database);
    if let Some(last_id) = last_id {
        bind(i64::from(last_id))?;
    }
    if let Some(channel) = query.channel_id {
        bind(i64::from(channel))?;
    }
    bind(query.after_id.map_or(i64::MIN, i64::from))?;
    bind(i64::from(query.page_size()) + i64::from(last_id.is_some()))?;
    Ok(args)
}

/// Reserve the selected native name bytes before SQLite materializes them. Both statements use
/// the same read snapshot. An extra ID determines continuation without loading that row's name.
pub(super) async fn device_directory(
    db: &DatabaseConnection,
    query: DeviceDirectoryQuery,
    receiving: &DataLease,
    visit: &mut dyn for<'row> FnMut(i32, &'row str) -> Result<(), ReadError>,
) -> Result<Option<i32>, ReadError> {
    AppSubSnapshot::sqlite(db)?;
    let original = receiving.budget();
    let (sizes, names) = if query.channel_id.is_some() {
        ("SELECT MAX(id),COALESCE(SUM(bytes),0) FROM (SELECT id,octet_length(device_name) AS bytes FROM device INDEXED BY idx_device_channel_id WHERE channel_id=? AND id>? ORDER BY id LIMIT ?)",
         "SELECT id,CASE WHEN id<=? THEN device_name END FROM device INDEXED BY idx_device_channel_id WHERE channel_id=? AND id>? ORDER BY id LIMIT ?")
    } else {
        ("SELECT MAX(id),COALESCE(SUM(bytes),0) FROM (SELECT id,octet_length(name) AS bytes FROM channel WHERE id>? ORDER BY id LIMIT ?)",
         "SELECT id,CASE WHEN id<=? THEN name END FROM channel WHERE id>? ORDER BY id LIMIT ?")
    };
    let connection = db
        .get_sqlite_connection_pool()
        .acquire()
        .await
        .map_err(acquire)?;
    let selected = ReadSnapshot::page(connection, database, async |snapshot| {
        let metadata =
            sqlx::query_with::<Sqlite, _>(sizes, directory_arguments(original, query, None)?)
                .fetch_one(&mut *snapshot.connection)
                .await
                .map_err(database)?;
        let Some(last_id) = metadata.try_get::<Option<i32>, _>(0).map_err(database)? else {
            return Ok(None);
        };
        let name_bytes = usize::try_from(metadata.try_get::<i64, _>(1).map_err(database)?)
            .map_err(|_| ReadError::Capacity)?;
        let names_credit = original.reserve(name_bytes).ok_or(ReadError::Capacity)?;
        let rows = snapshot
            .rows(
                original,
                names,
                directory_arguments(original, query, Some(last_id))?,
                || ReadError::Capacity,
                database,
                "device directory selection did not complete once",
            )
            .await?;
        Ok(Some((rows, names_credit, last_id)))
    })
    .await?;
    let Some((rows, _names_credit, last_id)) = selected else {
        return Ok(None);
    };
    let size = query.page_size() as usize;
    for row in rows.iter().take(size) {
        let row = native(row)?;
        visit(
            row.try_get(0).map_err(database)?,
            row.try_get(1).map_err(database)?,
        )?;
    }
    Ok((rows.len() > size).then_some(last_id))
}
