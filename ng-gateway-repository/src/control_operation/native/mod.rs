//! Original-transaction SQLite parameters for the control audit leaf.

use super::{encoded_size, ControlError};
use chrono::{DateTime, Utc};
use futures_util::StreamExt;
use ng_gateway_models::control::binding::ControlBinding;
use ng_gateway_runtime::{
    admission::{ByteLease, DataLease},
    allocation::{BackingOwner, Buffer, Shared},
};
use sea_orm::{
    sqlx::{self, sqlite::SqliteArguments, Arguments, Either, Executor, Sqlite},
    ConnAcquireErr, DatabaseConnection, DatabaseConnectionType, DatabaseTransaction, DbErr,
    QueryResult, RuntimeErr,
};
use std::{fmt, mem::size_of};

/// Trusted literal SQL or an already-admitted original ORM statement.
/// Owned SQL transfers to the actual native argument token before callback submission.
enum AuditSql {
    Literal(&'static str),
    Owned(String),
}
impl AsRef<str> for AuditSql {
    fn as_ref(&self) -> &str {
        match self {
            Self::Literal(value) => value,
            Self::Owned(value) => value,
        }
    }
}

/// Native insert completion data; no transaction or replay policy is inferred from it.
pub(crate) struct InsertCompletion {
    /// Complete original RETURNING row, if that legal graph selects one.
    pub(crate) row: Option<QueryResult>,
    /// SQLite's original affected row count.
    pub(crate) affected: u64,
    /// Original SQLite native row id, before SeaORM's checked i32 conversion.
    pub(crate) last_id: i64,
}

/// Owned audit bindings retain their own receipt through the actual native consumer.
pub(crate) struct AuditArguments {
    arguments: SqliteArguments,
    owner: Shared<DataLease>,
    receiving: Shared<DataLease>,
}

impl AuditArguments {
    /// Attach one original-domain token before the first parameter is bound.
    pub(crate) fn new(receiving: &Shared<DataLease>) -> Result<Self, ControlError> {
        let original = receiving.budget();
        let owner = Shared::try_new(original, || {
            DataLease::from(ByteLease::new(original.clone()))
        })
        .map_err(|_| ControlError::ReceivingCapacity)?;
        let mut arguments = SqliteArguments::default();
        arguments
            .retain_data(&owner)
            .map_err(|_| ControlError::ReceivingCapacity)?;
        Ok(Self {
            arguments,
            owner,
            receiving: receiving.clone(),
        })
    }

    /// Copy text only after admitting its exact UTF-8 backing.
    pub(crate) fn text(&mut self, value: &str) -> Result<(), ControlError> {
        self.owner
            .grow(value.len())
            .map_err(|_| ControlError::ReceivingCapacity)?;
        let mut text = String::new();
        text.try_reserve_exact(value.len())
            .map_err(|_| ControlError::ReceivingCapacity)?;
        if text.capacity() != value.len() {
            return Err(ControlError::ReceivingCapacity);
        }
        text.push_str(value);
        self.arguments
            .add(text)
            .map_err(sqlx::Error::Encode)
            .map_err(execution)?;
        Ok(())
    }

    /// Transfer an admitted text backing into the real native parameter token without copying.
    pub(crate) fn retained(
        &mut self,
        value: BackingOwner<String, ByteLease>,
    ) -> Result<(), ControlError> {
        let text = value
            .transfer(&self.owner)
            .map_err(|_| ControlError::ReceivingCapacity)?;
        self.arguments
            .add(text)
            .map_err(sqlx::Error::Encode)
            .map_err(execution)?;
        Ok(())
    }

    /// Format a fixed domain identifier or enum after exact counting, without an interim String.
    pub(crate) fn display(&mut self, value: fmt::Arguments<'_>) -> Result<(), ControlError> {
        let text = self
            .owner
            .format(value)
            .map_err(|_| ControlError::ReceivingCapacity)?;
        self.arguments
            .add(text)
            .map_err(sqlx::Error::Encode)
            .map_err(execution)?;
        Ok(())
    }

