//! Transaction-friendly desired/applied channel configuration state.

use uuid::Uuid;
mod activation;

/// Complete original-domain read receiving, separate from transactional mutations.
pub mod read;
mod restoration;
mod write_change;

use crate::{
    persistence::{
        channel_configuration::{ActiveModel, Column, Entity, Model},
        configuration_state::ConfigurationState,
    },
    writer::SqliteWriter,
};
use chrono::Utc;
use ng_gateway_domain::{
    domain::configuration::{ConfigurationState as DomainState, MAX_ACTIVATION_ERROR_BYTES},
    error::{storage::StorageError, NGError},
};
use sea_orm::{
    sea_query::Expr, ActiveModelTrait, ActiveValue::Set, ColumnTrait, ConnectionTrait,
    DatabaseConnection, DbErr, EntityTrait, QueryFilter, QueryOrder, UpdateMany,
};
use std::{collections::BTreeSet, sync::Arc};
use thiserror::Error;

/// Explicit failure of a persisted configuration operation.
#[derive(Debug, Error)]
pub enum ConfigurationError {
    /// A real database or returned-row validation error.
    #[error(transparent)]
    Database(#[from] DbErr),
    /// No configuration row exists for this channel; callers must not invent one.
    #[error("configuration state missing for channel {channel_id}")]
    Missing { channel_id: i32 },
    /// Another desired revision superseded this operation.
    #[error("channel {channel_id} desired revision changed: expected {expected}, actual {actual}")]
    Conflict {
        channel_id: i32,
        expected: u64,
        actual: u64,
    },
    /// A caller attempted to complete a transition that was never started.
    #[error("channel {channel_id} cannot transition from {current:?} to {requested:?} at revision {revision}")]
    InvalidTransition {
        channel_id: i32,
        revision: u64,
        current: DomainState,
        requested: DomainState,
    },
    /// The revision cannot be represented in the positive SQLite integer domain.
    #[error("configuration revision {0} must fit a positive signed 64-bit integer")]
    InvalidRevision(u64),
    /// A revision can never wrap or reuse an old generation.
    #[error("configuration revision exhausted for channel {channel_id}")]
    RevisionExhausted { channel_id: i32 },
    /// Failed state requires an actionable bounded diagnostic.
    #[error(
        "activation error must contain 1..={MAX_ACTIVATION_ERROR_BYTES} UTF-8 bytes after trimming"
    )]
    InvalidDiagnostic,
    /// Returning the exact mutated row is mandatory for the CAS contract.
    #[error("configuration CAS requires UPDATE RETURNING support")]
    ReturningUnavailable,
}

impl From<ConfigurationError> for NGError {
    fn from(error: ConfigurationError) -> Self {
        match error {
            ConfigurationError::Conflict { .. } => Self::ConfigurationConflict(error.to_string()),
            ConfigurationError::Database(error) => StorageError::database(error).into(),
            other => Self::ConfigurationError(other.to_string()),
        }
    }
}

/// Persistent revision operations always use the caller's connection or transaction.
pub(crate) struct ChannelConfigurationRepository;

pub(crate) struct SqliteChannelConfiguration {
    db: DatabaseConnection,
    writer: Arc<SqliteWriter>,
    boot: Uuid,
}

impl SqliteChannelConfiguration {
    pub(crate) fn new(db: DatabaseConnection, writer: Arc<SqliteWriter>) -> Self {
        Self {
            db,
            writer,
            boot: Uuid::new_v4(),
        }
    }
}

impl ChannelConfigurationRepository {
    /// Invalidate a previous process's runtime status while preserving applied history.
    pub async fn mark_pending<C: ConnectionTrait>(
        db: &C,
        channel_id: i32,
        expected_desired: u64,
    ) -> Result<Model, ConfigurationError> {
        transition(
            db,
            channel_id,
            expected_desired,
            ConfigurationState::Pending,
            None,
            None,
        )
        .await
    }
    /// Read an optional row without defaulting missing activation evidence.
    pub async fn get<C: ConnectionTrait>(
        db: &C,
        channel_id: i32,
    ) -> Result<Option<Model>, ConfigurationError> {
        let row = Entity::find_by_id(channel_id).one(db).await?;
        if let Some(model) = &row {
            model.validate()?;
        }
        Ok(row)
    }

    /// Read the requested rows in channel order; absent IDs remain absent.
    pub async fn list<C: ConnectionTrait>(
        db: &C,
        channel_ids: &[i32],
    ) -> Result<Vec<Model>, ConfigurationError> {
        if channel_ids.is_empty() {
            return Ok(Vec::new());
        }
        let identifiers = channel_ids
            .iter()
            .copied()
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect::<Vec<_>>();
        let mut rows = Vec::with_capacity(identifiers.len());
        // Stay below SQLite's baseline parameter limit, including older builds.
        for chunk in identifiers.chunks(500) {
            rows.extend(
                Entity::find()
                    .filter(Column::ChannelId.is_in(chunk.iter().copied()))
                    .order_by_asc(Column::ChannelId)
                    .all(db)
                    .await?,
            );
        }
        for row in &rows {
            row.validate()?;
        }
        Ok(rows)
    }

    /// Create initial pending evidence inside the channel creation transaction.
    pub async fn insert_initial<C: ConnectionTrait>(
        db: &C,
        channel_id: i32,
    ) -> Result<Model, ConfigurationError> {
        let row = ActiveModel {
            channel_id: Set(channel_id),
            desired_revision: Set(1),
            applied_revision: Set(None),
            state: Set(ConfigurationState::Pending),
            last_error: Set(None),
            updated_at: Set(Utc::now()),
        }
        .insert(db)
        .await?;
        row.validate()?;
        Ok(row)
    }

