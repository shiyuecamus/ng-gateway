//! Complete historical-operation receiving on the original SQLite read boundary.
//!
//! These admitted reads keep distinct transaction and result owners. History
//! transfers its complete result receipt once; pooled by-ID reads return their
//! independent backing owner, and identity lookup retires its decoded graph.
//! Existing raw transaction/writer producers retain their separate responsibilities.

use sqlx::Error as SqlxError;
pub(super) mod decode;
pub(super) mod typed;

use super::{validate_identity, ControlError, SqliteControlHistoryReader, SqliteControlOperations};
use decode::Receiving;
use futures_util::StreamExt;
use ng_gateway_domain::domain::control::{
    ControlCapacity, ControlOperation, ControlOperationEvent,
};
use ng_gateway_models::identity::{BusinessKey, OperationId};
use ng_gateway_runtime::{
    admission::{ByteLease, DataLease},
    allocation::{BackingOwner, Buffer, Shared},
};
use sea_orm::{
    sqlx::{self, sqlite::SqliteArguments, Arguments, Either, Executor, Sqlite, SqliteConnection},
    ConnAcquireErr, DatabaseConnection, DatabaseConnectionType, DatabaseTransaction, DbErr,
    QueryResult, RuntimeErr,
};
use std::fmt::Arguments as FmtArguments;

// LIMIT 1 preserves the original fetch_optional native row cap while permitting
// the same-connection result/completion stream to finish before field decoding.
const OPERATION: &str = "SELECT * FROM control_operation WHERE operation_id=? LIMIT 1";
const IDENTITY: &str =
    "SELECT * FROM control_operation WHERE principal=? AND scope=? AND idempotency_key=? LIMIT 1";
const EVENTS: &str = "SELECT * FROM control_operation_event WHERE operation_id=? ORDER BY sequence";

impl SqliteControlOperations {
    /// Read the complete operation without querying events or transferring polling work.
    /// The caller owns the returned temporary receipt until it transfers or retires
    /// the actual result; no successful result backing is merged into `receiving` here.
    pub async fn read_operation(
        &self,
        operation_id: OperationId,
        receiving: &Shared<DataLease>,
    ) -> Result<Option<BackingOwner<ControlOperation, ByteLease>>, ControlError> {
        let db = &self.db;
        // The result lease precedes every partial value and survives its destruction.
        let mut output = ByteLease::new(receiving.budget().clone());
        let arguments = HistoryArguments::operation(operation_id, receiving)?;
        if matches!(&db.inner, DatabaseConnectionType::Disconnected) {
            return Err(DbErr::Conn(RuntimeErr::Internal(
                receiving
                    .format(format_args!("Disconnected"))
                    .map_err(|_| ControlError::ReceivingCapacity)?,
            ))
            .into());
        }
        if !matches!(
            &db.inner,
            DatabaseConnectionType::SqlxSqlitePoolConnection(_)
        ) {
            return Err(DbErr::BackendNotSupported {
                db: "non-SQLx SQLite",
                ctx: "complete control operation read",
            }
            .into());
        }
        let mut connection = db
            .get_sqlite_connection_pool()
            .acquire()
            .await
            .map_err(acquire)?;
        let row = arguments.one(&mut connection, OPERATION, receiving).await?;
        drop(connection);
        let Some(row) = row else {
            return Ok(None);
        };
        // This is the same full21-field decoder, binding limits and six trailing
        // StoredOperation checks used by admitted history, including terminal rows.
        let operation = Receiving::new(&mut output, receiving).operation(&row)?;
        drop(row);
        Ok(Some(BackingOwner::new(operation, output)))
    }

    /// Read a complete operation and then its complete ordered event history.
    /// The caller retains the original transaction's begin/commit boundary and
    /// keeps `receiving` through the returned data's final consumer.
    pub(super) async fn history(
        transaction: &DatabaseTransaction,
        operation_id: OperationId,
        receiving: &Shared<DataLease>,
    ) -> Result<Option<(ControlOperation, Vec<ControlOperationEvent>)>, ControlError> {
        // Result storage precedes all decoded values and retires after them on
        // error/cancellation. Native arguments and row references own other leases.
        let mut output = ByteLease::new(receiving.budget().clone());
        let arguments = HistoryArguments::operation(operation_id, receiving)?;
        let witness = receiving.clone();
        let row = transaction
            .with_sqlite_connection(move |connection| {
                Box::pin(async move { Ok(arguments.one(connection, OPERATION, &witness).await) })
            })
            .await??;
        let Some(row) = row else {
            return Ok(None);
        };
        // This includes the binding's two limits and the original trailing six
        // limits before even submitting the second query.
        let operation = Receiving::new(&mut output, receiving).operation(&row)?;
        drop(row);
        let arguments = HistoryArguments::operation(operation_id, receiving)?;
        let witness = receiving.clone();
        let rows = transaction
            .with_sqlite_connection(move |connection| {
                Box::pin(async move { Ok(arguments.events(connection, &witness).await) })
            })
            .await??;
        let events = Receiving::new(&mut output, receiving).events(rows)?;
        BackingOwner::new((operation, events), output)
            .transfer(receiving)
            .map(Some)
            .map_err(|_| ControlError::ReceivingCapacity)
    }