    /// Bind the original SQL NULL without manufacturing an empty string.
    pub(crate) fn nullable_text(&mut self, value: Option<&str>) -> Result<(), ControlError> {
        match value {
            Some(value) => self.text(value),
            None => {
                self.arguments
                    .add(Option::<String>::None)
                    .map_err(sqlx::Error::Encode)
                    .map_err(execution)?;
                Ok(())
            }
        }
    }

    /// Admit SQLite's native 32-bit integer payload, including encoded i16 values.
    pub(crate) fn int(&mut self, value: i32) -> Result<(), ControlError> {
        self.owner
            .grow(size_of::<i32>())
            .map_err(|_| ControlError::ReceivingCapacity)?;
        self.arguments
            .add(value)
            .map_err(sqlx::Error::Encode)
            .map_err(execution)?;
        Ok(())
    }

    /// Bind a nullable 32-bit value without changing the original null semantics.
    pub(crate) fn nullable_int(&mut self, value: Option<i32>) -> Result<(), ControlError> {
        match value {
            Some(value) => self.int(value),
            None => {
                self.arguments
                    .add(Option::<i32>::None)
                    .map_err(sqlx::Error::Encode)
                    .map_err(execution)?;
                Ok(())
            }
        }
    }

    /// Admit SQLite's native 64-bit integer payload.
    pub(crate) fn long(&mut self, value: i64) -> Result<(), ControlError> {
        self.owner
            .grow(size_of::<i64>())
            .map_err(|_| ControlError::ReceivingCapacity)?;
        self.arguments
            .add(value)
            .map_err(sqlx::Error::Encode)
            .map_err(execution)?;
        Ok(())
    }

    /// Preserve the original nullable signed address parameters.
    pub(crate) fn nullable_long(&mut self, value: Option<i64>) -> Result<(), ControlError> {
        match value {
            Some(value) => self.long(value),
            None => {
                self.arguments
                    .add(Option::<i64>::None)
                    .map_err(sqlx::Error::Encode)
                    .map_err(execution)?;
                Ok(())
            }
        }
    }

    /// Bind the already normalized closed type with its original native field order.
    pub(crate) fn binding(
        &mut self,
        value: &ControlBinding,
        maximum: u64,
    ) -> Result<(), ControlError> {
        let bytes = usize::try_from(encoded_size(value, maximum)?)
            .map_err(|_| ControlError::ReceivingCapacity)?;
        let peak = bytes
            .checked_mul(2)
            .map(|n| n.max(128))
            .and_then(|n| n.checked_add(bytes))
            .ok_or(ControlError::ReceivingCapacity)?;
        let mut credit = self
            .owner
            .budget()
            .reserve(peak)
            .ok_or(ControlError::ReceivingCapacity)?;
        let text = serde_json::to_string(value)?;
        if !credit.shrink_to(text.capacity()) {
            drop(text);
            return Err(ControlError::ReceivingCapacity);
        }
        self.retained(BackingOwner::new(text, credit))
    }

