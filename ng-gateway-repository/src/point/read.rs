//! Complete point projections retain native rows, query text, and argument receipts.

use crate::persistence::{
    integer_enum::{
        AccessMode as StoredAccessMode, DataPointType as StoredDataPointType,
        DataType as StoredDataType,
    },
    point::StoredBound,
    read_snapshot::ReadSnapshot,
};
use ng_gateway_domain::{
    domain::{
        common::{SortOrder, SortParams},
        point::PointPageQuery,
    },
    enums::common::{AccessMode, DataPointType},
    error::storage::StorageError,
    ports::topology::{
        PointFields, PointRows, TopologyJsonDecoder, TopologyJsonError, TopologyPageBounds,
        TopologyReadError,
    },
};
use ng_gateway_models::{
    query::PageWindowError,
    value::{data_type::DataType, range::NumericBound},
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
use serde_json::{Error as JsonError, Value};
use sqlx::{error as sqlx_error, types::Json, Error as SqlxError};
use std::mem::size_of;

/// The complete original PointInfo projection in declaration order.
const SELECT: &str = "SELECT id,device_id,name,key,type,data_type,access_mode,unit,min_value,max_value,transform_data_type,transform_scale,transform_offset,transform_negate,driver_config FROM point";
/// The count uses the same filter and snapshot as the selected rows.
const COUNT: &str = "SELECT COUNT(*) FROM point";

/// Preserve native storage errors separately from capacity and invalid paging.
#[derive(Debug, thiserror::Error)]
pub(crate) enum ReadError {
    /// Original query, acquisition or field error.
    #[error(transparent)]
    Storage(#[from] StorageError),
    /// Actual receiving or native parameter backing exceeded the original domain.
    #[error("point receiving capacity exhausted")]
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

/// Keep SQLx query errors in the original storage category.
fn database(error: SqlxError) -> ReadError {
    DbErr::Query(RuntimeErr::SqlxError(error.into())).into()
}

/// Preserve acquisition failures without changing the pool error category.
fn acquire(error: SqlxError) -> ReadError {
    match error {
        SqlxError::PoolTimedOut => DbErr::ConnectionAcquire(ConnAcquireErr::Timeout),
        SqlxError::PoolClosed => DbErr::ConnectionAcquire(ConnAcquireErr::ConnectionClosed),
        other => DbErr::Conn(RuntimeErr::SqlxError(other.into())),
    }
    .into()
}

/// Reject unsupported row backends before borrowing selected SQLite data.
fn native(row: &QueryResult) -> Result<&SqliteRow, ReadError> {
    row.try_as_sqlite_row().ok_or_else(|| {
        DbErr::BackendNotSupported {
            db: "non-SQLite",
            ctx: "point receiving snapshot",
        }
        .into()
    })
}

/// Borrow text using the original Option<String> native type check.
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

/// Preserve immediate DbErr while deferring a required field's NULL.
fn deferred<T: TryGetable>(row: &QueryResult, column: &str) -> Result<Option<T>, ReadError> {
    match row.try_get_nullable("", column) {
        Ok(value) => Ok(Some(value)),
        Err(TryGetError::Null(_)) => Ok(None),
        Err(TryGetError::DbErr(error)) => Err(error.into()),
    }
}

/// Resolve a required NULL only after all original decoding attempts complete.
fn required<T>(value: Option<T>, column: &str) -> Result<T, ReadError> {
    value.ok_or_else(|| DbErr::from(TryGetError::Null(format!("{column:?}"))).into())
}

/// The first fourteen original field attempts, retaining required NULL until JSON.
struct PointPrefix<'a> {
    /// Point identity.
    pub id: Option<i32>,
    /// Owning device identity.
    pub device_id: Option<i32>,
    /// Borrowed point name.
    pub name: Option<&'a str>,
    /// Borrowed point key.
    pub key: Option<&'a str>,
    /// Original point type decoder result.
    pub r#type: Option<DataPointType>,
    /// Original data type decoder result.
    pub data_type: Option<DataType>,
    /// Original access mode decoder result.
    pub access_mode: Option<AccessMode>,
    /// Original nullable unit.
    pub unit: Option<&'a str>,
    /// Original nullable minimum.
    pub min_value: Option<NumericBound>,
    /// Original nullable maximum.
    pub max_value: Option<NumericBound>,
    /// Original nullable transform data type.
    pub transform_data_type: Option<DataType>,
    /// Original nullable transform scale.
    pub transform_scale: Option<f64>,
    /// Original nullable transform offset.
    pub transform_offset: Option<f64>,
    /// Original required transform negation flag.
    pub transform_negate: Option<bool>,
}

impl<'a> PointPrefix<'a> {
    /// Resolve required NULL in original field order after the final JSON attempt.
    fn finish(self, driver_config: Option<Value>) -> Result<PointFields<'a>, ReadError> {
        Ok(PointFields {
            id: required(self.id, "id")?,
            device_id: required(self.device_id, "device_id")?,
            name: required(self.name, "name")?,
            key: required(self.key, "key")?,
            r#type: required(self.r#type, "type")?,
            data_type: required(self.data_type, "data_type")?,
            access_mode: required(self.access_mode, "access_mode")?,
            unit: self.unit,
            min_value: self.min_value,
            max_value: self.max_value,
            transform_data_type: self.transform_data_type,
            transform_scale: self.transform_scale,
            transform_offset: self.transform_offset,
            transform_negate: required(self.transform_negate, "transform_negate")?,
            driver_config: required(driver_config, "driver_config")?,
        })
    }
}

/// Borrow one complete selected native row without exposing SQLx to Web.
struct PointRow<'a>(&'a QueryResult);