    /// Receive the complete authenticated identity row under its own temporary result lease.
    /// Validation preserves limits/principal/scope/key order; no history/event query is performed.
    pub(super) async fn find_by_identity(
        db: &DatabaseConnection,
        principal: &str,
        scope: &str,
        key: &BusinessKey,
        limits: &ControlCapacity,
        receiving: &Shared<DataLease>,
    ) -> Result<Option<BackingOwner<ControlOperation, ByteLease>>, ControlError> {
        received_identity_validation(principal, scope, key.as_ref(), limits, receiving)?;
        let mut output = ByteLease::new(receiving.budget().clone());
        let mut arguments = HistoryArguments::new(receiving)?;
        arguments.text(principal)?;
        arguments.text(scope)?;
        arguments.text(key.as_ref())?;
        if matches!(&db.inner, DatabaseConnectionType::Disconnected) {
            return Err(DbErr::Conn(RuntimeErr::Internal(
                receiving
                    .format(format_args!("Disconnected"))
                    .map_err(|_| ControlError::ReceivingCapacity)?,
            ))
            .into());
        }
        if !matches!(
            &db.inner,
            DatabaseConnectionType::SqlxSqlitePoolConnection(_)
        ) {
            return Err(DbErr::BackendNotSupported {
                db: "non-SQLx SQLite",
                ctx: "control history identity",
            }
            .into());
        }
        let mut connection = db
            .get_sqlite_connection_pool()
            .acquire()
            .await
            .map_err(acquire)?;
        let row = arguments.one(&mut connection, IDENTITY, receiving).await?;
        drop(connection);
        let Some(row) = row else {
            return Ok(None);
        };
        let operation = Receiving::new(&mut output, receiving).operation(&row)?;
        drop(row);
        Ok(Some(BackingOwner::new(operation, output)))
    }
}

impl SqliteControlHistoryReader {
    /// Resolve identity only after the original complete operation decode succeeds.
    /// Preserve validation order and the caller's separate later history transaction;
    /// no event query or mutable target reconstruction occurs in this lookup.
    pub(super) async fn retained_identity(
        &self,
        principal: &str,
        scope: &str,
        key: &BusinessKey,
        limits: &ControlCapacity,
        receiving: &Shared<DataLease>,
    ) -> Result<Option<OperationId>, ControlError> {
        let operation = SqliteControlOperations::find_by_identity(
            &self.db, principal, scope, key, limits, receiving,
        )
        .await?;
        Ok(operation.map(|operation| operation.operation_id))
    }
}

/// Pre-admit the closed original validator diagnostics without changing its first error.
pub(super) fn received_identity_validation(
    principal: &str,
    scope: &str,
    key: &str,
    limits: &ControlCapacity,
    receiving: &Shared<DataLease>,
) -> Result<(), ControlError> {
    const LIMIT: &str =
        "control limits must be positive, event bytes <= total bytes, and fit SQLite integers";
    let text = "idempotency key".len()
        + " must contain 1..=".len()
        + "256".len()
        + " UTF-8 bytes without control characters".len();
    let maximum = LIMIT.len().max(text);
    let peak = maximum
        .checked_mul(2)
        .and_then(|bytes| bytes.checked_add(maximum))
        .ok_or(ControlError::ReceivingCapacity)?;
    let mut work = receiving
        .budget()
        .reserve(peak)
        .ok_or(ControlError::ReceivingCapacity)?;
    match validate_identity(principal, scope, key, limits) {
        Ok(()) => Ok(()),
        Err(error) => {
            let bytes = match &error {
                ControlError::InvalidInput(text) => text.capacity(),
                _ => 0,
            };
            if !work.shrink_to(bytes) || receiving.merge(&mut work).is_err() {
                drop(error);
                return Err(ControlError::ReceivingCapacity);
            }
            Err(error)
        }
    }
}

/// Owned arguments retain their own original-domain receipt in the native consumer.
struct HistoryArguments {
    values: SqliteArguments,
    owner: Shared<DataLease>,
}
impl HistoryArguments {
    fn new(receiving: &Shared<DataLease>) -> Result<Self, ControlError> {
        let original = receiving.budget();
        let owner = Shared::try_new(original, || {
            DataLease::from(ByteLease::new(original.clone()))
        })
        .map_err(|_| ControlError::ReceivingCapacity)?;
        let mut values = SqliteArguments::default();
        values
            .retain_data(&owner)
            .map_err(|_| ControlError::ReceivingCapacity)?;
        Ok(Self { values, owner })
    }

    fn operation(id: OperationId, receiving: &Shared<DataLease>) -> Result<Self, ControlError> {
        let mut arguments = Self::new(receiving)?;
        arguments.display(format_args!("{id}"))?;
        Ok(arguments)
    }

