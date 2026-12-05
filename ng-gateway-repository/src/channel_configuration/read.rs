//! Full channel activation reads preserve native field and validation precedence.

use super::ConfigurationError;
use crate::{
    native_text::{self, TextError},
    persistence::{channel_configuration::Model, configuration_state::ConfigurationState},
};
use futures_util::StreamExt;
use ng_gateway_domain::error::{storage::StorageError, StorageResult};
use ng_gateway_runtime::{
    admission::{ByteLease, DataLease},
    allocation::{BackingOwner, Shared},
};
use sea_orm::{
    sqlx::{self, sqlite::SqliteArguments, Arguments, Either, Executor, Sqlite},
    ConnAcquireErr, DatabaseConnection, DatabaseConnectionType, DbErr, QueryResult, RuntimeErr,
    TryGetError, TryGetable,
};
use sqlx::Error as SqlxError;
use std::mem;

/// Original configuration failures remain distinct from original-domain capacity refusal.
#[derive(Debug, thiserror::Error)]
pub enum ReadError {
    /// Preserve complete native query/field/validation failures.
    #[error(transparent)]
    Configuration(#[from] ConfigurationError),
    /// Preserve any non-database storage failure from the concrete native adapter.
    #[error(transparent)]
    Storage(StorageError),
    /// Parameter or returned-model backing could not enter its original domain.
    #[error("channel configuration receiving capacity exhausted")]
    Capacity,
}
impl From<DbErr> for ReadError {
    fn from(error: DbErr) -> Self {
        ConfigurationError::from(error).into()
    }
}
impl From<TextError> for ReadError {
    fn from(error: TextError) -> Self {
        match error {
            TextError::Database(error) => error.into(),
            TextError::Capacity => Self::Capacity,
        }
    }
}
/// Keep SQLx query failures in the unchanged native query category.
fn query(error: SqlxError) -> ReadError {
    DbErr::Query(RuntimeErr::SqlxError(error.into())).into()
}
/// Match SeaORM's original pool acquisition categories.
fn acquire(error: SqlxError) -> ReadError {
    match error {
        SqlxError::PoolTimedOut => DbErr::ConnectionAcquire(ConnAcquireErr::Timeout),
        SqlxError::PoolClosed => DbErr::ConnectionAcquire(ConnAcquireErr::ConnectionClosed),
        other => DbErr::Conn(RuntimeErr::SqlxError(other.into())),
    }
    .into()
}
/// Defer required SQL NULL exactly as the native generated FromQueryResult does.
fn deferred<T: TryGetable>(row: &QueryResult, column: &str) -> Result<Option<T>, ReadError> {
    match row.try_get_nullable("", column) {
        Ok(value) => Ok(Some(value)),
        Err(TryGetError::Null(_)) => Ok(None),
        Err(TryGetError::DbErr(error)) => Err(error.into()),
    }
}
/// Resolve NULL only after every original field decoder has completed.
fn required<T>(value: Option<T>, column: &str) -> Result<T, ReadError> {
    value.ok_or_else(|| DbErr::from(TryGetError::Null(format!("{column:?}"))).into())
}
/// Fund the native ActiveEnum String and its input-bearing Type diagnostic before decoding.
fn state(
    row: &QueryResult,
    receiving: &Shared<DataLease>,
) -> Result<Option<ConfigurationState>, ReadError> {
    let text = native_text::text(row, "state")?;
    let length = text.map_or(0, str::len);
    let message = length
        .checked_add("unexpected value for ConfigurationState enum: ".len())
        .ok_or(ReadError::Capacity)?;
    let peak = message
        .checked_mul(2)
        .map(|n| n.max(8))
        .and_then(|n| n.checked_add(message))
        .and_then(|n| n.checked_add(length))
        .ok_or(ReadError::Capacity)?;
    let mut work = receiving
        .budget()
        .reserve(peak)
        .ok_or(ReadError::Capacity)?;
    match deferred::<ConfigurationState>(row, "state") {
        Ok(value) => Ok(value),
        Err(error) => {
            let retained = match &error {
                ReadError::Configuration(ConfigurationError::Database(DbErr::Type(text))) => {
                    text.capacity()
                }
                _ => 0,
            };
            if !work.shrink_to(retained) || receiving.merge(&mut work).is_err() {
                drop(error);
                return Err(ReadError::Capacity);
            }
            Err(error)
        }
    }
}
/// Decode all six fields, then call the unchanged full-model validation.
fn receive(
    row: &QueryResult,
    receiving: &Shared<DataLease>,
) -> Result<BackingOwner<Model, ByteLease>, ReadError> {
    let mut output = ByteLease::new(receiving.budget().clone());
    let channel_id = deferred::<i32>(row, "channel_id")?;
    let desired_revision = deferred::<i64>(row, "desired_revision")?;
    let applied_revision = row.try_get::<Option<i64>>("", "applied_revision")?;
    let state = state(row, receiving)?;
    let last_error = native_text::text(row, "last_error")?;
    let updated_at = native_text::date(row, "updated_at", receiving)?;
    let value = Model {
        channel_id: required(channel_id, "channel_id")?,
        desired_revision: required(desired_revision, "desired_revision")?,
        applied_revision,
        state: required(state, "state")?,
        last_error: last_error
            .map(|text| native_text::copy(text, &mut output))
            .transpose()?,
        updated_at: required(updated_at, "updated_at")?,
    };
    // Every validate error is one unchanged fixed literal of at most 76 bytes.
    let mut work = receiving.budget().reserve(128).ok_or(ReadError::Capacity)?;
    if let Err(error) = value.validate() {
        let retained = match &error {
            DbErr::Type(text) => text.capacity(),
            _ => 0,
        };
        if !work.shrink_to(retained) || receiving.merge(&mut work).is_err() {
            drop(error);
            return Err(ReadError::Capacity);
        }
        return Err(error.into());
    }
    Ok(BackingOwner::new(value, output))
}

/// Complete retained activation evidence from one validated SQLite row.
pub struct ActivationEvidence(BackingOwner<Model, ByteLease>);

impl ActivationEvidence {
    /// Check the current status, desired revision and applied revision in dispatch order.
    pub fn active_at(&self, revision: u64) -> StorageResult<bool> {
        Ok(self.0.state == ConfigurationState::Active
            && self
                .0
                .desired_revision_value()
                .map_err(StorageError::database)?
                == revision
            && self
                .0
                .applied_revision_value()
                .map_err(StorageError::database)?
                == Some(revision))
    }

