//! Complete subscription projections retain native rows, query text, and argument receipts.

use crate::persistence::app_sub::Ids;
use futures_util::StreamExt;
use ng_gateway_domain::{
    domain::app_sub::{AppSubInfo, AppSubPageQuery},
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
        Arguments, Either, Executor, Row, Sqlite, Type, ValueRef,
    },
    ConnAcquireErr, DatabaseConnection, DatabaseConnectionType, DbErr, QueryResult, RuntimeErr,
    TryGetError, TryGetable,
};
use std::mem::size_of;

/// The complete original AppSubInfo projection in declaration order.
const SELECT: &str = "SELECT id,app_id,all_devices,device_ids,priority FROM app_sub";
/// The count query remains independent from the subsequent row selection.
const COUNT: &str = "SELECT COUNT(*) FROM app_sub";

/// Keep SQLx query errors in the original storage category.
fn database(error: sqlx::Error) -> ReadError {
    StorageError::database(DbErr::Query(RuntimeErr::SqlxError(error.into()))).into()
}

/// Preserve acquisition failures without changing the pool error category.
fn acquire(error: sqlx::Error) -> ReadError {
    let error = match error {
        sqlx::Error::PoolTimedOut => DbErr::ConnectionAcquire(ConnAcquireErr::Timeout),
        sqlx::Error::PoolClosed => DbErr::ConnectionAcquire(ConnAcquireErr::ConnectionClosed),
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
    if !<Option<sqlx::types::Json<Ids>> as Type<Sqlite>>::compatible(&raw.type_info()) {
        return Err(database(sqlx::Error::ColumnDecode {
            index: format!("{:?}", "device_ids"),
            source: sqlx::error::mismatched_types::<Sqlite, Option<sqlx::types::Json<Ids>>>(
                &raw.type_info(),
            ),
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
    /// Count then read rows without a transaction, preserving all original filters.
    pub(super) async fn page(
        db: &DatabaseConnection,
        params: AppSubPageQuery,
        receiving: &Shared<DataLease>,
    ) -> Result<Self, ReadError> {
        let window = params.window;
        let page_size = window.page_size();
        Self::sqlite(db)?;
        let original = receiving.budget();
        let total = {
            let sql = AppSubSql::page(original, &params, true)?;
            let arguments = Self::arguments(params.app_id, None, original)?;
            let rows = Self::read_rows(db, original, sql, arguments).await?;
            if rows.len() != 1 {
                return Err(database(sqlx::Error::Protocol(
                    "subscription count snapshot is not singular".into(),
                )));
            }
            let row = rows.first().ok_or_else(|| {
                database(sqlx::Error::Protocol(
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
        let rows = Self::read_rows(db, original, sql, arguments).await?;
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
                .map_err(sqlx::Error::Encode)
                .map_err(database)?;
        }
        if let Some((page_size, offset)) = paging {
            owner
                .grow(2 * size_of::<i64>())
                .map_err(|_| ReadError::Capacity)?;
            arguments
                .add(page_size)
                .map_err(sqlx::Error::Encode)
                .map_err(database)?;
            arguments
                .add(offset)
                .map_err(sqlx::Error::Encode)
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
        let mut connection = db
            .get_sqlite_connection_pool()
            .acquire()
            .await
            .map_err(acquire)?;
        let mut rows = Buffer::default();
        let mut first_error = None;
        let mut completions = 0usize;
        {
            // The stream borrows owned SQL, so it retires before that String and
            // its local credit. Native argument copies carry their independent
            // original-domain owner even if the accepted task is truly aborted.
            // SQLite private statement-cache metadata remains its existing boundary.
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
                "subscription snapshot did not produce exactly one completion".into(),
            )));
        }
        Ok(rows)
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
                        AppSubJsonError::Decode(error) => database(sqlx::Error::ColumnDecode {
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