impl<'a> PointRow<'a> {
    /// Attempt all pre-JSON fields in the original derive's declaration order.
    fn prefix(&self) -> Result<PointPrefix<'a>, ReadError> {
        Ok(PointPrefix {
            id: deferred(self.0, "id")?,
            device_id: deferred(self.0, "device_id")?,
            name: text(self.0, "name")?,
            key: text(self.0, "key")?,
            r#type: deferred::<StoredDataPointType>(self.0, "type")?.map(Into::into),
            data_type: deferred::<StoredDataType>(self.0, "data_type")?.map(Into::into),
            access_mode: deferred::<StoredAccessMode>(self.0, "access_mode")?.map(Into::into),
            unit: text(self.0, "unit")?,
            min_value: self
                .0
                .try_get_nullable::<Option<StoredBound>>("", "min_value")
                .map_err(DbErr::from)?
                .map(Into::into),
            max_value: self
                .0
                .try_get_nullable::<Option<StoredBound>>("", "max_value")
                .map_err(DbErr::from)?
                .map(Into::into),
            transform_data_type: self
                .0
                .try_get_nullable::<Option<StoredDataType>>("", "transform_data_type")
                .map_err(DbErr::from)?
                .map(Into::into),
            transform_scale: self
                .0
                .try_get_nullable("", "transform_scale")
                .map_err(DbErr::from)?,
            transform_offset: self
                .0
                .try_get_nullable("", "transform_offset")
                .map_err(DbErr::from)?,
            transform_negate: deferred(self.0, "transform_negate")?,
        })
    }

    /// Borrow final-field JSON after its native SQL type check; SQL NULL stays deferred.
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

    /// Keep full-slice serde diagnostics under the original SQL column error.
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

/// One owned SQL String is destroyed before its exact local backing receipt.
struct PointSql {
    /// Application-owned SQL storage borrowed by the active fetch stream.
    text: String,
    /// Declared after text so its actual backing retires before admission.
    _credit: ByteLease,
}

impl PointSql {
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

    /// Build only the fixed whitelist/filter syntax, keeping all caller values bound.
    fn page(
        original: &ByteBudget,
        params: &PointPageQuery,
        count: bool,
    ) -> Result<Self, ReadError> {
        let prefix = if count { COUNT } else { SELECT };
        let filters = [
            (params.name.is_some(), "name LIKE ?"),
            (params.key.is_some(), "key = ?"),
            (params.device_id.is_some(), "device_id = ?"),
            (params.r#type.is_some(), "type = ?"),
            (params.data_type.is_some(), "data_type = ?"),
            (params.access_mode.is_some(), "access_mode = ?"),
        ];
        let order = Self::order(&params.sort);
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
        if !count {
            bytes = bytes
                .checked_add(" ORDER BY ".len())
                .and_then(|n| n.checked_add(order.len()))
                .and_then(|n| n.checked_add(" LIMIT ? OFFSET ?".len()))
                .ok_or(ReadError::Capacity)?;
        }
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
        if !count {
            sql.text.push_str(" ORDER BY ");
            sql.text.push_str(order);
            sql.text.push_str(" LIMIT ? OFFSET ?");
        }
        Ok(sql)
    }

    /// Preserve the original whitelist, ascending id tie and unknown/default id DESC.
    fn order(sort: &SortParams) -> &'static str {
        match (
            sort.sort_by.as_deref(),
            sort.sort_order == Some(SortOrder::Desc),
        ) {
            (Some("name"), false) => "name ASC, id ASC",
            (Some("name"), true) => "name DESC, id ASC",
            (Some("id"), false) => "id ASC, id ASC",
            (Some("id"), true) => "id DESC, id ASC",
            _ => "id DESC",
        }
    }
}

/// Complete native rows and admitted reference storage for the three Info reads.
pub(crate) struct PointSnapshot {
    /// Complete native rows and their admitted reference backing.
    rows: Buffer<QueryResult>,
    /// Fixed page metadata, present only for the page query.
    pagination: Option<TopologyPageBounds>,
}