    #[cfg(test)]
    pub(crate) fn model(&self) -> &Model {
        &self.0
    }
}

/// Read activation evidence from the SQLite pool of an installed repository.
pub struct SqliteChannelActivationReader {
    db: DatabaseConnection,
}

impl SqliteChannelActivationReader {
    pub(crate) fn new(db: DatabaseConnection) -> Self {
        Self { db }
    }

    /// Receive every persisted field before exposing dispatch evidence.
    pub async fn read(
        &self,
        channel_id: i32,
        receiving: &Shared<DataLease>,
    ) -> Result<Option<ActivationEvidence>, ReadError> {
        let db = &self.db;
        if !matches!(
            &db.inner,
            DatabaseConnectionType::SqlxSqlitePoolConnection(_)
        ) {
            return Err(DbErr::BackendNotSupported {
                db: "non-SQLite",
                ctx: "channel configuration receiving",
            }
            .into());
        }
        let original = receiving.budget();
        let owner = Shared::try_new(original, || {
            DataLease::from(ByteLease::new(original.clone()))
        })
        .map_err(|_| ReadError::Capacity)?;
        let mut arguments = SqliteArguments::default();
        arguments
            .retain_data(&owner)
            .map_err(|_| ReadError::Capacity)?;
        owner
            .grow(mem::size_of::<i32>())
            .map_err(|_| ReadError::Capacity)?;
        arguments
            .add(channel_id)
            .map_err(SqlxError::Encode)
            .map_err(query)?;
        let mut connection = db
            .get_sqlite_connection_pool()
            .acquire()
            .await
            .map_err(acquire)?;
        let mut row = None;
        let mut first_error = None;
        let mut completions = 0usize;
        {
            let mut stream = (&mut *connection).fetch_many(sqlx::query_with::<Sqlite, _>("SELECT channel_id,desired_revision,applied_revision,state,last_error,updated_at FROM channel_configuration WHERE channel_id = ? LIMIT 1", arguments));
            while let Some(result) = stream.next().await {
                match result {
                    Ok(Either::Right(value)) if row.is_none() && first_error.is_none() => {
                        row = Some(QueryResult::from(value))
                    }
                    Ok(Either::Right(_)) => {}
                    Ok(Either::Left(_)) => completions = completions.saturating_add(1),
                    Err(error) if first_error.is_none() => first_error = Some(query(error)),
                    Err(_) => {}
                }
            }
        }
        if let Some(error) = first_error {
            return Err(error);
        }
        if completions != 1 {
            connection.close().await.map_err(query)?;
            return Err(DbErr::Query(RuntimeErr::Internal(
                "channel configuration query did not produce exactly one completion".into(),
            ))
            .into());
        }
        row.as_ref()
            .map(|row| receive(row, receiving).map(ActivationEvidence))
            .transpose()
    }
}
