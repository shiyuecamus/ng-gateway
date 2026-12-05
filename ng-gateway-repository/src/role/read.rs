//! Complete RoleInfo snapshots, preserving original nullable/decode stage order.
use crate::{
    native_text::{self, TextError},
    persistence::{
        integer_enum::{RoleType, Status},
        read_snapshot::ReadSnapshot,
    },
};
use ng_gateway_domain::{
    domain::role::RolePageQuery,
    error::storage::StorageError,
    ports::role::{RoleFields, RoleJsonError, RolePageBounds, RoleReadError, RoleRows},
};
use ng_gateway_runtime::{
    admission::{ByteBudget, ByteLease, DataLease},
    allocation::{Buffer, Shared},
};
use sea_orm::{
    sqlx::{self, sqlite::SqliteArguments, Arguments, Row, Sqlite},
    ConnAcquireErr, DatabaseConnection, DatabaseConnectionType, DbErr, QueryResult, RuntimeErr,
    TryGetError, TryGetable,
};
use serde_json::Value;
use sqlx::Error as SqlxError;
use std::mem;

const COLUMNS: &str =
    r#""id","name","code","sort","type","status","additional_info","created_at","updated_at""#;

/// Retain the original SeaORM storage category and cause.
fn storage(error: DbErr) -> RoleReadError {
    RoleReadError::Storage(StorageError::database(error))
}

impl From<TextError> for RoleReadError {
    fn from(error: TextError) -> Self {
        match error {
            TextError::Database(error) => Self::Storage(StorageError::database(error)),
            TextError::Capacity => Self::Capacity,
        }
    }
}

/// Preserve native query and field failures.
fn database(error: SqlxError) -> RoleReadError {
    storage(DbErr::Query(RuntimeErr::SqlxError(error.into())))
}

/// Keep the original acquisition failure classification.
fn acquire(error: SqlxError) -> RoleReadError {
    storage(match error {
        SqlxError::PoolTimedOut => DbErr::ConnectionAcquire(ConnAcquireErr::Timeout),
        SqlxError::PoolClosed => DbErr::ConnectionAcquire(ConnAcquireErr::ConnectionClosed),
        other => DbErr::Conn(RuntimeErr::SqlxError(other.into())),
    })
}

/// Attempt the original column decode while deferring required NULL.
fn deferred<T: TryGetable>(row: &QueryResult, column: &str) -> Result<Option<T>, RoleReadError> {
    match row.try_get_nullable("", column) {
        Ok(v) => Ok(Some(v)),
        Err(TryGetError::Null(_)) => Ok(None),
        Err(TryGetError::DbErr(error)) => Err(storage(error)),
    }
}

/// Resolve a required column after the original JSON and date decoding stages.
fn required<T>(value: Option<T>, column: &str) -> Result<T, RoleReadError> {
    value.ok_or_else(|| storage(DbErr::from(TryGetError::Null(format!("{column:?}")))))
}

