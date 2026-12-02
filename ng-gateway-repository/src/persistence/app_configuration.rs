//! Atomic desired/appplied revision fence for northward application configuration.

use super::{
    app::{ActiveModel, Column, Entity, Model},
    configuration_state::ConfigurationState,
};
use chrono::Utc;
use ng_gateway_domain::error::NGError;
use sea_orm::{
    sea_query::Expr, ActiveValue::NotSet, ColumnTrait, ConnectionTrait, DbErr, EntityTrait,
    QueryFilter, UpdateMany,
};
use thiserror::Error;

#[derive(Debug, Error)]
pub(crate) enum AppConfigurationError {
    #[error(transparent)]
    Database(#[from] DbErr),
    #[error("app {app_id} configuration state is missing")]
    Missing { app_id: i32 },
    #[error("app {app_id} revision conflict: expected {expected}, actual {actual}")]
    Conflict {
        app_id: i32,
        expected: u64,
        actual: u64,
    },
    #[error("app {app_id} cannot transition to {requested:?} at revision {revision}")]
    InvalidTransition {
        app_id: i32,
        revision: u64,
        requested: ConfigurationState,
    },
    #[error("app configuration revision is outside the positive SQLite integer domain")]
    InvalidRevision,
    #[error("app {app_id} configuration revision is exhausted")]
    RevisionExhausted { app_id: i32 },
    #[error("app configuration failure requires a nonempty diagnostic within 4096 bytes")]
    InvalidDiagnostic,
    #[error("app configuration CAS requires UPDATE RETURNING")]
    ReturningUnavailable,
}

impl From<AppConfigurationError> for NGError {
    fn from(error: AppConfigurationError) -> Self {
        match error {
            AppConfigurationError::Conflict { .. } => {
                Self::ConfigurationConflict(error.to_string())
            }
            _ => Self::ConfigurationError(error.to_string()),
        }
    }
}

pub(crate) struct AppConfigurationRepository;

impl AppConfigurationRepository {
    /// Commit one complete app update and advance its desired revision in one SQL statement.
    pub(crate) async fn advance<C: ConnectionTrait>(
        db: &C,
        mut app: ActiveModel,
        expected_revision: u64,
    ) -> Result<Model, AppConfigurationError> {
        let app_id = app
            .id
            .clone()
            .take()
            .ok_or(AppConfigurationError::InvalidRevision)?;
        let expected = db_revision(expected_revision)?;
        let next = expected
            .checked_add(1)
            .ok_or(AppConfigurationError::RevisionExhausted { app_id })?;
        app.id = NotSet;
        app.desired_revision = NotSet;
        app.applied_revision = NotSet;
        app.configuration_state = NotSet;
        app.activation_error = NotSet;
        app.configuration_updated_at = NotSet;
        let update = conditional_update(app_id, expected)
            .set(app)
            .col_expr(Column::DesiredRevision, Expr::value(next))
            .col_expr(
                Column::ConfigurationState,
                Expr::value(ConfigurationState::Pending),
            )
            .col_expr(Column::ActivationError, Expr::value(Option::<String>::None))
            .col_expr(
                Column::ConfigurationUpdatedAt,
                Expr::value(Some(Utc::now())),
            );
        finish(
            db,
            update,
            app_id,
            expected_revision,
            ConfigurationState::Pending,
        )
        .await
    }

    pub(crate) async fn mark_activating<C: ConnectionTrait>(
        db: &C,
        app_id: i32,
        revision: u64,
    ) -> Result<Model, AppConfigurationError> {
        transition(db, app_id, revision, ConfigurationState::Activating, None).await
    }

    pub(crate) async fn mark_applied<C: ConnectionTrait>(
        db: &C,
        app_id: i32,
        revision: u64,
        state: ConfigurationState,
    ) -> Result<Model, AppConfigurationError> {
        if !matches!(
            state,
            ConfigurationState::Active | ConfigurationState::Disabled
        ) {
            return Err(AppConfigurationError::InvalidTransition {
                app_id,
                revision,
                requested: state,
            });
        }
        transition(db, app_id, revision, state, None).await
    }

    pub(crate) async fn mark_failed<C: ConnectionTrait>(
        db: &C,
        app_id: i32,
        revision: u64,
        error: &str,
    ) -> Result<Model, AppConfigurationError> {
        let error = error.trim();
        if error.is_empty() || error.len() > 4096 {
            return Err(AppConfigurationError::InvalidDiagnostic);
        }
        transition(
            db,
            app_id,
            revision,
            ConfigurationState::Failed,
            Some(error),
        )
        .await
    }
}

fn db_revision(revision: u64) -> Result<i64, AppConfigurationError> {
    i64::try_from(revision)
        .ok()
        .filter(|revision| *revision > 0)
        .ok_or(AppConfigurationError::InvalidRevision)
}

fn conditional_update(app_id: i32, expected: i64) -> UpdateMany<Entity> {
    Entity::update_many()
        .filter(Column::Id.eq(app_id))
        .filter(Column::DesiredRevision.eq(expected))
}

async fn transition<C: ConnectionTrait>(
    db: &C,
    app_id: i32,
    revision: u64,
    state: ConfigurationState,
    error: Option<&str>,
) -> Result<Model, AppConfigurationError> {
    let expected = db_revision(revision)?;
    let mut update = conditional_update(app_id, expected)
        .col_expr(Column::ConfigurationState, Expr::value(state))
        .col_expr(
            Column::ActivationError,
            Expr::value(error.map(str::to_owned)),
        )
        .col_expr(
            Column::ConfigurationUpdatedAt,
            Expr::value(Some(Utc::now())),
        );
    if matches!(
        state,
        ConfigurationState::Active | ConfigurationState::Disabled
    ) {
        update = update.col_expr(Column::AppliedRevision, Expr::value(Some(expected)));
    }
    finish(db, update, app_id, revision, state).await
}

async fn finish<C: ConnectionTrait>(
    db: &C,
    update: UpdateMany<Entity>,
    app_id: i32,
    expected: u64,
    requested: ConfigurationState,
) -> Result<Model, AppConfigurationError> {
    if !db.get_database_backend().support_returning() {
        return Err(AppConfigurationError::ReturningUnavailable);
    }
    let mut rows = update.exec_with_returning(db).await?;
    if let Some(row) = rows.pop() {
        row.validate_configuration()?;
        return Ok(row);
    }
    let row = Entity::find_by_id(app_id)
        .one(db)
        .await?
        .ok_or(AppConfigurationError::Missing { app_id })?;
    let actual = row.validate_configuration()?;
    if actual != expected {
        return Err(AppConfigurationError::Conflict {
            app_id,
            expected,
            actual,
        });
    }
    Err(AppConfigurationError::InvalidTransition {
        app_id,
        revision: expected,
        requested,
    })
}
