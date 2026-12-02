//! Complete app projections retain native rows, query text, and argument receipts.

use crate::{
    native_text::{self, TextError},
    persistence::{
        configuration_state::ConfigurationState as StoredConfigurationState,
        integer_enum::Status as StoredStatus,
    },
};
use futures_util::StreamExt;
use ng_gateway_domain::{
    domain::{app::AppPageQuery, configuration::ConfigurationState},
    error::storage::StorageError,
    ports::app_read::{AppHead, AppJson, AppReadError, AppRowView, AppRows, AppTail, PageBounds},
};
use ng_gateway_runtime::{
    admission::{ByteBudget, ByteLease, DataLease},
    allocation::{Buffer, Shared},
};
use sea_orm::{
    sqlx::{self, sqlite::SqliteArguments, Arguments, Either, Executor, Sqlite},
    ConnAcquireErr, DatabaseConnection, DatabaseConnectionType, DbErr, QueryResult, RuntimeErr,
    TryGetError,
};
use std::{mem::size_of, ops::ControlFlow};

/// The original joined AppInfo projection and its explicit column aliases.
const SELECT: &str = "SELECT app.id AS id,app.name AS name,app.plugin_id AS plugin_id,plugin.plugin_type AS plugin_type,app.description AS description,app.config AS config,app.retry_policy AS retry_policy,app.queue_policy AS queue_policy,app.status AS status,app.created_at AS created_at,app.updated_at AS updated_at,CAST(app.desired_revision AS TEXT) AS desired_revision,CAST(app.applied_revision AS TEXT) AS applied_revision,app.configuration_state AS configuration_state,app.activation_error AS activation_error,app.configuration_updated_at AS configuration_updated_at FROM app LEFT JOIN plugin ON app.plugin_id = plugin.id";
/// The count query remains independent from the subsequent row selection.
const COUNT: &str = "SELECT COUNT(*) FROM app";

impl From<TextError> for AppReadError {
    fn from(error: TextError) -> Self {
        match error {
            TextError::Database(error) => Self::Storage(StorageError::database(error)),
            TextError::Capacity => Self::Capacity,
        }
    }
}

/// Keep SQLx query errors in the original storage category.
fn database(error: sqlx::Error) -> AppReadError {
    AppReadError::Storage(StorageError::database(DbErr::Query(RuntimeErr::SqlxError(
        error.into(),
    ))))
}

/// Preserve acquisition failures without changing the pool error category.
fn acquire(error: sqlx::Error) -> AppReadError {
    let error = match error {
        sqlx::Error::PoolTimedOut => DbErr::ConnectionAcquire(ConnAcquireErr::Timeout),
        sqlx::Error::PoolClosed => DbErr::ConnectionAcquire(ConnAcquireErr::ConnectionClosed),
        other => DbErr::Conn(RuntimeErr::SqlxError(other.into())),
    };
    AppReadError::Storage(StorageError::database(error))
}

/// Resolve SQL NULL immediately, matching hand-written QueryResult::try_get.
fn required<T>(value: Option<T>, column: &str) -> Result<T, AppReadError> {
    value.ok_or_else(|| {
        AppReadError::Storage(StorageError::database(DbErr::from(TryGetError::Null(
            format!("{column:?}"),
        ))))
    })
}

/// Keep physical column names in the installed SQLite query adapter.
fn json_column(field: AppJson) -> &'static str {
    match field {
        AppJson::RetryPolicy => "retry_policy",
        AppJson::QueuePolicy => "queue_policy",
        AppJson::Config => "config",
    }
}

