//! Complete plugin projections retain native rows, query text, and argument receipts.

use crate::native_text::{self, TextError};
use futures_util::StreamExt;
use ng_gateway_error::storage::StorageError;
use ng_gateway_models::{
    domain::plugin::PluginPageParams,
    enums::common::{OsArch, OsType, SourceType},
};
use ng_gateway_runtime::{
    admission::{ByteBudget, ByteLease, DataLease},
    allocation::{Buffer, Shared},
};
use sea_orm::{
    prelude::DateTimeUtc,
    sqlx::{self, sqlite::SqliteArguments, Arguments, Either, Executor, Sqlite},
    ConnAcquireErr, DatabaseConnection, DatabaseConnectionType, DbErr, QueryResult, RuntimeErr,
    TryGetError, TryGetable,
};
use std::mem::size_of;

/// The complete original PluginInfo projection in declaration order.
const SELECT: &str = "SELECT id,name,description,plugin_type,source,version,boot_contract,sdk_version,os_type,os_arch,size,path,checksum,metadata,created_at,updated_at FROM plugin";
/// The count query remains independent from the subsequent row selection.
const COUNT: &str = "SELECT COUNT(*) FROM plugin";

/// Preserve native storage errors separately from capacity and invalid paging.
#[derive(Debug, thiserror::Error)]
pub enum ReadError {
    /// Original query, acquisition or field error.
    #[error(transparent)]
    Storage(#[from] StorageError),
    /// Actual receiving or native parameter backing exceeded the original domain.
    #[error("plugin receiving capacity exhausted")]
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

/// Preserve immediate DbErr while deferring a required field's NULL.
fn deferred<T: TryGetable>(row: &QueryResult, column: &str) -> Result<Option<T>, ReadError> {
    match row.try_get_nullable("", column) {
        Ok(value) => Ok(Some(value)),
        Err(TryGetError::Null(_)) => Ok(None),
        Err(TryGetError::DbErr(error)) => Err(error.into()),
    }
}

/// Required SQL NULL is deferred until every original field has attempted decoding.
pub struct PluginPrefix<'a> {
    /// Required persisted identity; SQL NULL remains deferred.
    pub id: Option<i32>,
    /// Required borrowed plugin name; SQL NULL remains deferred.
    pub name: Option<&'a str>,
    /// Optional borrowed description; SQL NULL is a valid absent description.
    pub description: Option<&'a str>,
    /// Required borrowed protocol kind; SQL NULL remains deferred.
    pub plugin_type: Option<&'a str>,
    /// Required source enum, decoded through the original ActiveEnum adapter.
    pub source: Option<SourceType>,
    /// Required borrowed plugin version; SQL NULL remains deferred.
    pub version: Option<&'a str>,
    /// Required borrowed boot contract; SQL NULL remains deferred.
    pub boot_contract: Option<&'a str>,
    /// Required borrowed SDK version; SQL NULL remains deferred.
    pub sdk_version: Option<&'a str>,
    /// Required operating-system enum, with its original decoder.
    pub os_type: Option<OsType>,
    /// Required architecture enum, with its original decoder.
    pub os_arch: Option<OsArch>,
    /// Required persisted artifact byte size; SQL NULL remains deferred.
    pub size: Option<i64>,
    /// Required borrowed artifact path; SQL NULL remains deferred.
    pub path: Option<&'a str>,
    /// Required borrowed checksum; SQL NULL remains deferred.
    pub checksum: Option<&'a str>,
}

/// Fully resolved PluginInfo fields after all original native decoding attempts.
/// Borrowed text remains valid while the snapshot owns its selected SQLite row.
pub struct PluginFields<'a> {
    /// Original resolved id field.
    pub id: i32,
    /// Original resolved name field.
    pub name: &'a str,
    /// Original resolved description field.
    pub description: Option<&'a str>,
    /// Original resolved plugin type field.
    pub plugin_type: &'a str,
    /// Original resolved source field.
    pub source: SourceType,
    /// Original resolved version field.
    pub version: &'a str,
    /// Original resolved boot contract field.
    pub boot_contract: &'a str,
    /// Original resolved sdk version field.
    pub sdk_version: &'a str,
    /// Original resolved os type field.
    pub os_type: OsType,
    /// Original resolved os arch field.
    pub os_arch: OsArch,
    /// Original resolved size field.
    pub size: i64,
    /// Original resolved path field.
    pub path: &'a str,
    /// Original resolved checksum field.
    pub checksum: &'a str,
    /// Native Value already materialized under the receiving Scope.
    pub metadata: serde_json::Value,
    /// Original nullable creation timestamp.
    pub created_at: Option<DateTimeUtc>,
    /// Original nullable update timestamp.
    pub updated_at: Option<DateTimeUtc>,
}

