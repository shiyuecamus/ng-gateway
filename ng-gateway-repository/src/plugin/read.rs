//! Complete plugin projections retain native rows, query text, and argument receipts.

use crate::{
    native_text::{self, TextError},
    persistence::integer_enum::{OsArch, OsType, SourceType},
};
use futures_util::StreamExt;
use ng_gateway_domain::{
    domain::plugin::PluginPageQuery,
    error::storage::StorageError,
    ports::plugin_read::{
        PageBounds, PluginFields, PluginPrefix, PluginReadError, PluginRowView, PluginRows,
    },
};
use ng_gateway_runtime::{
    admission::{ByteBudget, ByteLease, DataLease},
    allocation::{Buffer, Shared},
};
use sea_orm::{
    sqlx::{self, sqlite::SqliteArguments, Arguments, Either, Executor, Sqlite},
    ConnAcquireErr, DatabaseConnection, DatabaseConnectionType, DbErr, QueryResult, RuntimeErr,
    TryGetError, TryGetable,
};
use std::{mem::size_of, ops::ControlFlow};

/// The complete original PluginInfo projection in declaration order.
const SELECT: &str = "SELECT id,name,description,plugin_type,source,version,boot_contract,sdk_version,os_type,os_arch,size,path,checksum,metadata,created_at,updated_at FROM plugin";
/// The count query remains independent from the subsequent row selection.
const COUNT: &str = "SELECT COUNT(*) FROM plugin";

impl From<TextError> for PluginReadError {
    fn from(error: TextError) -> Self {
        match error {
            TextError::Database(error) => Self::Storage(StorageError::database(error)),
            TextError::Capacity => Self::Capacity,
        }
    }
}

/// Keep SQLx query errors in the original storage category.
fn database(error: sqlx::Error) -> PluginReadError {
    PluginReadError::Storage(StorageError::database(DbErr::Query(RuntimeErr::SqlxError(
        error.into(),
    ))))
}

/// Preserve acquisition failures without changing the pool error category.
fn acquire(error: sqlx::Error) -> PluginReadError {
    let classified = match error {
        sqlx::Error::PoolTimedOut => DbErr::ConnectionAcquire(ConnAcquireErr::Timeout),
        sqlx::Error::PoolClosed => DbErr::ConnectionAcquire(ConnAcquireErr::ConnectionClosed),
        other => DbErr::Conn(RuntimeErr::SqlxError(other.into())),
    };
    PluginReadError::Storage(StorageError::database(classified))
}

/// Preserve immediate DbErr while deferring a required field's NULL.
fn deferred<T: TryGetable>(row: &QueryResult, column: &str) -> Result<Option<T>, PluginReadError> {
    match row.try_get_nullable("", column) {
        Ok(value) => Ok(Some(value)),
        Err(TryGetError::Null(_)) => Ok(None),
        Err(TryGetError::DbErr(error)) => {
            Err(PluginReadError::Storage(StorageError::database(error)))
        }
    }
}

/// Borrow selected rows and the exact input receipt needed for native date diagnostics.
struct PluginRow<'a> {
    row: &'a QueryResult,
    receiving: &'a Shared<DataLease>,
}

