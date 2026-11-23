//! DriverInfo read snapshots retain actual SQLite rows and original parameter owners.

use crate::native_text::{self, TextError};
use futures_util::StreamExt;
use ng_gateway_error::storage::StorageError;
use ng_gateway_models::{
    domain::driver::DriverPageParams,
    entities::driver::Model,
    enums::common::{OsArch, OsType, SourceType},
    json_copy::{self, CopyError},
};
use ng_gateway_runtime::{
    admission::{ByteBudget, ByteLease, DataLease},
    allocation::{BackingOwner, Buffer, Shared},
};
use sea_orm::{
    prelude::DateTimeUtc,
    sqlx::{
        self,
        sqlite::{SqliteArguments, SqliteRow},
        Arguments, Either, Executor, Row, Sqlite, Type, TypeInfo, ValueRef,
    },
    ConnAcquireErr, DatabaseConnection, DatabaseConnectionType, DbErr, QueryResult, RuntimeErr,
    TryGetError, TryGetable,
};

pub(super) const COLUMNS: &str = "id,name,description,driver_type,source,version,boot_contract,sdk_version,os_type,os_arch,size,path,checksum,metadata,created_at,updated_at";

/// Storage failures preserve native categories; admission and invalid paging stay distinct.
#[derive(Debug, thiserror::Error)]
pub enum ReadError {
    /// Preserve the original database or storage failure.
    #[error(transparent)]
    Storage(#[from] StorageError),
    /// The original receiving domain refused actual storage or diagnostic text.
    #[error("driver receiving capacity exhausted")]
    Capacity,
    /// Reject absent/zero paging or an offset outside SQLite signed integer range.
    #[error("page and pageSize must be positive and their offset must fit SQLite")]
    InvalidPage,
}
impl From<TextError> for ReadError {
    fn from(error: TextError) -> Self {
        match error {
            TextError::Storage(error) => Self::Storage(error),
            TextError::Capacity => Self::Capacity,
        }
    }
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
            ctx: "driver receiving snapshot",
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

/// Required SQL NULL is deferred until every original field has attempted decoding.
pub struct DriverPrefix<'a> {
    /// Required persisted identity; SQL NULL remains deferred.
    pub id: Option<i32>,
    /// Required borrowed driver name; SQL NULL remains deferred.
    pub name: Option<&'a str>,
    /// Optional borrowed description; SQL NULL is a valid absent description.
    pub description: Option<&'a str>,
    /// Required borrowed protocol kind; SQL NULL remains deferred.
    pub driver_type: Option<&'a str>,
    /// Required source enum, decoded through the original ActiveEnum adapter.
    pub source: Option<SourceType>,
    /// Required borrowed driver version; SQL NULL remains deferred.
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

/// Fully resolved DriverInfo fields after all original native decoding attempts.
/// Borrowed text remains valid while the snapshot owns its selected SQLite row.
pub struct DriverFields<'a> {
    /// Original resolved id field.
    pub id: i32,
    /// Original resolved name field.
    pub name: &'a str,
    /// Original resolved description field.
    pub description: Option<&'a str>,
    /// Original resolved driver type field.
    pub driver_type: &'a str,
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

impl<'a> DriverPrefix<'a> {
    /// Resolve required NULL in declaration order only after metadata and dates decode.
    /// Repository owns the original SQL column diagnostics; Web only copies payloads.
    pub fn finish(
        self,
        metadata: Option<serde_json::Value>,
        dates: (Option<DateTimeUtc>, Option<DateTimeUtc>),
    ) -> Result<DriverFields<'a>, ReadError> {
        fn required<T>(value: Option<T>, column: &str) -> Result<T, ReadError> {
            value.ok_or_else(|| DbErr::from(TryGetError::Null(format!("{column:?}"))).into())
        }
        Ok(DriverFields {
            id: required(self.id, "id")?,
            name: required(self.name, "name")?,
            description: self.description,
            driver_type: required(self.driver_type, "driver_type")?,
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

/// A borrowed original selected row; SQLx and QueryResult remain inside Repository.
pub struct DriverRow<'a> {
    row: &'a QueryResult,
    receiving: &'a Shared<DataLease>,
}
impl<'a> DriverRow<'a> {
    /// Bind a complete row from the caller's actual writer to the original receiving domain.
    pub(super) fn new(row: &'a QueryResult, receiving: &'a Shared<DataLease>) -> Self {
        Self { row, receiving }
    }
    /// Receive every original model field before identity validation or any scalar projection.
    pub fn receive(&self) -> Result<BackingOwner<Model, ByteLease>, ReadError> {
        let mut output = ByteLease::new(self.receiving.budget().clone());
        let prefix = self.prefix()?;
        let metadata = self
            .metadata_json()?
            .map(|bytes| {
                json_copy::parse_slice_into(self.receiving, bytes, &mut output).map_err(|error| {
                    match error {
                        CopyError::Capacity => ReadError::Capacity,
                        CopyError::Json(error) => ReadError::Storage(Self::metadata_error(error)),
                    }
                })
            })
            .transpose()?;
        let dates = self.dates()?;
        let fields = prefix.finish(metadata, dates)?;
        let value = Model {
            id: fields.id,
            name: native_text::copy(fields.name, &mut output)?,
            description: fields
                .description
                .map(|text| native_text::copy(text, &mut output))
                .transpose()?,
            driver_type: native_text::copy(fields.driver_type, &mut output)?,
            source: fields.source,
            version: native_text::copy(fields.version, &mut output)?,
            boot_contract: native_text::copy(fields.boot_contract, &mut output)?,
            sdk_version: native_text::copy(fields.sdk_version, &mut output)?,
            os_type: fields.os_type,
            os_arch: fields.os_arch,
            size: fields.size,
            path: native_text::copy(fields.path, &mut output)?,
            checksum: native_text::copy(fields.checksum, &mut output)?,
            metadata: fields.metadata,
            created_at: fields.created_at,
            updated_at: fields.updated_at,
        };
        Ok(BackingOwner::new(value, output))
    }

    /// Match the macro's prefix order, returning DbErr immediately but deferring NULL.
    pub fn prefix(&self) -> Result<DriverPrefix<'_>, ReadError> {
        Ok(DriverPrefix {
            id: deferred(self.row, "id")?,
            name: text(self.row, "name")?,
            description: text(self.row, "description")?,
            driver_type: text(self.row, "driver_type")?,
            source: deferred(self.row, "source")?,
            version: text(self.row, "version")?,
            boot_contract: text(self.row, "boot_contract")?,
            sdk_version: text(self.row, "sdk_version")?,
            os_type: deferred(self.row, "os_type")?,
            os_arch: deferred(self.row, "os_arch")?,
            size: deferred(self.row, "size")?,
            path: text(self.row, "path")?,
            checksum: text(self.row, "checksum")?,
        })
    }
    /// Preserve native JSON SQL type checks without interpreting TEXT as a BLOB type.
    pub fn metadata_json(&self) -> Result<Option<&[u8]>, ReadError> {
        let row = native(self.row)?;
        let raw = row.try_get_raw("metadata").map_err(database)?;
        if raw.is_null() {
            return Ok(None);
        }
        if !<sqlx::types::Json<serde_json::Value> as Type<Sqlite>>::compatible(&raw.type_info()) {
            return Err(database(sqlx::Error::ColumnDecode {
                index: format!("{:?}", "metadata"),
                source: sqlx::error::mismatched_types::<Sqlite, Option<serde_json::Value>>(
                    &raw.type_info(),
                ),
            }));
        }
        row.try_get_unchecked("metadata")
            .map(Some)
            .map_err(database)
    }
    /// Attribute the unchanged native Value parser error to its original SQL column.
    pub fn metadata_error(error: serde_json::Error) -> StorageError {
        StorageError::DBError(DbErr::Query(RuntimeErr::SqlxError(
            sqlx::Error::ColumnDecode {
                index: format!("{:?}", "metadata"),
                source: Box::new(error),
            }
            .into(),
        )))
    }
    /// Decode dates only after metadata. Native input-bearing errors retain their text credit.
    pub fn dates(&self) -> Result<(Option<DateTimeUtc>, Option<DateTimeUtc>), ReadError> {
        let created = self.date("created_at")?;
        let updated = self.date("updated_at")?;
        Ok((created, updated))
    }
    fn date(&self, column: &str) -> Result<Option<DateTimeUtc>, ReadError> {
        let row = native(self.row)?;
        let raw = row.try_get_raw(column).map_err(database)?;
        if raw.is_null() || !<Option<DateTimeUtc> as Type<Sqlite>>::compatible(&raw.type_info()) {
            // NULL and SQL type mismatch do not copy any input text. Keep the
            // original optional decoder and its fixed schema/type diagnostics.
            return self
                .row
                .try_get_nullable::<Option<DateTimeUtc>>("", column)
                .map_err(DbErr::from)
                .map_err(ReadError::from);
        }
        let numeric = matches!(raw.type_info().name(), "INTEGER" | "INT4" | "REAL");
        let text_bytes = match raw.type_info().name() {
            // Pinned libsqlite3-sys 0.30.1 bundled SQLite's
            // sqlite3VdbeMemStringify uses nByte=32 including its terminator.
            // Do not borrow numeric text before native decoding: that would
            // change SQLx's stateful borrowed-blob/numeric access behavior.
            "INTEGER" | "INT4" | "REAL" => 32,
            _ => row
                .try_get_unchecked::<&str, _>(column)
                .map_err(database)?
                .len(),
        };
        let length = text_bytes
            .checked_add("invalid datetime: ".len())
            .ok_or(ReadError::Capacity)?;
        // Row admission charges INTEGER/REAL as eight bytes plus terminators;
        // it does not cover SQLite's later 32-byte numeric stringify cache.
        // Keep that cache and the format String replacement peak live together.
        let peak = length
            .checked_mul(3)
            .and_then(|bytes| bytes.checked_add(if numeric { 32 } else { 0 }))
            .ok_or(ReadError::Capacity)?;
        let mut credit = self
            .receiving
            .budget()
            .reserve(peak)
            .ok_or(ReadError::Capacity)?;
        let result = self.row.try_get_nullable::<Option<DateTimeUtc>>("", column);
        match result {
            Ok(value) => Ok(value),
            Err(error) => {
                // StorageError -> WebError is a value move, not a to_string copy.
                self.receiving
                    .merge(&mut credit)
                    .map_err(|_| ReadError::Capacity)?;
                Err(DbErr::from(error).into())
            }
        }
    }
}

/// Page wire metadata without allocating a page-size-sized receiving buffer.
#[derive(Clone, Copy)]
pub struct PageBounds {
    /// Original count observed before the nontransactional row query.
    pub total: u64,
    /// Original floating-point ceiling page count for valid paging.
    pub pages: u32,
    /// Requested positive one-based page.
    pub page: u32,
    /// Requested positive page size; it does not preallocate row capacity.
    pub page_size: u32,
}

/// Snapshot arrays own row references; each native row retains its actual SQLite data lease.
pub struct DriverSnapshot {
    rows: Buffer<QueryResult>,
    receiving: Shared<DataLease>,
    pagination: Option<PageBounds>,
}
impl DriverSnapshot {
    /// Count then select the requested page, retaining the original nontransactional order.
    pub async fn page(
        db: DatabaseConnection,
        params: DriverPageParams,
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
        let filter = Self::filter_sql(&params);
        let total: i64 = {
            let mut connection = db
                .get_sqlite_connection_pool()
                .acquire()
                .await
                .map_err(acquire)?;
            sqlx::query_with::<Sqlite, _>(
                sqlx::AssertSqlSafe(format!("SELECT COUNT(*) FROM driver{filter}")),
                Self::arguments(&params, receiving.budget())?,
            )
            .fetch_one(&mut *connection)
            .await
            .map_err(database)?
            .try_get(0)
            .map_err(database)?
        };
        let total =
            u64::try_from(total).map_err(|_| DbErr::Type("negative driver count".into()))?;
        let mut arguments = Self::arguments(&params, receiving.budget())?;
        arguments
            .add(i64::from(page_size))
            .map_err(sqlx::Error::Encode)
            .map_err(database)?;
        arguments
            .add(offset)
            .map_err(sqlx::Error::Encode)
            .map_err(database)?;
        let sql = format!("SELECT {COLUMNS} FROM driver{filter} ORDER BY id ASC LIMIT ? OFFSET ?");
        let mut rows = Buffer::default();
        Self::read_rows(&db, receiving.budget(), sql, arguments, &mut rows).await?;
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
    /// Capture all selected info rows in id-ascending order.
    pub async fn list(
        db: DatabaseConnection,
        receiving: &Shared<DataLease>,
    ) -> Result<Self, ReadError> {
        Self::sqlite(&db)?;
        let mut rows = Buffer::default();
        Self::read_rows(
            &db,
            receiving.budget(),
            format!("SELECT {COLUMNS} FROM driver ORDER BY id ASC"),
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
    /// Capture one info row without conflating absence with later decode failures.
    pub async fn detail(
        db: DatabaseConnection,
        id: i32,
        receiving: &Shared<DataLease>,
    ) -> Result<Option<Self>, ReadError> {
        Self::sqlite(&db)?;
        let owner = Shared::try_new(receiving.budget(), || {
            DataLease::from(ByteLease::new(receiving.budget().clone()))
        })
        .map_err(|_| ReadError::Capacity)?;
        let mut arguments = SqliteArguments::default();
        arguments
            .retain_data(&owner)
            .map_err(|_| ReadError::Capacity)?;
        owner
            .grow(std::mem::size_of::<i32>())
            .map_err(|_| ReadError::Capacity)?;
        arguments
            .add(id)
            .map_err(sqlx::Error::Encode)
            .map_err(database)?;
        let mut rows = Buffer::default();
        Self::read_rows(
            &db,
            receiving.budget(),
            format!("SELECT {COLUMNS} FROM driver WHERE id = ? LIMIT 1"),
            arguments,
            &mut rows,
        )
        .await?;
        Ok((!rows.is_empty()).then(|| Self {
            rows,
            receiving: receiving.clone(),
            pagination: None,
        }))
    }
    /// Borrow each selected row while its native data and receiving receipt remain live.
    pub fn rows(&self) -> impl ExactSizeIterator<Item = DriverRow<'_>> {
        self.rows.iter().map(move |row| DriverRow {
            row,
            receiving: &self.receiving,
        })
    }
    /// Return page metadata only for the paginated constructor.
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
                ctx: "driver receiving snapshot",
            }
            .into())
        }
    }
    fn filter_sql(params: &DriverPageParams) -> String {
        let mut sql = String::new();
        for (present, clause) in [
            (params.name.is_some(), "name LIKE ?"),
            (params.driver_type.is_some(), "driver_type LIKE ?"),
            (params.version.is_some(), "version = ?"),
            (params.sdk_version.is_some(), "sdk_version = ?"),
            (params.os_type.is_some(), "os_type = ?"),
            (params.os_arch.is_some(), "os_arch = ?"),
            (params.source.is_some(), "source = ?"),
        ] {
            if present {
                sql.push_str(if sql.is_empty() { " WHERE " } else { " AND " });
                sql.push_str(clause);
            }
        }
        sql
    }
    fn arguments(
        params: &DriverPageParams,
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
        arguments.reserve(9, 0);
        for (text, like) in [
            (params.name.as_ref(), true),
            (params.driver_type.as_ref(), true),
            (params.version.as_ref(), false),
            (params.sdk_version.as_ref(), false),
        ] {
            if let Some(text) = text {
                let bytes = text
                    .len()
                    .checked_add(if like { 2 } else { 0 })
                    .ok_or(ReadError::Capacity)?;
                owner.grow(bytes).map_err(|_| ReadError::Capacity)?;
                let mut value = String::new();
                value
                    .try_reserve_exact(bytes)
                    .map_err(|_| ReadError::Capacity)?;
                if value.capacity() != bytes {
                    return Err(ReadError::Capacity);
                }
                if like {
                    value.push('%');
                }
                value.push_str(text);
                if like {
                    value.push('%');
                }
                arguments
                    .add(value)
                    .map_err(sqlx::Error::Encode)
                    .map_err(database)?;
            }
        }
        for number in [
            params.os_type.map(|value| value as i16),
            params.os_arch.map(|value| value as i16),
            params.source.map(|value| value as i16),
        ]
        .into_iter()
        .flatten()
        {
            arguments
                .add(number)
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
                "driver snapshot did not produce exactly one completion".into(),
            )));
        }
        Ok(())
    }
}