    /// Read one trusted literal statement on the original writer through native EOF.
    pub(crate) async fn one(
        self,
        transaction: &DatabaseTransaction,
        sql: &'static str,
    ) -> Result<Option<QueryResult>, ControlError> {
        self.query_one(transaction, AuditSql::Literal(sql)).await
    }
    /// Transfer original ORM SQL to the same native parameter owner before its consumer starts.
    pub(crate) async fn one_owned(
        self,
        transaction: &DatabaseTransaction,
        sql: BackingOwner<String, ByteLease>,
    ) -> Result<Option<QueryResult>, ControlError> {
        let sql = sql
            .transfer(&self.owner)
            .map_err(|_| ControlError::ReceivingCapacity)?;
        self.query_one(transaction, AuditSql::Owned(sql)).await
    }
    /// Both concrete query forms preserve the original transaction and first query error.
    async fn query_one(
        self,
        transaction: &DatabaseTransaction,
        sql: AuditSql,
    ) -> Result<Option<QueryResult>, ControlError> {
        let Self {
            arguments,
            owner,
            receiving,
        } = self;
        let result = transaction
            .with_sqlite_connection(move |connection| {
                Box::pin(async move {
                    let mut stream = connection.fetch_many(sqlx::query_with::<Sqlite, _>(
                        sqlx::AssertSqlSafe(sql.as_ref()),
                        arguments,
                    ));
                    let mut row = None;
                    let mut first_error = None;
                    let mut completions = 0usize;
                    while let Some(item) = stream.next().await {
                        match item {
                            Ok(Either::Right(value)) if row.is_none() && first_error.is_none() => {
                                row = Some(QueryResult::from(value));
                            }
                            Ok(Either::Right(_)) => {}
                            Ok(Either::Left(_)) => completions = completions.saturating_add(1),
                            Err(error) if first_error.is_none() => {
                                first_error =
                                    Some(DbErr::Query(RuntimeErr::SqlxError(error.into())));
                            }
                            Err(_) => {}
                        }
                    }
                    drop(stream);
                    if let Some(error) = first_error {
                        return Err(error);
                    }
                    Ok((row, completions))
                })
            })
            .await;
        drop(owner);
        let (row, completions) = result?;
        if completions != 1 {
            return Err(ControlError::Database(DbErr::Query(RuntimeErr::Internal(
                receiving
                    .format(format_args!(
                        "control query did not produce exactly one native completion"
                    ))
                    .map_err(|_| ControlError::ReceivingCapacity)?,
            ))));
        }
        Ok(row)
    }

    /// Run the original pooled insert without introducing a writer transaction or rollback.
    pub(crate) async fn insert_owned(
        self,
        db: &DatabaseConnection,
        sql: BackingOwner<String, ByteLease>,
        returning: bool,
    ) -> Result<InsertCompletion, ControlError> {
        if !matches!(
            &db.inner,
            DatabaseConnectionType::SqlxSqlitePoolConnection(_)
        ) {
            return Err(DbErr::BackendNotSupported {
                db: "non-SQLite",
                ctx: "received Driver insert",
            }
            .into());
        }
        let sql = sql
            .transfer(&self.owner)
            .map_err(|_| ControlError::ReceivingCapacity)?;
        let mut connection = db
            .get_sqlite_connection_pool()
            .acquire()
            .await
            .map_err(|error| match error {
                sqlx::Error::PoolTimedOut => DbErr::ConnectionAcquire(ConnAcquireErr::Timeout),
                sqlx::Error::PoolClosed => {
                    DbErr::ConnectionAcquire(ConnAcquireErr::ConnectionClosed)
                }
                other => DbErr::Conn(RuntimeErr::SqlxError(other.into())),
            })?;
        let Self {
            arguments,
            owner,
            receiving,
        } = self;
        let mut first_error = None;
        let mut completions = 0usize;
        let mut result = InsertCompletion {
            row: None,
            affected: 0,
            last_id: 0,
        };
        {
            let mut stream = (&mut *connection).fetch_many(sqlx::query_with::<Sqlite, _>(
                sqlx::AssertSqlSafe(sql.as_str()),
                arguments,
            ));
            while let Some(item) = stream.next().await {
                match item {
                    Ok(Either::Right(row))
                        if returning && result.row.is_none() && first_error.is_none() =>
                    {
                        result.row = Some(row.into())
                    }
                    Ok(Either::Right(_)) => {}
                    Ok(Either::Left(done)) => {
                        completions = completions.saturating_add(1);
                        result.affected = done.rows_affected();
                        result.last_id = done.last_insert_rowid();
                    }
                    Err(error) if first_error.is_none() => {
                        first_error = Some(if returning {
                            DbErr::Query(RuntimeErr::SqlxError(error.into()))
                        } else {
                            execution(error)
                        })
                    }
                    Err(_) => {}
                }
            }
        }
        drop(owner);
        if let Some(error) = first_error {
            return Err(error.into());
        }
        if completions != 1 {
            return Err(DbErr::Query(RuntimeErr::Internal(
                receiving
                    .format(format_args!(
                        "Driver insert did not produce exactly one native completion"
                    ))
                    .map_err(|_| ControlError::ReceivingCapacity)?,
            ))
            .into());
        }
        Ok(result)
    }