impl<'a> PluginPrefix<'a> {
    /// Resolve required NULL in declaration order only after metadata and dates decode.
    /// Repository owns the original SQL column diagnostics; Web only copies payloads.
    pub fn finish(
        self,
        metadata: Option<serde_json::Value>,
        dates: (Option<DateTimeUtc>, Option<DateTimeUtc>),
    ) -> Result<PluginFields<'a>, ReadError> {
        fn required<T>(value: Option<T>, column: &str) -> Result<T, ReadError> {
            value.ok_or_else(|| DbErr::from(TryGetError::Null(format!("{column:?}"))).into())
        }
        Ok(PluginFields {
            id: required(self.id, "id")?,
            name: required(self.name, "name")?,
            description: self.description,
            plugin_type: required(self.plugin_type, "plugin_type")?,
            source: required(self.source, "source")?,
            version: required(self.version, "version")?,
            boot_contract: required(self.boot_contract, "boot_contract")?,
            sdk_version: required(self.sdk_version, "sdk_version")?,
            os_type: required(self.os_type, "os_type")?,
            os_arch: required(self.os_arch, "os_arch")?,
            size: required(self.size, "size")?,
            path: required(self.path, "path")?,
            checksum: required(self.checksum, "checksum")?,
            metadata: required(metadata, "metadata")?,
            created_at: dates.0,
            updated_at: dates.1,
        })
    }
}

/// Borrow selected rows and the exact input receipt needed for native date diagnostics.
pub struct PluginRow<'a> {
    row: &'a QueryResult,
    receiving: &'a Shared<DataLease>,
}

impl PluginRow<'_> {
    /// Attempt the first thirteen original fields in their declaration order.
    pub fn prefix(&self) -> Result<PluginPrefix<'_>, ReadError> {
        Ok(PluginPrefix {
            id: deferred(self.row, "id")?,
            name: native_text::text(self.row, "name")?,
            description: native_text::text(self.row, "description")?,
            plugin_type: native_text::text(self.row, "plugin_type")?,
            source: deferred(self.row, "source")?,
            version: native_text::text(self.row, "version")?,
            boot_contract: native_text::text(self.row, "boot_contract")?,
            sdk_version: native_text::text(self.row, "sdk_version")?,
            os_type: deferred(self.row, "os_type")?,
            os_arch: deferred(self.row, "os_arch")?,
            size: deferred(self.row, "size")?,
            path: native_text::text(self.row, "path")?,
            checksum: native_text::text(self.row, "checksum")?,
        })
    }

    /// Borrow required metadata after its original native JSON type check.
    pub fn metadata_json(&self) -> Result<Option<&[u8]>, ReadError> {
        Ok(native_text::json(self.row, "metadata")?)
    }

    /// Preserve the native serde error under the original metadata column.
    pub fn metadata_error(error: serde_json::Error) -> StorageError {
        native_text::json_error("metadata", error)
    }

    /// Decode creation then update date only after metadata; retain native error text.
    pub fn dates(&self) -> Result<(Option<DateTimeUtc>, Option<DateTimeUtc>), ReadError> {
        let created = native_text::date(self.row, "created_at", self.receiving)?;
        let updated = native_text::date(self.row, "updated_at", self.receiving)?;
        Ok((created, updated))
    }
}

/// Original wire metadata for valid plugin pages.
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
struct PluginSql {
    /// Application-owned SQL storage borrowed by the active fetch stream.
    text: String,
    /// Declared after text so its actual backing retires before admission.
    _credit: ByteLease,
}

impl PluginSql {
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