impl PluginRowView for PluginRow<'_> {
    /// Attempt the first thirteen original fields in their declaration order.
    fn prefix(&self) -> Result<PluginPrefix<'_>, PluginReadError> {
        Ok(PluginPrefix {
            id: deferred(self.row, "id")?,
            name: native_text::text(self.row, "name")?,
            description: native_text::text(self.row, "description")?,
            plugin_type: native_text::text(self.row, "plugin_type")?,
            source: deferred::<SourceType>(self.row, "source")?.map(Into::into),
            version: native_text::text(self.row, "version")?,
            boot_contract: native_text::text(self.row, "boot_contract")?,
            sdk_version: native_text::text(self.row, "sdk_version")?,
            os_type: deferred::<OsType>(self.row, "os_type")?.map(Into::into),
            os_arch: deferred::<OsArch>(self.row, "os_arch")?.map(Into::into),
            size: deferred(self.row, "size")?,
            path: native_text::text(self.row, "path")?,
            checksum: native_text::text(self.row, "checksum")?,
        })
    }

    /// Borrow required metadata after its original native JSON type check.
    fn metadata_json(&self) -> Result<Option<&[u8]>, PluginReadError> {
        native_text::json(self.row, "metadata").map_err(Into::into)
    }

    /// Preserve the native serde error under the original metadata column.
    fn metadata_error(&self, error: serde_json::Error) -> StorageError {
        native_text::json_error("metadata", error)
    }

    fn finish<'row>(
        &'row self,
        prefix: PluginPrefix<'row>,
        metadata: Option<serde_json::Value>,
    ) -> Result<PluginFields<'row>, PluginReadError> {
        fn required<T>(value: Option<T>, column: &str) -> Result<T, PluginReadError> {
            value.ok_or_else(|| {
                PluginReadError::Storage(StorageError::database(DbErr::from(TryGetError::Null(
                    format!("{column:?}"),
                ))))
            })
        }
        let created = native_text::date(self.row, "created_at", self.receiving)?;
        let updated = native_text::date(self.row, "updated_at", self.receiving)?;
        Ok(PluginFields {
            id: required(prefix.id, "id")?,
            name: required(prefix.name, "name")?,
            description: prefix.description,
            plugin_type: required(prefix.plugin_type, "plugin_type")?,
            source: required(prefix.source, "source")?,
            version: required(prefix.version, "version")?,
            boot_contract: required(prefix.boot_contract, "boot_contract")?,
            sdk_version: required(prefix.sdk_version, "sdk_version")?,
            os_type: required(prefix.os_type, "os_type")?,
            os_arch: required(prefix.os_arch, "os_arch")?,
            size: required(prefix.size, "size")?,
            path: required(prefix.path, "path")?,
            checksum: required(prefix.checksum, "checksum")?,
            metadata: required(metadata, "metadata")?,
            created_at: created,
            updated_at: updated,
        })
    }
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
    fn new(original: &ByteBudget, bytes: usize) -> Result<Self, PluginReadError> {
        let credit = original.reserve(bytes).ok_or(PluginReadError::Capacity)?;
        let mut text = String::new();
        text.try_reserve_exact(bytes)
            .map_err(|_| PluginReadError::Capacity)?;
        if text.capacity() != bytes {
            return Err(PluginReadError::Capacity);
        }
        Ok(Self {
            text,
            _credit: credit,
        })
    }

    /// Build a fixed selection in one admitted String.
    fn selected(original: &ByteBudget, suffix: &str) -> Result<Self, PluginReadError> {
        let bytes = SELECT
            .len()
            .checked_add(suffix.len())
            .ok_or(PluginReadError::Capacity)?;
        let mut sql = Self::new(original, bytes)?;
        sql.text.push_str(SELECT);
        sql.text.push_str(suffix);
        Ok(sql)
    }

    /// Build all original filters without an intermediate owned predicate String.
    fn page(
        original: &ByteBudget,
        params: &PluginPageQuery,
        count: bool,
    ) -> Result<Self, PluginReadError> {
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
                    .ok_or(PluginReadError::Capacity)?;
                first = false;
            }
        }
        bytes = bytes
            .checked_add(suffix.len())
            .ok_or(PluginReadError::Capacity)?;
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
pub(super) struct PluginSnapshot {
    /// Complete native rows and their admitted reference backing.
    rows: Buffer<QueryResult>,
    /// Original receipt for input-bearing date diagnostics.
    receiving: Shared<DataLease>,
    /// Fixed page metadata, present only for the page query.
    pagination: Option<PageBounds>,
}

