//! Capture bounded native SQLite rows before returning to a management receiver.

use futures_util::StreamExt;
use ng_gateway_runtime::{admission::ByteBudget, allocation::Buffer};
use sea_orm::{
    sqlx::{
        self, pool::PoolConnection, sqlite::SqliteArguments, Connection, Either, Executor,
        SqlSafeStr, Sqlite, SqliteConnection,
    },
    QueryResult,
};
use sqlx::Error as SqlxError;

/// One physical reader borrowed for a statement or for a complete page transaction.
pub(crate) struct ReadSnapshot<'c> {
    pub(crate) connection: &'c mut SqliteConnection,
    retire_connection: &'c mut bool,
}

impl ReadSnapshot<'_> {
    /// BEGIN DEFERRED establishes its read snapshot on the first SELECT.
    /// The transaction ends before any caller decodes or publishes the retained rows.
    pub(crate) async fn page<T, E>(
        mut connection: PoolConnection<Sqlite>,
        database: fn(SqlxError) -> E,
        read: impl AsyncFnOnce(&mut ReadSnapshot<'_>) -> Result<T, E>,
    ) -> Result<T, E> {
        let mut transaction = connection.begin().await.map_err(database)?;
        let mut retire = false;
        let result = read(&mut ReadSnapshot {
            connection: &mut transaction,
            retire_connection: &mut retire,
        })
        .await;
        let finished = if result.is_ok() {
            transaction.commit().await
        } else {
            transaction.rollback().await
        };
        if retire || finished.is_err() {
            connection.close().await.map_err(database)?;
        }
        finished.map_err(database)?;
        result
    }

    /// Capture a single statement for a non-paginated read under its original pool admission.
    pub(crate) async fn statement<T, E>(
        mut connection: PoolConnection<Sqlite>,
        database: fn(SqlxError) -> E,
        read: impl AsyncFnOnce(&mut ReadSnapshot<'_>) -> Result<T, E>,
    ) -> Result<T, E> {
        let mut retire = false;
        let result = read(&mut ReadSnapshot {
            connection: &mut connection,
            retire_connection: &mut retire,
        })
        .await;
        if retire {
            connection.close().await.map_err(database)?;
        }
        result
    }

    /// Drain the native result even when the response budget refuses the next row.
    pub(crate) async fn rows<E>(
        &mut self,
        original: &ByteBudget,
        sql: impl SqlSafeStr,
        arguments: SqliteArguments,
        capacity: fn() -> E,
        database: fn(SqlxError) -> E,
        protocol: &'static str,
    ) -> Result<Buffer<QueryResult>, E> {
        let mut rows = Buffer::default();
        let mut first_error = None;
        let mut completions = 0usize;
        let mut stream = self
            .connection
            .fetch_many(sqlx::query_with::<Sqlite, _>(sql, arguments));
        while let Some(result) = stream.next().await {
            match result {
                Ok(Either::Right(row)) if first_error.is_none() => {
                    if rows.len() == rows.capacity() {
                        let size = rows.capacity().checked_mul(2).map(|n| n.max(4));
                        if size.is_none_or(|n| rows.try_grow_capacity(original, n).is_err()) {
                            first_error = Some(capacity());
                        }
                    }
                    if first_error.is_none() && rows.try_push_with(|| row.into()).is_err() {
                        first_error = Some(capacity());
                    }
                }
                Ok(Either::Right(_)) => {}
                Ok(Either::Left(_)) => completions = completions.saturating_add(1),
                Err(error) if first_error.is_none() => first_error = Some(database(error)),
                Err(_) => {}
            }
        }
        if let Some(error) = first_error {
            return Err(error);
        }
        if completions != 1 {
            *self.retire_connection = true;
            return Err(database(SqlxError::Protocol(protocol.into())));
        }
        Ok(rows)
    }
}