/// Borrow a selected row together with its original diagnostic receiving receipt.
struct AppRow<'a> {
    row: &'a QueryResult,
    receiving: &'a Shared<DataLease>,
}
impl AppRowView for AppRow<'_> {
    fn json(&self, field: AppJson) -> Result<&[u8], AppReadError> {
        let column = json_column(field);
        required(native_text::json(self.row, column)?, column)
    }

    fn json_error(&self, field: AppJson, error: serde_json::Error) -> StorageError {
        native_text::json_error(json_column(field), error)
    }

    /// Preserve the original Value-to-policy DbErr::Json category.
    fn policy_error(&self, error: serde_json::Error) -> StorageError {
        StorageError::database(DbErr::Json(error.to_string()))
    }

    /// Preserve the original policy validation DbErr::Type category.
    fn validation_error(&self, message: String) -> StorageError {
        StorageError::database(DbErr::Type(message))
    }

    /// Read id, plugin id, joined type, name and description with immediate failures.
    fn head(&self) -> Result<AppHead<'_>, AppReadError> {
        Ok(AppHead {
            id: self.row.try_get("", "id").map_err(StorageError::database)?,
            plugin_id: self
                .row
                .try_get("", "plugin_id")
                .map_err(StorageError::database)?,
            plugin_type: required(native_text::text(self.row, "plugin_type")?, "plugin_type")?,
            name: required(native_text::text(self.row, "name")?, "name")?,
            description: native_text::text(self.row, "description")?,
        })
    }
    /// Preserve each original post-config try_get, including immediate required dates.
    fn tail(&self) -> Result<AppTail<'_>, AppReadError> {
        Ok(AppTail {
            status: self
                .row
                .try_get::<StoredStatus>("", "status")
                .map_err(StorageError::database)?
                .into(),
            created_at: required(
                native_text::date(self.row, "created_at", self.receiving)?,
                "created_at",
            )?,
            updated_at: required(
                native_text::date(self.row, "updated_at", self.receiving)?,
                "updated_at",
            )?,
            desired_revision: required(
                native_text::text(self.row, "desired_revision")?,
                "desired_revision",
            )?,
            applied_revision: native_text::text(self.row, "applied_revision")?,
            configuration_state: self.configuration_state()?,
            activation_error: native_text::text(self.row, "activation_error")?,
            configuration_updated_at: required(
                native_text::date(self.row, "configuration_updated_at", self.receiving)?,
                "configuration_updated_at",
            )?,
        })
    }
}

impl AppRow<'_> {
    /// Admit native String plus input-bearing Type error before the original ActiveEnum decoder.
    fn configuration_state(&self) -> Result<ConfigurationState, AppReadError> {
        let Some(borrowed) = native_text::text(self.row, "configuration_state")? else {
            return self
                .row
                .try_get::<StoredConfigurationState>("", "configuration_state")
                .map(Into::into)
                .map_err(|error| AppReadError::Storage(StorageError::database(error)));
        };
        // sea-orm-macros2.0.4 active_enum.rs:470-473 creates Value=String;
        // :530-537 formats the rejected value with Display into DbErr::Type.
        let length = borrowed.len();
        let message = length
            .checked_add("unexpected value for ConfigurationState enum: ".len())
            .ok_or(AppReadError::Capacity)?;
        let peak = message
            .checked_mul(2)
            .map(|bytes| bytes.max(8))
            .and_then(|bytes| bytes.checked_add(message))
            .and_then(|bytes| bytes.checked_add(length))
            .ok_or(AppReadError::Capacity)?;
        let mut working = self
            .receiving
            .budget()
            .reserve(peak)
            .ok_or(AppReadError::Capacity)?;
        match self
            .row
            .try_get::<StoredConfigurationState>("", "configuration_state")
        {
            Ok(value) => Ok(value.into()),
            Err(error) => {
                self.receiving
                    .merge(&mut working)
                    .map_err(|_| AppReadError::Capacity)?;
                Err(AppReadError::Storage(StorageError::database(error)))
            }
        }
    }
}

/// One owned SQL String is destroyed before its exact local backing receipt.
struct AppSql {
    /// Application-owned SQL storage borrowed by the active fetch stream.
    text: String,
    /// Declared after text so its actual backing retires before admission.
    _credit: ByteLease,
}

impl AppSql {
    /// Reserve actual query backing before allocating or appending any SQL text.
    fn new(original: &ByteBudget, bytes: usize) -> Result<Self, AppReadError> {
        let credit = original.reserve(bytes).ok_or(AppReadError::Capacity)?;
        let mut text = String::new();
        text.try_reserve_exact(bytes)
            .map_err(|_| AppReadError::Capacity)?;
        if text.capacity() != bytes {
            return Err(AppReadError::Capacity);
        }
        Ok(Self {
            text,
            _credit: credit,
        })
    }

    /// Build a fixed selection in one admitted String.
    fn selected(original: &ByteBudget, suffix: &str) -> Result<Self, AppReadError> {
        let bytes = SELECT
            .len()
            .checked_add(suffix.len())
            .ok_or(AppReadError::Capacity)?;
        let mut sql = Self::new(original, bytes)?;
        sql.text.push_str(SELECT);
        sql.text.push_str(suffix);
        Ok(sql)
    }