    /// Build all original filters without an intermediate owned predicate String.
    fn page(
        original: &ByteBudget,
        params: &PluginPageParams,
        count: bool,
    ) -> Result<Self, ReadError> {
        let prefix = if count { COUNT } else { SELECT };
        let filters = [
            (params.name.is_some(), "name LIKE ?"),
            (params.plugin_type.is_some(), "plugin_type LIKE ?"),
            (params.version.is_some(), "version = ?"),
            (params.sdk_version.is_some(), "sdk_version = ?"),
            (params.os_type.is_some(), "os_type = ?"),
            (params.os_arch.is_some(), "os_arch = ?"),
            (params.source.is_some(), "source = ?"),
        ];
        let suffix = if count {
            ""
        } else {
            " ORDER BY id ASC LIMIT ? OFFSET ?"
        };
        let mut bytes = prefix.len();
        let mut first = true;
        for (present, clause) in filters {
            if present {
                let join = if first { " WHERE " } else { " AND " };
                bytes = bytes
                    .checked_add(join.len())
                    .and_then(|n| n.checked_add(clause.len()))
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
pub struct PluginSnapshot {
    /// Complete native rows and their admitted reference backing.
    rows: Buffer<QueryResult>,
    /// Original receipt for input-bearing date diagnostics.
    receiving: Shared<DataLease>,
    /// Fixed page metadata, present only for the page query.
    pagination: Option<PageBounds>,
}

impl PluginSnapshot {
    /// Count then read rows without a transaction, preserving all original filters.
    pub async fn page(
        db: DatabaseConnection,
        params: PluginPageParams,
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
            let sql = PluginSql::page(original, &params, true)?;
            let arguments = Self::arguments(&params, None, original)?;
            let rows = Self::read_rows(&db, original, sql, arguments).await?;
            if rows.len() != 1 {
                return Err(database(sqlx::Error::Protocol(
                    "plugin count snapshot is not singular".into(),
                )));
            }
            let row = rows.first().ok_or_else(|| {
                database(sqlx::Error::Protocol(
                    "plugin count snapshot lost its row".into(),
                ))
            })?;
            let count: i64 = row.try_get_by_index(0)?;
            u64::try_from(count).map_err(|_| DbErr::Type("negative plugin count".into()))?
        };
        let sql = PluginSql::page(original, &params, false)?;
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

    /// Preserve the complete original list in id ASC order.
    pub async fn list(
        db: DatabaseConnection,
        receiving: &Shared<DataLease>,
    ) -> Result<Self, ReadError> {
        Self::sqlite(&db)?;
        let original = receiving.budget();
        let sql = PluginSql::selected(original, " ORDER BY id ASC")?;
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
        let sql = PluginSql::selected(original, " WHERE id = ? LIMIT 1")?;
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
    pub fn rows(&self) -> impl ExactSizeIterator<Item = PluginRow<'_>> {
        self.rows.iter().map(move |row| PluginRow {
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

    /// Own all text and native integer parameters before handing them to SQLite.
    fn arguments(
        params: &PluginPageParams,
        paging: Option<(i64, i64)>,
        original: &ByteBudget,
    ) -> Result<SqliteArguments, ReadError> {
        let owner = Self::argument_owner(original)?;
        let mut arguments = SqliteArguments::default();
        arguments
            .retain_data(&owner)
            .map_err(|_| ReadError::Capacity)?;
        arguments.reserve(9, 0);
        for (text, fuzzy) in [
            (params.name.as_deref(), true),
            (params.plugin_type.as_deref(), true),
            (params.version.as_deref(), false),
            (params.sdk_version.as_deref(), false),
        ] {
            if let Some(text) = text {
                let bytes = text
                    .len()
                    .checked_add(if fuzzy { 2 } else { 0 })
                    .ok_or(ReadError::Capacity)?;
                owner.grow(bytes).map_err(|_| ReadError::Capacity)?;
                let mut value = String::new();
                value
                    .try_reserve_exact(bytes)
                    .map_err(|_| ReadError::Capacity)?;
                if value.capacity() != bytes {
                    return Err(ReadError::Capacity);
                }
                if fuzzy {
                    value.push('%');
                }
                value.push_str(text);
                if fuzzy {
                    value.push('%');
                }
                arguments
                    .add(value)
                    .map_err(sqlx::Error::Encode)
                    .map_err(database)?;
            }
        }
        for value in [
            params.os_type.map(|value| value as i16),
            params.os_arch.map(|value| value as i16),
            params.source.map(|value| value as i16),
        ]
        .into_iter()
        .flatten()
        {
            // Pinned SQLx encodes each i16 ActiveEnum as SqliteArgumentValue::Int(i32).
            owner
                .grow(size_of::<i32>())
                .map_err(|_| ReadError::Capacity)?;
            arguments
                .add(value)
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
                ctx: "plugin receiving snapshot",
            }
            .into())
        }
    }

    /// Drain every result and completion before exposing native rows for field decoding.
    async fn read_rows(
        db: &DatabaseConnection,
        original: &ByteBudget,
        sql: PluginSql,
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
                "plugin snapshot did not produce exactly one completion".into(),
            )));
        }
        Ok(rows)
    }
}