impl PointSnapshot {
    /// Capture the count and filtered rows in one read transaction.
    pub(crate) async fn page(
        db: DatabaseConnection,
        params: PointPageQuery,
        receiving: &Shared<DataLease>,
    ) -> Result<Self, ReadError> {
        let window = params.window;
        let page_size = window.page_size();
        Self::sqlite(&db)?;
        let original = receiving.budget();
        let connection = db
            .get_sqlite_connection_pool()
            .acquire()
            .await
            .map_err(acquire)?;
        let (total, rows) = ReadSnapshot::page(connection, database, async |snapshot| {
            let total = {
                let sql = PointSql::page(original, &params, true)?;
                let arguments = Self::arguments(&params, None, original)?;
                let rows = Self::select_rows(snapshot, original, sql, arguments).await?;
                if rows.len() != 1 {
                    return Err(database(SqlxError::Protocol(
                        "point count snapshot is not singular".into(),
                    )));
                }
                let row = rows.first().ok_or_else(|| {
                    database(SqlxError::Protocol(
                        "point count snapshot lost its row".into(),
                    ))
                })?;
                let count: i64 = row.try_get_by_index(0)?;
                u64::try_from(count).map_err(|_| DbErr::Type("negative point count".into()))?
            };
            let sql = PointSql::page(original, &params, false)?;
            let arguments = Self::arguments(
                &params,
                Some((i64::from(page_size), window.offset())),
                original,
            )?;
            let rows = Self::select_rows(snapshot, original, sql, arguments).await?;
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

    /// Preserve the complete original list in id ASC order.
    pub(crate) async fn list(
        db: DatabaseConnection,
        receiving: &Shared<DataLease>,
    ) -> Result<Self, ReadError> {
        Self::sqlite(&db)?;
        let original = receiving.budget();
        let sql = PointSql::selected(original, " ORDER BY id ASC")?;
        let owner = Self::argument_owner(original)?;
        let mut arguments = SqliteArguments::default();
        arguments
            .retain_data(&owner)
            .map_err(|_| ReadError::Capacity)?;
        let rows = Self::read_rows(&db, original, sql, arguments).await?;
        Ok(Self {
            rows,
            pagination: None,
        })
    }

    /// Distinguish an absent id from a persisted field failure decoded by Web later.
    pub(crate) async fn detail(
        db: DatabaseConnection,
        id: i32,
        receiving: &Shared<DataLease>,
    ) -> Result<Option<Self>, ReadError> {
        Self::sqlite(&db)?;
        let original = receiving.budget();
        let sql = PointSql::selected(original, " WHERE id = ? LIMIT 1")?;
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
            .map_err(SqlxError::Encode)
            .map_err(database)?;
        let rows = Self::read_rows(&db, original, sql, arguments).await?;
        Ok((!rows.is_empty()).then_some(Self {
            rows,
            pagination: None,
        }))
    }

    /// Create a native argument receipt in the actual original receiving domain.
    fn argument_owner(original: &ByteBudget) -> Result<Shared<DataLease>, ReadError> {
        Shared::try_new(original, || {
            DataLease::from(ByteLease::new(original.clone()))
        })
        .map_err(|_| ReadError::Capacity)
    }

    /// Own every selected SQL parameter before passing it to the native worker.
    fn arguments(
        params: &PointPageQuery,
        paging: Option<(i64, i64)>,
        original: &ByteBudget,
    ) -> Result<SqliteArguments, ReadError> {
        let owner = Self::argument_owner(original)?;
        let mut arguments = SqliteArguments::default();
        arguments
            .retain_data(&owner)
            .map_err(|_| ReadError::Capacity)?;
        arguments.reserve(8, 0);
        for (text, fuzzy) in [
            (params.name.as_deref(), true),
            (params.key.as_deref(), false),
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
                    .map_err(SqlxError::Encode)
                    .map_err(database)?;
            }
        }
        for value in [
            params.device_id,
            params.r#type,
            params.data_type,
            params.access_mode,
        ]
        .into_iter()
        .flatten()
        {
            owner
                .grow(size_of::<i32>())
                .map_err(|_| ReadError::Capacity)?;
            arguments
                .add(value)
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
            Err(DbErr::BackendNotSupported {
                db: "non-SQLite",
                ctx: "point receiving snapshot",
            }
            .into())
        }
    }

    /// Drain every result and completion before exposing native rows for field decoding.
    async fn read_rows(
        db: &DatabaseConnection,
        original: &ByteBudget,
        sql: PointSql,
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
        sql: PointSql,
        arguments: SqliteArguments,
    ) -> Result<Buffer<QueryResult>, ReadError> {
        snapshot
            .rows(
                original,
                sqlx::AssertSqlSafe(sql.text.as_str()),
                arguments,
                || ReadError::Capacity,
                database,
                "point snapshot did not produce exactly one completion",
            )
            .await
    }
}

impl PointRows for PointSnapshot {
    fn pagination(&self) -> Option<TopologyPageBounds> {
        self.pagination
    }

    fn fields_at(
        &self,
        index: usize,
        decode: &mut TopologyJsonDecoder<'_>,
    ) -> Option<Result<PointFields<'_>, TopologyReadError>> {
        let row = PointRow(self.rows.get(index)?);
        Some((|| {
            let prefix = row.prefix()?;
            let config =
                row.driver_json()?
                    .map(decode)
                    .transpose()
                    .map_err(|error| match error {
                        TopologyJsonError::Capacity => TopologyReadError::Capacity,
                        TopologyJsonError::Decode(error) => PointRow::json_error(error).into(),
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