    /// Advance exactly the revision read by the caller, preserving applied history.
    pub async fn advance<C: ConnectionTrait>(
        db: &C,
        channel_id: i32,
        expected_desired: u64,
    ) -> Result<Model, ConfigurationError> {
        let expected = db_revision(expected_desired)?;
        let desired = expected
            .checked_add(1)
            .ok_or(ConfigurationError::RevisionExhausted { channel_id })?;
        let update = conditional_update(channel_id, expected)
            .col_expr(Column::DesiredRevision, Expr::value(desired))
            .col_expr(Column::State, Expr::value(ConfigurationState::Pending))
            .col_expr(Column::LastError, Expr::value(Option::<String>::None))
            .col_expr(Column::UpdatedAt, Expr::value(Utc::now()));
        finish_update(
            db,
            update,
            channel_id,
            expected_desired,
            ConfigurationState::Pending,
        )
        .await
    }

    /// Record runtime activation/recovery against the exact committed desired revision.
    /// Same-revision activators must be serialized by the gateway's channel owner.
    pub async fn mark_activating<C: ConnectionTrait>(
        db: &C,
        channel_id: i32,
        expected_desired: u64,
    ) -> Result<Model, ConfigurationError> {
        transition(
            db,
            channel_id,
            expected_desired,
            ConfigurationState::Activating,
            None,
            None,
        )
        .await
    }

    /// Record successful installation; stale attempts cannot overwrite a new desire.
    pub async fn mark_active<C: ConnectionTrait>(
        db: &C,
        channel_id: i32,
        expected_desired: u64,
    ) -> Result<Model, ConfigurationError> {
        transition(
            db,
            channel_id,
            expected_desired,
            ConfigurationState::Active,
            None,
            Some(&[
                ConfigurationState::Activating,
                ConfigurationState::Confirming,
                ConfigurationState::Active,
            ]),
        )
        .await
    }

    /// Record the successfully applied disabled intent, including its revision.
    pub async fn mark_disabled<C: ConnectionTrait>(
        db: &C,
        channel_id: i32,
        expected_desired: u64,
    ) -> Result<Model, ConfigurationError> {
        transition(
            db,
            channel_id,
            expected_desired,
            ConfigurationState::Disabled,
            None,
            Some(&[
                ConfigurationState::Pending,
                ConfigurationState::Activating,
                ConfigurationState::Disabled,
            ]),
        )
        .await
    }

    /// Preserve the last applied revision while recording this attempt's failure.
    pub async fn mark_failed<C: ConnectionTrait>(
        db: &C,
        channel_id: i32,
        expected_desired: u64,
        error: &str,
    ) -> Result<Model, ConfigurationError> {
        let error = error.trim();
        if error.is_empty() || error.len() > MAX_ACTIVATION_ERROR_BYTES {
            return Err(ConfigurationError::InvalidDiagnostic);
        }
        transition(
            db,
            channel_id,
            expected_desired,
            ConfigurationState::Failed,
            Some(error),
            Some(&[
                ConfigurationState::Pending,
                ConfigurationState::Activating,
                ConfigurationState::Confirming,
                ConfigurationState::Blocked,
                ConfigurationState::Failed,
            ]),
        )
        .await
    }
}

fn db_revision(revision: u64) -> Result<i64, ConfigurationError> {
    i64::try_from(revision)
        .ok()
        .filter(|value| *value > 0)
        .ok_or(ConfigurationError::InvalidRevision(revision))
}

fn conditional_update(channel_id: i32, expected: i64) -> UpdateMany<Entity> {
    Entity::update_many()
        .filter(Column::ChannelId.eq(channel_id))
        .filter(Column::DesiredRevision.eq(expected))
}

async fn transition<C: ConnectionTrait>(
    db: &C,
    channel_id: i32,
    expected_desired: u64,
    state: ConfigurationState,
    diagnostic: Option<&str>,
    allowed: Option<&[ConfigurationState]>,
) -> Result<Model, ConfigurationError> {
    let expected = db_revision(expected_desired)?;
    let mut update = conditional_update(channel_id, expected)
        .col_expr(Column::State, Expr::value(state))
        .col_expr(
            Column::LastError,
            Expr::value(diagnostic.map(str::to_owned)),
        )
        .col_expr(Column::UpdatedAt, Expr::value(Utc::now()));
    if matches!(
        state,
        ConfigurationState::Active | ConfigurationState::Disabled
    ) {
        update = update.col_expr(Column::AppliedRevision, Expr::value(expected));
    }
    if let Some(allowed) = allowed {
        update = update.filter(Column::State.is_in(allowed.iter().copied()));
    }
    finish_update(db, update, channel_id, expected_desired, state).await
}

async fn finish_update<C: ConnectionTrait>(
    db: &C,
    update: UpdateMany<Entity>,
    channel_id: i32,
    expected: u64,
    requested: ConfigurationState,
) -> Result<Model, ConfigurationError> {
    if !db.get_database_backend().support_returning() {
        return Err(ConfigurationError::ReturningUnavailable);
    }
    let mut rows = update.exec_with_returning(db).await?;
    if let Some(row) = rows.pop() {
        row.validate()?;
        return Ok(row);
    }
    let current = ChannelConfigurationRepository::get(db, channel_id)
        .await?
        .ok_or(ConfigurationError::Missing { channel_id })?;
    let actual = current.desired_revision_value()?;
    if actual != expected {
        return Err(ConfigurationError::Conflict {
            channel_id,
            expected,
            actual,
        });
    }
    Err(ConfigurationError::InvalidTransition {
        channel_id,
        revision: expected,
        current: current.state.into(),
        requested: requested.into(),
    })
}
pub(crate) mod identifiers;
pub(crate) mod projection;