    fn text(&mut self, text: &str) -> Result<(), ControlError> {
        self.display(format_args!("{text}"))
    }

    fn display(&mut self, arguments: FmtArguments<'_>) -> Result<(), ControlError> {
        let value = self
            .owner
            .format(arguments)
            .map_err(|_| ControlError::ReceivingCapacity)?;
        self.values
            .add(value)
            .map_err(SqlxError::Encode)
            .map_err(query)?;
        Ok(())
    }

    async fn one(
        self,
        connection: &mut SqliteConnection,
        sql: &'static str,
        receiving: &Shared<DataLease>,
    ) -> Result<Option<QueryResult>, ControlError> {
        let Self { values, owner } = self;
        let mut row = None;
        let mut first_error = None;
        let mut completions = 0usize;
        {
            let mut stream = connection.fetch_many(sqlx::query_with::<Sqlite, _>(sql, values));
            while let Some(item) = stream.next().await {
                match item {
                    Ok(Either::Right(value)) if row.is_none() && first_error.is_none() => {
                        row = Some(QueryResult::from(value));
                    }
                    Ok(Either::Right(_)) => {}
                    Ok(Either::Left(_)) => completions = completions.saturating_add(1),
                    Err(error) if first_error.is_none() => first_error = Some(query(error)),
                    Err(_) => {}
                }
            }
        }
        drop(owner);
        if let Some(error) = first_error {
            return Err(error);
        }
        completion(completions, receiving)?;
        Ok(row)
    }

    async fn events(
        self,
        connection: &mut SqliteConnection,
        receiving: &Shared<DataLease>,
    ) -> Result<Buffer<Option<QueryResult>>, ControlError> {
        let Self { values, owner } = self;
        let mut rows = Buffer::default();
        let mut first_error = None;
        let mut completions = 0usize;
        {
            let mut stream = connection.fetch_many(sqlx::query_with::<Sqlite, _>(EVENTS, values));
            while let Some(item) = stream.next().await {
                match item {
                    Ok(Either::Right(row)) if first_error.is_none() => {
                        if rows.len() == rows.capacity() {
                            let capacity = rows.capacity().checked_mul(2).map(|n| n.max(4));
                            if capacity.is_none_or(|capacity| {
                                rows.try_grow_capacity(receiving.budget(), capacity)
                                    .is_err()
                            }) {
                                first_error = Some(ControlError::ReceivingCapacity);
                            }
                        }
                        if first_error.is_none()
                            && rows.try_push_with(|| Some(QueryResult::from(row))).is_err()
                        {
                            first_error = Some(ControlError::ReceivingCapacity);
                        }
                    }
                    Ok(Either::Right(_)) => {}
                    Ok(Either::Left(_)) => completions = completions.saturating_add(1),
                    Err(error) if first_error.is_none() => first_error = Some(query(error)),
                    Err(_) => {}
                }
            }
        }
        drop(owner);
        if let Some(error) = first_error {
            return Err(error);
        }
        completion(completions, receiving)?;
        Ok(rows)
    }
}

fn completion(count: usize, receiving: &Shared<DataLease>) -> Result<(), ControlError> {
    if count == 1 {
        return Ok(());
    }
    Err(DbErr::Query(RuntimeErr::Internal(
        receiving
            .format(format_args!(
                "control history query did not produce exactly one native completion"
            ))
            .map_err(|_| ControlError::ReceivingCapacity)?,
    ))
    .into())
}
fn query(error: SqlxError) -> ControlError {
    DbErr::Query(RuntimeErr::SqlxError(error.into())).into()
}
fn acquire(error: SqlxError) -> ControlError {
    match error {
        SqlxError::PoolTimedOut => DbErr::ConnectionAcquire(ConnAcquireErr::Timeout),
        SqlxError::PoolClosed => DbErr::ConnectionAcquire(ConnAcquireErr::ConnectionClosed),
        other => DbErr::Conn(RuntimeErr::SqlxError(other.into())),
    }
    .into()
}

#[cfg(test)]
#[path = "../../../tests/unit/control_operation/history/baseline.rs"]
mod baseline;
#[cfg(test)]
#[path = "../../../tests/unit/control_operation/history/database.rs"]
mod fixture;
#[cfg(test)]
#[path = "../../../tests/unit/control_operation/history/native.rs"]
mod native_tests;
#[cfg(test)]
#[path = "../../../tests/unit/control_operation/history.rs"]
mod tests;

#[cfg(test)]
#[path = "../../../tests/unit/control_operation/history/read_operation.rs"]
mod read_operation_tests;

#[cfg(test)]
#[path = "../../../tests/unit/control_operation/history/replay.rs"]
mod replay_tests;

#[cfg(test)]
#[path = "../../../tests/unit/control_operation/history/registration.rs"]
mod registration_tests;

#[cfg(test)]
#[path = "../../../tests/unit/control_operation/history/identity.rs"]
mod identity_tests;