    /// Receive every native row on the same writer and drain the original query through EOF.
    /// The array owns its original-domain storage; each SQLite row keeps its native data owner.
    pub(crate) async fn all(
        self,
        transaction: &DatabaseTransaction,
        sql: &'static str,
    ) -> Result<Buffer<QueryResult>, ControlError> {
        let Self {
            arguments,
            owner,
            receiving,
        } = self;
        let original = receiving.budget().clone();
        let result = transaction
            .with_sqlite_connection(move |connection| {
                Box::pin(async move {
                    let mut rows = Buffer::default();
                    let mut first_error = None;
                    let mut completions = 0usize;
                    let mut stream =
                        connection.fetch_many(sqlx::query_with::<Sqlite, _>(sql, arguments));
                    while let Some(item) = stream.next().await {
                        match item {
                            Ok(Either::Right(value)) if first_error.is_none() => {
                                if rows.len() == rows.capacity() {
                                    let capacity = rows.capacity().checked_mul(2).map(|n| n.max(4));
                                    if capacity.is_none_or(|n| {
                                        rows.try_grow_capacity(&original, n).is_err()
                                    }) {
                                        first_error = Some(ControlError::ReceivingCapacity);
                                    }
                                }
                                if first_error.is_none()
                                    && rows.try_push_with(|| QueryResult::from(value)).is_err()
                                {
                                    first_error = Some(ControlError::ReceivingCapacity);
                                }
                            }
                            Ok(Either::Right(_)) => {}
                            Ok(Either::Left(_)) => completions = completions.saturating_add(1),
                            Err(error) if first_error.is_none() => {
                                first_error = Some(ControlError::Database(DbErr::Query(
                                    RuntimeErr::SqlxError(error.into()),
                                )))
                            }
                            Err(_) => {}
                        }
                    }
                    drop(stream);
                    Ok((
                        match first_error {
                            Some(error) => Err(error),
                            None => Ok(rows),
                        },
                        completions,
                    ))
                })
            })
            .await;
        drop(owner);
        let (rows, completions) = result?;
        let rows = rows?;
        if completions != 1 {
            return Err(ControlError::Database(DbErr::Query(RuntimeErr::Internal(
                receiving
                    .format(format_args!(
                        "control query did not produce exactly one native completion"
                    ))
                    .map_err(|_| ControlError::ReceivingCapacity)?,
            ))));
        }
        Ok(rows)
    }

    /// Preserve chrono's original RFC3339 AutoSi/+00:00 bytes, counting before allocation.
    pub(crate) fn timestamp(&mut self, value: DateTime<Utc>) -> Result<(), ControlError> {
        let text = self.timestamp_text(value)?;
        self.arguments
            .add(text)
            .map_err(sqlx::Error::Encode)
            .map_err(execution)?;
        Ok(())
    }

    fn timestamp_text(&self, value: DateTime<Utc>) -> Result<String, ControlError> {
        struct Length(usize);
        impl fmt::Write for Length {
            fn write_str(&mut self, value: &str) -> fmt::Result {
                self.0 = self.0.checked_add(value.len()).ok_or(fmt::Error)?;
                Ok(())
            }
        }
        // chrono 0.4.45 write_rfc3339 documents this exact pattern. All stored
        // values are UTC and the original use_z=false emits +00:00. Naive
        // write_to avoids both offset.to_string and DelayedFormat::Display.
        let naive = value.naive_utc();
        let formatted = naive.format("%Y-%m-%dT%H:%M:%S%.f+00:00");
        let mut length = Length(0);
        formatted
            .write_to(&mut length)
            .map_err(|_| ControlError::ReceivingCapacity)?;
        self.owner
            .grow(length.0)
            .map_err(|_| ControlError::ReceivingCapacity)?;
        let mut text = String::new();
        text.try_reserve_exact(length.0)
            .map_err(|_| ControlError::ReceivingCapacity)?;
        if text.capacity() != length.0 {
            return Err(ControlError::ReceivingCapacity);
        }
        formatted
            .write_to(&mut text)
            .map_err(|_| ControlError::ReceivingCapacity)?;
        Ok(text)
    }