/// Complete selected rows and their original receiving source.
pub(super) struct RoleSnapshot {
    rows: Buffer<QueryResult>,
    receiving: Shared<DataLease>,
    pagination: Option<RolePageBounds>,
}
impl RoleSnapshot {
    /// Count then fetch, preserving inclusive naive-UTC time bounds and created_at DESC.
    pub(super) async fn page(
        db: &DatabaseConnection,
        params: RolePageQuery,
        receiving: &Shared<DataLease>,
    ) -> Result<Self, RoleReadError> {
        let window = params.window;
        let page_size = window.page_size();
        Self::sqlite(db)?;
        let mut filter = String::new();
        for (present, clause) in [
            (params.name.is_some(), "name LIKE ?"),
            (params.status.is_some(), "status = ?"),
            (params.code.is_some(), "code LIKE ?"),
            (params.start_time.is_some(), "created_at >= ?"),
            (params.end_time.is_some(), "created_at <= ?"),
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
                    sqlx::AssertSqlSafe(format!("SELECT COUNT(*) FROM \"role\"{filter}")),
                    Self::arguments(&params, receiving.budget())?,
                )
                .fetch_one(&mut *snapshot.connection)
                .await
                .map_err(database)?
                .try_get(0)
                .map_err(database)?
            };
            let total = u64::try_from(total)
                .map_err(|_| storage(DbErr::Type("negative role count".into())))?;
            let mut arguments = Self::arguments(&params, receiving.budget())?;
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
                format!(
                "SELECT {COLUMNS} FROM \"role\"{filter} ORDER BY created_at DESC LIMIT ? OFFSET ?"
            ),
                arguments,
            )
            .await?;
            Ok((total, rows))
        })
        .await?;
        Ok(Self {
            rows,
            receiving: receiving.clone(),
            pagination: Some(RolePageBounds {
                total,
                pages: window.page_count(total)?,
                page: window.page(),
                page_size,
            }),
        })
    }
    /// Preserve the original absence of ORDER BY for list reads.
    pub(super) async fn list(
        db: &DatabaseConnection,
        receiving: &Shared<DataLease>,
    ) -> Result<Self, RoleReadError> {
        Self::sqlite(db)?;
        let mut rows = Buffer::default();
        Self::read_rows(
            db,
            receiving.budget(),
            format!("SELECT {COLUMNS} FROM \"role\""),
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
    /// Capture one row without decoding unrelated data on absence.
    pub(super) async fn detail(
        db: &DatabaseConnection,
        id: i32,
        receiving: &Shared<DataLease>,
    ) -> Result<Option<Self>, RoleReadError> {
        Self::sqlite(db)?;
        let mut rows = Buffer::default();
        Self::read_rows(
            db,
            receiving.budget(),
            format!("SELECT {COLUMNS} FROM \"role\" WHERE id=? LIMIT 1"),
            Self::identifier(id, receiving.budget())?,
            &mut rows,
        )
        .await?;
        Ok((!rows.is_empty()).then(|| Self {
            rows,
            receiving: receiving.clone(),
            pagination: None,
        }))
    }
    /// Decode all enabled canonical assignments; an empty result still means Some(empty).
    pub(super) async fn assigned(
        db: &DatabaseConnection,
        user_id: i32,
        receiving: &Shared<DataLease>,
    ) -> Result<Self, RoleReadError> {
        Self::sqlite(db)?;
        let mut rows = Buffer::default();
        let sql = format!(
            r#"SELECT {COLUMNS} FROM "role" WHERE status=0 AND id IN (SELECT to_id FROM relation WHERE from_id=? AND from_type='USER' AND to_type='ROLE' AND type='contains')"#
        );
        Self::read_rows(
            db,
            receiving.budget(),
            sql,
            Self::identifier(user_id, receiving.budget())?,
            &mut rows,
        )
        .await?;
        Ok(Self {
            rows,
            receiving: receiving.clone(),
            pagination: None,
        })
    }
    fn sqlite(db: &DatabaseConnection) -> Result<(), RoleReadError> {
        if matches!(
            &db.inner,
            DatabaseConnectionType::SqlxSqlitePoolConnection(_)
        ) {
            Ok(())
        } else {
            Err(storage(DbErr::BackendNotSupported {
                db: "non-SQLite",
                ctx: "role receiving snapshot",
            }))
        }
    }
    /// Retain the native parameter copy independently of the query waiter.
    fn identifier(id: i32, original: &ByteBudget) -> Result<SqliteArguments, RoleReadError> {
        let owner = Shared::try_new(original, || {
            DataLease::from(ByteLease::new(original.clone()))
        })
        .map_err(|_| RoleReadError::Capacity)?;
        let mut args = SqliteArguments::default();
        args.retain_data(&owner)
            .map_err(|_| RoleReadError::Capacity)?;
        owner
            .grow(mem::size_of::<i32>())
            .map_err(|_| RoleReadError::Capacity)?;
        args.add(id).map_err(SqlxError::Encode).map_err(database)?;
        Ok(args)
    }
    fn arguments(
        params: &RolePageQuery,
        original: &ByteBudget,
    ) -> Result<SqliteArguments, RoleReadError> {
        let owner = Shared::try_new(original, || {
            DataLease::from(ByteLease::new(original.clone()))
        })
        .map_err(|_| RoleReadError::Capacity)?;
        let mut args = SqliteArguments::default();
        args.retain_data(&owner)
            .map_err(|_| RoleReadError::Capacity)?;
        args.reserve(7, 0);
        fn like(
            args: &mut SqliteArguments,
            owner: &Shared<DataLease>,
            text: &str,
        ) -> Result<(), RoleReadError> {
            let n = text.len().checked_add(2).ok_or(RoleReadError::Capacity)?;
            owner.grow(n).map_err(|_| RoleReadError::Capacity)?;
            let mut value = String::new();
            value
                .try_reserve_exact(n)
                .map_err(|_| RoleReadError::Capacity)?;
            if value.capacity() != n {
                return Err(RoleReadError::Capacity);
            }
            value.push('%');
            value.push_str(text);
            value.push('%');
            args.add(value)
                .map_err(SqlxError::Encode)
                .map_err(database)?;
            Ok(())
        }
        if let Some(value) = &params.name {
            like(&mut args, &owner, value)?;
        }
        if let Some(value) = params.status {
            owner
                .grow(mem::size_of::<i32>())
                .map_err(|_| RoleReadError::Capacity)?;
            args.add(value)
                .map_err(SqlxError::Encode)
                .map_err(database)?;
        }
        if let Some(value) = &params.code {
            like(&mut args, &owner, value)?;
        }
        for value in [params.start_time, params.end_time].into_iter().flatten() {
            args.add(native_text::time_parameter(value, &owner)?)
                .map_err(SqlxError::Encode)
                .map_err(database)?;
        }
        Ok(args)
    }

    async fn read_rows(
        db: &DatabaseConnection,
        original: &ByteBudget,
        sql: String,
        arguments: SqliteArguments,
        rows: &mut Buffer<QueryResult>,
    ) -> Result<(), RoleReadError> {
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
    ) -> Result<Buffer<QueryResult>, RoleReadError> {
        snapshot
            .rows(
                original,
                sqlx::AssertSqlSafe(sql),
                arguments,
                || RoleReadError::Capacity,
                database,
                "role snapshot did not produce exactly one completion",
            )
            .await
    }

    /// Preserve the original prefix, admitted JSON, dates, and required-NULL order.
    fn fields<'a>(
        &self,
        row: &'a QueryResult,
        parse_json: &mut dyn FnMut(&[u8]) -> Result<Value, RoleJsonError>,
    ) -> Result<RoleFields<'a>, RoleReadError> {
        let id = deferred(row, "id")?;
        let name = native_text::text(row, "name")?;
        let code = native_text::text(row, "code")?;
        let sort = deferred(row, "sort")?;
        let role_type = deferred::<RoleType>(row, "type")?;
        let status = deferred::<Status>(row, "status")?;
        let additional_info = native_text::json(row, "additional_info")?
            .map(|bytes| {
                parse_json(bytes).map_err(|error| match error {
                    RoleJsonError::Capacity => RoleReadError::Capacity,
                    RoleJsonError::Decode(error) => {
                        RoleReadError::Storage(native_text::json_error("additional_info", error))
                    }
                })
            })
            .transpose()?;
        let created_at = native_text::date(row, "created_at", &self.receiving)?;
        let updated_at = native_text::date(row, "updated_at", &self.receiving)?;
        Ok(RoleFields {
            id: required(id, "id")?,
            name: required(name, "name")?,
            code: required(code, "code")?,
            sort,
            role_type: required(role_type, "type")?.into(),
            status: required(status, "status")?.into(),
            additional_info,
            created_at,
            updated_at,
        })
    }
}

impl RoleRows for RoleSnapshot {
    fn pagination(&self) -> Option<RolePageBounds> {
        self.pagination
    }

    fn fields_at(
        &self,
        index: usize,
        parse_json: &mut dyn FnMut(&[u8]) -> Result<Value, RoleJsonError>,
    ) -> Option<Result<RoleFields<'_>, RoleReadError>> {
        self.rows.get(index).map(|row| self.fields(row, parse_json))
    }
}
