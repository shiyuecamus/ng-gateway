//! Complete app projections retain native rows, query text, and argument receipts.

use crate::native_text::{self, TextError};
use futures_util::StreamExt;
use ng_gateway_error::storage::StorageError;
use ng_gateway_models::{
    domain::{app::AppPageParams, configuration::ConfigurationState},
    enums::common::Status,
};
use ng_gateway_runtime::{
    admission::{ByteBudget, ByteLease, DataLease},
    allocation::{Buffer, Shared},
};
use sea_orm::{
    prelude::DateTimeUtc,
    sqlx::{self, sqlite::SqliteArguments, Arguments, Either, Executor, Sqlite},
    ConnAcquireErr, DatabaseConnection, DatabaseConnectionType, DbErr, QueryResult, RuntimeErr,
    TryGetError,
};
use std::mem::size_of;

/// The original joined AppInfo projection and its explicit column aliases.
const SELECT: &str = "SELECT app.id AS id,app.name AS name,app.plugin_id AS plugin_id,plugin.plugin_type AS plugin_type,app.description AS description,app.config AS config,app.retry_policy AS retry_policy,app.queue_policy AS queue_policy,app.status AS status,app.created_at AS created_at,app.updated_at AS updated_at,CAST(app.desired_revision AS TEXT) AS desired_revision,CAST(app.applied_revision AS TEXT) AS applied_revision,app.configuration_state AS configuration_state,app.activation_error AS activation_error,app.configuration_updated_at AS configuration_updated_at FROM app LEFT JOIN plugin ON app.plugin_id = plugin.id";
/// The count query remains independent from the subsequent row selection.
const COUNT: &str = "SELECT COUNT(*) FROM app";

/// Preserve native storage errors separately from capacity and invalid paging.
#[derive(Debug, thiserror::Error)]
pub enum ReadError {
    /// Original query, acquisition or field error.
    #[error(transparent)]
    Storage(#[from] StorageError),
    /// Actual receiving or native parameter backing exceeded the original domain.
    #[error("app receiving capacity exhausted")]
    Capacity,
    /// Named repair for zero paging or a SQLite signed offset overflow.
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

/// Keep SQLx query errors in the original storage category.
fn database(error: sqlx::Error) -> ReadError {
    DbErr::Query(RuntimeErr::SqlxError(error.into())).into()
}

/// Preserve acquisition failures without changing the pool error category.
fn acquire(error: sqlx::Error) -> ReadError {
    match error {
        sqlx::Error::PoolTimedOut => DbErr::ConnectionAcquire(ConnAcquireErr::Timeout),
        sqlx::Error::PoolClosed => DbErr::ConnectionAcquire(ConnAcquireErr::ConnectionClosed),
        other => DbErr::Conn(RuntimeErr::SqlxError(other.into())),
    }
    .into()
}

/// Resolve SQL NULL immediately, matching hand-written QueryResult::try_get.
fn required<T>(value: Option<T>, column: &str) -> Result<T, ReadError> {
    value.ok_or_else(|| DbErr::from(TryGetError::Null(format!("{column:?}"))).into())
}

/// The three native JSON columns have distinct original diagnostics.
#[derive(Clone, Copy)]
pub enum AppJson {
    /// First policy decoded before every other AppInfo field.
    RetryPolicy,
    /// Second policy decoded before either policy is validated.
    QueuePolicy,
    /// Config decoded after the five immediate head fields.
    Config,
}
impl AppJson {
    /// Keep column names owned by the repository boundary.
    fn column(self) -> &'static str {
        match self {
            Self::RetryPolicy => "retry_policy",
            Self::QueuePolicy => "queue_policy",
            Self::Config => "config",
        }
    }
    /// Preserve the native SQLx column and full-slice serde diagnostic.
    pub fn decode_error(self, error: serde_json::Error) -> StorageError {
        native_text::json_error(self.column(), error)
    }
}

/// Immediate fixed/text fields read only after both policies have parsed and validated.
pub struct AppHead<'a> {
    /// App identity.
    pub id: i32,
    /// Persisted plugin identity.
    pub plugin_id: i32,
    /// Required LEFT JOIN projection; an orphan remains an immediate NULL error.
    pub plugin_type: &'a str,
    /// Required display name.
    pub name: &'a str,
    /// Original nullable description.
    pub description: Option<&'a str>,
}