    /// Count remains an App-only query; selected rows retain the original LEFT JOIN.
    fn page(
        original: &ByteBudget,
        params: &AppPageQuery,
        count: bool,
    ) -> Result<Self, AppReadError> {
        let prefix = if count { COUNT } else { SELECT };
        let filters = [
            (params.name.is_some(), "app.name LIKE ?"),
            (params.plugin_id.is_some(), "app.plugin_id = ?"),
            (params.status.is_some(), "app.status = ?"),
            (params.start_time.is_some(), "app.created_at >= ?"),
            (params.end_time.is_some(), "app.created_at <= ?"),
        ];
        let suffix = if count {
            ""
        } else {
            " ORDER BY app.id ASC LIMIT ? OFFSET ?"
        };
        let mut bytes = prefix.len();
        let mut first = true;
        for (present, clause) in filters {
            if present {
                bytes = bytes
                    .checked_add(if first {
                        " WHERE ".len()
                    } else {
                        " AND ".len()
                    })
                    .and_then(|bytes| bytes.checked_add(clause.len()))
                    .ok_or(AppReadError::Capacity)?;
                first = false;
            }
        }
        bytes = bytes
            .checked_add(suffix.len())
            .ok_or(AppReadError::Capacity)?;
        let mut sql = Self::new(original, bytes)?;
        sql.text.push_str(prefix);
        first = true;
        for (present, clause) in filters {
            if present {
                sql.text.push_str(if first { " WHERE " } else { " AND " });
                sql.text.push_str(clause);
                first = false;
            }
        }
        sql.text.push_str(suffix);
        Ok(sql)
    }
}

/// Complete native rows and admitted reference storage for the three Info reads.
pub(super) struct AppSnapshot {
    /// Complete native rows and their admitted reference backing.
    rows: Buffer<QueryResult>,
    /// Original receipt for input-bearing date diagnostics.
    receiving: Shared<DataLease>,
    /// Fixed page metadata, present only for the page query.
    pagination: Option<PageBounds>,
}

impl AppSnapshot {
    /// Count then read rows without a transaction, preserving all original filters.
    pub(super) async fn select_page(
        db: &DatabaseConnection,
        params: AppPageQuery,
        receiving: &Shared<DataLease>,
    ) -> Result<Self, AppReadError> {
        let window = params.window;
        let page_size = window.page_size();
        Self::sqlite(db)?;
        let original = receiving.budget();
        let total = {
            let sql = AppSql::page(original, &params, true)?;
            let arguments = Self::arguments(&params, None, original)?;
            let rows = Self::read_rows(db, original, sql, arguments).await?;
            if rows.len() != 1 {
                return Err(database(sqlx::Error::Protocol(
                    "app count snapshot is not singular".into(),
                )));
            }
            let row = rows.first().ok_or_else(|| {
                database(sqlx::Error::Protocol(
                    "app count snapshot lost its row".into(),
                ))
            })?;
            let count: i64 = row.try_get_by_index(0).map_err(StorageError::database)?;
            u64::try_from(count)
                .map_err(|_| StorageError::database(DbErr::Type("negative app count".into())))?
        };
        let sql = AppSql::page(original, &params, false)?;
        let arguments = Self::arguments(
            &params,
            Some((i64::from(page_size), window.offset())),
            original,
        )?;
        let rows = Self::read_rows(db, original, sql, arguments).await?;
        Ok(Self {
            rows,
            receiving: receiving.clone(),
            pagination: Some(PageBounds {
                total,
                pages: window.page_count(total)?,
                page: window.page(),
                page_size,
            }),
        })
    }

    /// Preserve the original complete list without adding an ORDER BY.
    pub(super) async fn select_list(
        db: &DatabaseConnection,
        receiving: &Shared<DataLease>,
    ) -> Result<Self, AppReadError> {
        Self::sqlite(db)?;
        let original = receiving.budget();
        let sql = AppSql::selected(original, "")?;
        let owner = Self::argument_owner(original)?;
        let mut arguments = SqliteArguments::default();
        arguments
            .retain_data(&owner)
            .map_err(|_| AppReadError::Capacity)?;
        let rows = Self::read_rows(db, original, sql, arguments).await?;
        Ok(Self {
            rows,
            receiving: receiving.clone(),
            pagination: None,
        })
    }