impl PluginSnapshot {
    /// Count then read rows without a transaction, preserving all original filters.
    pub(super) async fn page(
        db: &DatabaseConnection,
        params: PluginPageQuery,
        receiving: &Shared<DataLease>,
    ) -> Result<Self, PluginReadError> {
        let window = params.window;
        let page_size = window.page_size();
        Self::sqlite(db)?;
        let original = receiving.budget();
        let total = {
            let sql = PluginSql::page(original, &params, true)?;
            let arguments = Self::arguments(&params, None, original)?;
            let rows = Self::read_rows(db, original, sql, arguments).await?;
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
            let count: i64 = row.try_get_by_index(0).map_err(StorageError::database)?;
            u64::try_from(count)
                .map_err(|_| StorageError::database(DbErr::Type("negative plugin count".into())))?
        };
        let sql = PluginSql::page(original, &params, false)?;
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

    /// Preserve the complete original list in id ASC order.
    pub(super) async fn list(
        db: &DatabaseConnection,
        receiving: &Shared<DataLease>,
    ) -> Result<Self, PluginReadError> {
        Self::sqlite(db)?;
        let original = receiving.budget();
        let sql = PluginSql::selected(original, " ORDER BY id ASC")?;
        let owner = Self::argument_owner(original)?;
        let mut arguments = SqliteArguments::default();
        arguments
            .retain_data(&owner)
            .map_err(|_| PluginReadError::Capacity)?;
        let rows = Self::read_rows(db, original, sql, arguments).await?;
        Ok(Self {
            rows,
            receiving: receiving.clone(),
            pagination: None,
        })
    }

    /// Distinguish an absent id from a persisted field failure decoded by Web later.
    pub(super) async fn detail(
        db: &DatabaseConnection,
        id: i32,
        receiving: &Shared<DataLease>,
    ) -> Result<Option<Self>, PluginReadError> {
        Self::sqlite(db)?;
        let original = receiving.budget();
        let sql = PluginSql::selected(original, " WHERE id = ? LIMIT 1")?;
        let owner = Self::argument_owner(original)?;
        let mut arguments = SqliteArguments::default();
        arguments
            .retain_data(&owner)
            .map_err(|_| PluginReadError::Capacity)?;
        owner
            .grow(size_of::<i32>())
            .map_err(|_| PluginReadError::Capacity)?;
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
    fn argument_owner(original: &ByteBudget) -> Result<Shared<DataLease>, PluginReadError> {
        Shared::try_new(original, || {
            DataLease::from(ByteLease::new(original.clone()))
        })
        .map_err(|_| PluginReadError::Capacity)
    }

    /// Own all text and native integer parameters before handing them to SQLite.
    fn arguments(
        params: &PluginPageQuery,
        paging: Option<(i64, i64)>,
        original: &ByteBudget,
    ) -> Result<SqliteArguments, PluginReadError> {
        let owner = Self::argument_owner(original)?;
        let mut arguments = SqliteArguments::default();
        arguments
            .retain_data(&owner)
            .map_err(|_| PluginReadError::Capacity)?;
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
                    .ok_or(PluginReadError::Capacity)?;
                owner.grow(bytes).map_err(|_| PluginReadError::Capacity)?;
                let mut value = String::new();
                value
                    .try_reserve_exact(bytes)
                    .map_err(|_| PluginReadError::Capacity)?;
                if value.capacity() != bytes {
                    return Err(PluginReadError::Capacity);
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
        for value in [params.os_type, params.os_arch, params.source]
            .into_iter()
            .flatten()
        {
            // Pinned SQLx encodes each i16 filter as SqliteArgumentValue::Int(i32).
            owner
                .grow(size_of::<i32>())
                .map_err(|_| PluginReadError::Capacity)?;
            arguments
                .add(value)
                .map_err(sqlx::Error::Encode)
                .map_err(database)?;
        }
        if let Some((page_size, offset)) = paging {
            owner
                .grow(2 * size_of::<i64>())
                .map_err(|_| PluginReadError::Capacity)?;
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
    fn sqlite(db: &DatabaseConnection) -> Result<(), PluginReadError> {
        if matches!(
            &db.inner,
            DatabaseConnectionType::SqlxSqlitePoolConnection(_)
        ) {
            Ok(())
        } else {
            Err(PluginReadError::Storage(StorageError::database(
                DbErr::BackendNotSupported {
                    db: "non-SQLite",
                    ctx: "plugin receiving snapshot",
                },
            )))
        }
    }

    /// Drain every result and completion before exposing native rows for field decoding.
    async fn read_rows(
        db: &DatabaseConnection,
        original: &ByteBudget,
        sql: PluginSql,
        arguments: SqliteArguments,
    ) -> Result<Buffer<QueryResult>, PluginReadError> {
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
                                        first_error = Some(PluginReadError::Capacity);
                                    }
                                }
                                None => first_error = Some(PluginReadError::Capacity),
                            }
                        }
                        if first_error.is_none() && rows.try_push_with(|| row.into()).is_err() {
                            first_error = Some(PluginReadError::Capacity);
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

impl PluginRows for PluginSnapshot {
    fn pagination(&self) -> Option<PageBounds> {
        self.pagination
    }

    fn visit(&self, decode: &mut dyn FnMut(&dyn PluginRowView) -> ControlFlow<()>) {
        for row in self.rows.iter() {
            let selected = PluginRow {
                row,
                receiving: &self.receiving,
            };
            if decode(&selected).is_break() {
                break;
            }
        }
    }
}