/// Fields read in original order only after config has decoded.
pub struct AppTail<'a> {
    /// Original persisted app status.
    pub status: Status,
    /// Required creation date.
    pub created_at: DateTimeUtc,
    /// Required update date.
    pub updated_at: DateTimeUtc,
    /// Original SQL CAST lossless text, without added revision validation.
    pub desired_revision: &'a str,
    /// Original nullable SQL CAST lossless text.
    pub applied_revision: Option<&'a str>,
    /// Original ActiveEnum decoder result.
    pub configuration_state: ConfigurationState,
    /// Original optional activation diagnostic.
    pub activation_error: Option<&'a str>,
    /// Required configuration timestamp.
    pub configuration_updated_at: DateTimeUtc,
}

/// Borrow a selected row together with its original diagnostic receiving receipt.
pub struct AppRow<'a> {
    row: &'a QueryResult,
    receiving: &'a Shared<DataLease>,
}
impl AppRow<'_> {
    /// Borrow required retry-policy JSON; SQL NULL fails before any later attempt.
    pub fn retry_json(&self) -> Result<&[u8], ReadError> {
        self.json(AppJson::RetryPolicy)
    }
    /// Borrow required queue-policy JSON only after retry from_value succeeds.
    pub fn queue_json(&self) -> Result<&[u8], ReadError> {
        self.json(AppJson::QueuePolicy)
    }
    /// Borrow required config JSON only after head fields succeed.
    pub fn config_json(&self) -> Result<&[u8], ReadError> {
        self.json(AppJson::Config)
    }
    /// Keep immediate required native JSON behavior local to this hand-written DTO.
    fn json(&self, column: AppJson) -> Result<&[u8], ReadError> {
        required(
            native_text::json(self.row, column.column())?,
            column.column(),
        )
    }
    /// Preserve the original Value-to-policy DbErr::Json category.
    pub fn policy_error(text: String) -> StorageError {
        DbErr::Json(text).into()
    }
    /// Preserve the original policy validation DbErr::Type category.
    pub fn validation_error(text: String) -> StorageError {
        DbErr::Type(text).into()
    }
    /// Read id, plugin id, joined type, name and description with immediate failures.
    pub fn head(&self) -> Result<AppHead<'_>, ReadError> {
        Ok(AppHead {
            id: self.row.try_get("", "id")?,
            plugin_id: self.row.try_get("", "plugin_id")?,
            plugin_type: required(native_text::text(self.row, "plugin_type")?, "plugin_type")?,
            name: required(native_text::text(self.row, "name")?, "name")?,
            description: native_text::text(self.row, "description")?,
        })
    }
    /// Preserve each original post-config try_get, including immediate required dates.
    pub fn tail(&self) -> Result<AppTail<'_>, ReadError> {
        Ok(AppTail {
            status: self.row.try_get("", "status")?,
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
    /// Admit native String plus input-bearing Type error before the original ActiveEnum decoder.
    fn configuration_state(&self) -> Result<ConfigurationState, ReadError> {
        let Some(borrowed) = native_text::text(self.row, "configuration_state")? else {
            return self
                .row
                .try_get("", "configuration_state")
                .map_err(ReadError::from);
        };
        // sea-orm-macros2.0.4 active_enum.rs:470-473 creates Value=String;
        // :530-537 formats the rejected value with Display into DbErr::Type.
        let length = borrowed.len();
        let message = length
            .checked_add("unexpected value for ConfigurationState enum: ".len())
            .ok_or(ReadError::Capacity)?;
        let peak = message
            .checked_mul(2)
            .map(|bytes| bytes.max(8))
            .and_then(|bytes| bytes.checked_add(message))
            .and_then(|bytes| bytes.checked_add(length))
            .ok_or(ReadError::Capacity)?;
        let mut working = self
            .receiving
            .budget()
            .reserve(peak)
            .ok_or(ReadError::Capacity)?;
        match self.row.try_get("", "configuration_state") {
            Ok(value) => Ok(value),
            Err(error) => {
                self.receiving
                    .merge(&mut working)
                    .map_err(|_| ReadError::Capacity)?;
                Err(error.into())
            }
        }
    }
}

/// Original wire metadata for valid app pages.
#[derive(Clone, Copy)]
pub struct PageBounds {
    /// Count read before the separate row query.
    pub total: u64,
    /// Original floating-point ceiling page count.
    pub pages: u32,
    /// Positive one-based page.
    pub page: u32,
    /// Positive size; never used to preallocate receiving storage.
    pub page_size: u32,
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

    /// Count remains an App-only query; selected rows retain the original LEFT JOIN.
    fn page(original: &ByteBudget, params: &AppPageParams, count: bool) -> Result<Self, ReadError> {
        let prefix = if count { COUNT } else { SELECT };
        let filters = [
            (params.name.is_some(), "app.name LIKE ?"),
            (params.plugin_id.is_some(), "app.plugin_id = ?"),
            (params.status.is_some(), "app.status = ?"),
            (
                params.time_range.start_time.is_some(),
                "app.created_at >= ?",
            ),
            (params.time_range.end_time.is_some(), "app.created_at <= ?"),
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
                    .ok_or(ReadError::Capacity)?;
                first = false;
            }
        }
        bytes = bytes.checked_add(suffix.len()).ok_or(ReadError::Capacity)?;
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
pub struct AppSnapshot {
    /// Complete native rows and their admitted reference backing.
    rows: Buffer<QueryResult>,
    /// Original receipt for input-bearing date diagnostics.
    receiving: Shared<DataLease>,
    /// Fixed page metadata, present only for the page query.
    pagination: Option<PageBounds>,
}

impl AppSnapshot {
    /// Count then read rows without a transaction, preserving all original filters.
    pub async fn page(
        db: DatabaseConnection,
        params: AppPageParams,
        receiving: &Shared<DataLease>,
    ) -> Result<Self, ReadError> {
        let page = params
            .page
            .page
            .filter(|value| *value != 0)
            .ok_or(ReadError::InvalidPage)?;
        let page_size = params
            .page
            .page_size
            .filter(|value| *value != 0)
            .ok_or(ReadError::InvalidPage)?;
        let offset = i64::try_from(u64::from(page - 1) * u64::from(page_size))
            .map_err(|_| ReadError::InvalidPage)?;
        Self::sqlite(&db)?;
        let original = receiving.budget();
        let total = {
            let sql = AppSql::page(original, &params, true)?;
            let arguments = Self::arguments(&params, None, original)?;
            let rows = Self::read_rows(&db, original, sql, arguments).await?;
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
            let count: i64 = row.try_get_by_index(0)?;
            u64::try_from(count).map_err(|_| DbErr::Type("negative app count".into()))?
        };
        let sql = AppSql::page(original, &params, false)?;
        let arguments = Self::arguments(&params, Some((i64::from(page_size), offset)), original)?;
        let rows = Self::read_rows(&db, original, sql, arguments).await?;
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

    /// Preserve the original complete list without adding an ORDER BY.
    pub async fn list(
        db: DatabaseConnection,
        receiving: &Shared<DataLease>,
    ) -> Result<Self, ReadError> {
        Self::sqlite(&db)?;
        let original = receiving.budget();
        let sql = AppSql::selected(original, "")?;
        let owner = Self::argument_owner(original)?;
        let mut arguments = SqliteArguments::default();
        arguments
            .retain_data(&owner)
            .map_err(|_| ReadError::Capacity)?;
        let rows = Self::read_rows(&db, original, sql, arguments).await?;
        Ok(Self {
            rows,
            receiving: receiving.clone(),
            pagination: None,
        })
    }

    /// Distinguish an absent id from a persisted field failure decoded by Web later.
    pub async fn detail(
        db: DatabaseConnection,
        id: i32,
        receiving: &Shared<DataLease>,
    ) -> Result<Option<Self>, ReadError> {
        Self::sqlite(&db)?;
        let original = receiving.budget();
        let sql = AppSql::selected(original, " WHERE app.id = ? LIMIT 1")?;
        let owner = Self::argument_owner(original)?;
        let mut arguments = SqliteArguments::default();
        arguments
            .retain_data(&owner)
            .map_err(|_| ReadError::Capacity)?;
        owner
            .grow(size_of::<i32>())
            .map_err(|_| ReadError::Capacity)?;
        arguments
            .add(id)
            .map_err(sqlx::Error::Encode)
            .map_err(database)?;
        let rows = Self::read_rows(&db, original, sql, arguments).await?;
        Ok((!rows.is_empty()).then_some(Self {
            rows,
            receiving: receiving.clone(),
            pagination: None,
        }))
    }

    /// Borrow rows until the selected snapshot's native receipts retire.
    pub fn rows(&self) -> impl ExactSizeIterator<Item = AppRow<'_>> {
        self.rows.iter().map(move |row| AppRow {
            row,
            receiving: &self.receiving,
        })
    }

    /// Return page metadata only for paged selections.
    pub fn pagination(&self) -> Option<PageBounds> {
        self.pagination
    }

    /// Create a native argument receipt in the actual original receiving domain.
    fn argument_owner(original: &ByteBudget) -> Result<Shared<DataLease>, ReadError> {
        Shared::try_new(original, || {
            DataLease::from(ByteLease::new(original.clone()))
        })
        .map_err(|_| ReadError::Capacity)
    }

    /// Admit the original name/int/naive-UTC parameters before their native ownership transfer.
    fn arguments(
        params: &AppPageParams,
        paging: Option<(i64, i64)>,
        original: &ByteBudget,
    ) -> Result<SqliteArguments, ReadError> {
        let owner = Self::argument_owner(original)?;
        let mut arguments = SqliteArguments::default();
        arguments
            .retain_data(&owner)
            .map_err(|_| ReadError::Capacity)?;
        arguments.reserve(7, 0);
        if let Some(name) = params.name.as_deref() {
            let bytes = name.len().checked_add(2).ok_or(ReadError::Capacity)?;
            owner.grow(bytes).map_err(|_| ReadError::Capacity)?;
            let mut value = String::new();
            value
                .try_reserve_exact(bytes)
                .map_err(|_| ReadError::Capacity)?;
            if value.capacity() != bytes {
                return Err(ReadError::Capacity);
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
                .map_err(|_| ReadError::Capacity)?;
            arguments
                .add(value)
                .map_err(sqlx::Error::Encode)
                .map_err(database)?;
        }
        for value in [params.time_range.start_time, params.time_range.end_time]
            .into_iter()
            .flatten()
        {
            arguments
                .add(native_text::time_parameter(value, &owner)?)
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
            Err(DbErr::BackendNotSupported {
                db: "non-SQLite",
                ctx: "app receiving snapshot",
            }
            .into())
        }
    }

    /// Drain every result and completion before exposing native rows for field decoding.
    async fn read_rows(
        db: &DatabaseConnection,
        original: &ByteBudget,
        sql: AppSql,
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
                "app snapshot did not produce exactly one completion".into(),
            )));
        }
        Ok(rows)
    }
}