    /// Distinguish an absent id from a persisted field failure decoded by Web later.
    pub(super) async fn select_detail(
        db: &DatabaseConnection,
        id: i32,
        receiving: &Shared<DataLease>,
    ) -> Result<Option<Self>, AppReadError> {
        Self::sqlite(db)?;
        let original = receiving.budget();
        let sql = AppSql::selected(original, " WHERE app.id = ? LIMIT 1")?;
        let owner = Self::argument_owner(original)?;
        let mut arguments = SqliteArguments::default();
        arguments
            .retain_data(&owner)
            .map_err(|_| AppReadError::Capacity)?;
        owner
            .grow(size_of::<i32>())
            .map_err(|_| AppReadError::Capacity)?;
        arguments
            .add(id)
            .map_err(sqlx::Error::Encode)
            .map_err(database)?;
        let rows = Self::read_rows(db, original, sql, arguments).await?;
        Ok((!rows.is_empty()).then_some(Self {
            rows,
            receiving: receiving.clone(),
            pagination: None,
        }))
    }

    /// Create a native argument receipt in the actual original receiving domain.
    fn argument_owner(original: &ByteBudget) -> Result<Shared<DataLease>, AppReadError> {
        Shared::try_new(original, || {
            DataLease::from(ByteLease::new(original.clone()))
        })
        .map_err(|_| AppReadError::Capacity)
    }

    /// Admit the original name/int/naive-UTC parameters before their native ownership transfer.
    fn arguments(
        params: &AppPageQuery,
        paging: Option<(i64, i64)>,
        original: &ByteBudget,
    ) -> Result<SqliteArguments, AppReadError> {
        let owner = Self::argument_owner(original)?;
        let mut arguments = SqliteArguments::default();
        arguments
            .retain_data(&owner)
            .map_err(|_| AppReadError::Capacity)?;
        arguments.reserve(7, 0);
        if let Some(name) = params.name.as_deref() {
            let bytes = name.len().checked_add(2).ok_or(AppReadError::Capacity)?;
            owner.grow(bytes).map_err(|_| AppReadError::Capacity)?;
            let mut value = String::new();
            value
                .try_reserve_exact(bytes)
                .map_err(|_| AppReadError::Capacity)?;
            if value.capacity() != bytes {
                return Err(AppReadError::Capacity);
            }
            value.push('%');
            value.push_str(name);
            value.push('%');
            arguments
                .add(value)
                .map_err(sqlx::Error::Encode)
                .map_err(database)?;
        }
        for value in [params.plugin_id, params.status].into_iter().flatten() {
            owner
                .grow(size_of::<i32>())
                .map_err(|_| AppReadError::Capacity)?;
            arguments
                .add(value)
                .map_err(sqlx::Error::Encode)
                .map_err(database)?;
        }
        for value in [params.start_time, params.end_time].into_iter().flatten() {
            arguments
                .add(native_text::time_parameter(value, &owner)?)
                .map_err(sqlx::Error::Encode)
                .map_err(database)?;
        }
        if let Some((page_size, offset)) = paging {
            owner
                .grow(2 * size_of::<i64>())
                .map_err(|_| AppReadError::Capacity)?;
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
    fn sqlite(db: &DatabaseConnection) -> Result<(), AppReadError> {
        if matches!(
            &db.inner,
            DatabaseConnectionType::SqlxSqlitePoolConnection(_)
        ) {
            Ok(())
        } else {
            Err(AppReadError::Storage(StorageError::database(
                DbErr::BackendNotSupported {
                    db: "non-SQLite",
                    ctx: "app receiving snapshot",
                },
            )))
        }
    }

    /// Drain every result and completion before exposing native rows for field decoding.
    async fn read_rows(
        db: &DatabaseConnection,
        original: &ByteBudget,
        sql: AppSql,
        arguments: SqliteArguments,
    ) -> Result<Buffer<QueryResult>, AppReadError> {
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
                                        first_error = Some(AppReadError::Capacity);
                                    }
                                }
                                None => first_error = Some(AppReadError::Capacity),
                            }
                        }
                        if first_error.is_none() && rows.try_push_with(|| row.into()).is_err() {
                            first_error = Some(AppReadError::Capacity);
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
                "app snapshot did not produce exactly one completion".into(),
            )));
        }
        Ok(rows)
    }
}

impl AppRows for AppSnapshot {
    fn pagination(&self) -> Option<PageBounds> {
        self.pagination
    }

    fn visit(&self, decode: &mut dyn FnMut(&dyn AppRowView) -> ControlFlow<()>) {
        for row in self.rows.iter() {
            let row = AppRow {
                row,
                receiving: &self.receiving,
            };
            if decode(&row).is_break() {
                break;
            }
        }
    }
}