    /// Execute trusted literal SQL on the original writer through native EOF.
    pub(crate) async fn execute(
        self,
        transaction: &DatabaseTransaction,
        sql: &'static str,
    ) -> Result<u64, ControlError> {
        self.execute_sql(transaction, AuditSql::Literal(sql)).await
    }
    /// Native execution retains the already-admitted original ORM SQL through actual reset.
    pub(crate) async fn execute_owned(
        self,
        transaction: &DatabaseTransaction,
        sql: BackingOwner<String, ByteLease>,
    ) -> Result<u64, ControlError> {
        let sql = sql
            .transfer(&self.owner)
            .map_err(|_| ControlError::ReceivingCapacity)?;
        self.execute_sql(transaction, AuditSql::Owned(sql)).await
    }
    /// Preserve native execution categories for the two concrete SQL ownership forms.
    async fn execute_sql(
        self,
        transaction: &DatabaseTransaction,
        sql: AuditSql,
    ) -> Result<u64, ControlError> {
        let Self {
            arguments,
            owner,
            receiving,
        } = self;
        let result = transaction
            .with_sqlite_connection(move |connection| {
                Box::pin(async move {
                    let mut stream = connection.fetch_many(sqlx::query_with::<Sqlite, _>(
                        sqlx::AssertSqlSafe(sql.as_ref()),
                        arguments,
                    ));
                    let mut first_error = None;
                    let mut completions = 0usize;
                    let mut affected = 0;
                    while let Some(item) = stream.next().await {
                        match item {
                            Ok(Either::Left(done)) => {
                                completions = completions.saturating_add(1);
                                affected = done.rows_affected();
                            }
                            Ok(Either::Right(_)) => {}
                            Err(error) if first_error.is_none() => first_error = Some(error),
                            Err(_) => {}
                        }
                    }
                    drop(stream);
                    if let Some(error) = first_error {
                        return Err(execution(error));
                    }
                    Ok((affected, completions))
                })
            })
            .await;
        drop(owner);
        let (affected, completions) = result?;
        if completions != 1 {
            return Err(ControlError::Database(DbErr::Exec(RuntimeErr::Internal(
                receiving
                    .format(format_args!(
                        "control audit statement did not produce exactly one native completion"
                    ))
                    .map_err(|_| ControlError::ReceivingCapacity)?,
            ))));
        }
        Ok(affected)
    }
}

fn execution(error: sqlx::Error) -> DbErr {
    DbErr::Exec(RuntimeErr::SqlxError(error.into()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::NaiveDate;
    use ng_gateway_runtime::admission::ByteBudget;

    #[test]
    fn timestamp_bytes_match_original_rfc3339_for_calendar_and_fraction_edges(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let original = ByteBudget::try_new(64 * 1024)?;
        let receipt = Shared::try_new(&original, || {
            DataLease::from(ByteLease::new(original.clone()))
        })?;
        let args = AuditArguments::new(&receipt)?;
        for year in [-10_000, -1, 0, 2026, 10_000] {
            for nanos in [0, 123_000_000, 123_456_000, 123_456_789, 1_123_456_789] {
                let naive = NaiveDate::from_ymd_opt(year, 12, 31)
                    .and_then(|date| date.and_hms_nano_opt(23, 59, 59, nanos))
                    .ok_or("public calendar/leap-second fixture rejected")?;
                let value = DateTime::<Utc>::from_naive_utc_and_offset(naive, Utc);
                let expected = value.to_rfc3339();
                let text = args.timestamp_text(value)?;
                assert_eq!(text, expected, "year={year}, nanos={nanos}");
                assert_eq!(text.capacity(), text.len());
                drop(text);
            }
        }
        Ok(())
    }
}

#[cfg(test)]
#[path = "../../../tests/unit/control_operation/native.rs"]
mod native_tests;
