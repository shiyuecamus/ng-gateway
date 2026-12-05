//! Concrete authentication mutations executed only by the installed SQLite writer.

use super::{
    auth_session::{session, SESSION_QUERY},
    begin_writer,
};
use crate::{
    auth_identity::AuthIdentityRepository,
    writer::{WriteCommand, WriteCommit},
};
use async_trait::async_trait;
use ng_gateway_domain::{
    authentication::{IdentityMutation, SessionProof},
    domain::auth_session::{AuthenticationWriteLimits, SessionIssue, SessionRegistration},
    error::{auth::AuthError, storage::WriterError},
};
use ng_gateway_runtime::{
    admission::DataLease,
    allocation::{BackingOwner, Shared},
};
use sea_orm::{
    ConnectionTrait, DatabaseBackend, DatabaseConnection, DatabaseTransaction, Statement,
};
use uuid::Uuid;

/// Refuse to execute an unbounded cascading or bulk mutation on a retained installation.
async fn session_population(
    transaction: &DatabaseTransaction,
    user: Option<i32>,
    limit: usize,
) -> Result<(), AuthError> {
    let limit = i64::try_from(limit).map_err(|_| WriterError::TooLarge)?;
    let query = match user {
        Some(id) => Statement::from_sql_and_values(
            DatabaseBackend::Sqlite,
            "SELECT 1 FROM auth_session WHERE user_id=? LIMIT 1 OFFSET ?",
            [id.into(), limit.into()],
        ),
        None => Statement::from_sql_and_values(
            DatabaseBackend::Sqlite,
            "SELECT 1 FROM auth_session LIMIT 1 OFFSET ?",
            [limit.into()],
        ),
    };
    if transaction
        .query_one_raw(query)
        .await
        .map_err(AuthError::storage)?
        .is_some()
    {
        return Err(WriterError::TooLarge.into());
    }
    Ok(())
}

/// Confirm the installed key with one indexed read, including writer health and startup deadline.
pub(super) struct ConfirmSigningKey(pub(super) String);

#[async_trait]
impl WriteCommand for ConfirmSigningKey {
    type Output = bool;
    type Error = AuthError;

    async fn execute(
        self,
        db: &DatabaseConnection,
        _commit: WriteCommit,
    ) -> Result<bool, AuthError> {
        let row = db
            .query_one_raw(Statement::from_sql_and_values(
                DatabaseBackend::Sqlite,
                "SELECT 1 FROM auth_identity WHERE id=1 AND signing_key_digest=?",
                [self.0.into()],
            ))
            .await
            .map_err(AuthError::storage)?;
        Ok(row.is_some())
    }
}

pub(super) struct BindSigningKey {
    pub(super) digest: String,
    pub(super) max_sessions: usize,
}
#[async_trait]
impl WriteCommand for BindSigningKey {
    type Output = ();
    type Error = AuthError;
    async fn execute(self, db: &DatabaseConnection, commit: WriteCommit) -> Result<(), AuthError> {
        let Self {
            digest,
            max_sessions,
        } = self;
        let transaction = begin_writer(db).await.map_err(AuthError::storage)?;
        let result = async {
            let previous = transaction
                .query_one_raw(Statement::from_string(
                    DatabaseBackend::Sqlite,
                    "SELECT signing_key_digest FROM auth_identity WHERE id=1",
                ))
                .await
                .map_err(AuthError::storage)?;
            if let Some(previous) = previous {
                if previous
                    .try_get::<String>("", "signing_key_digest")
                    .map_err(AuthError::storage)?
                    != digest
                {
                    session_population(&transaction, None, max_sessions).await?;
                    transaction
                        .execute_raw(Statement::from_string(
                            DatabaseBackend::Sqlite,
                            "DELETE FROM auth_session",
                        ))
                        .await
                        .map_err(AuthError::storage)?;
                    transaction
                        .execute_raw(Statement::from_sql_and_values(
                            DatabaseBackend::Sqlite,
                            "UPDATE auth_identity SET signing_key_digest=? WHERE id=1",
                            [digest.into()],
                        ))
                        .await
                        .map_err(AuthError::storage)?;
                }
            } else {
                transaction
                    .execute_raw(Statement::from_sql_and_values(
                        DatabaseBackend::Sqlite,
                        "INSERT INTO auth_identity(id,signing_key_digest) VALUES(1,?)",
                        [digest.into()],
                    ))
                    .await
                    .map_err(AuthError::storage)?;
            }
            Ok(())
        }
        .await;
        commit.conclude(transaction, result).await
    }
}

pub(super) struct InstallBootstrap {
    pub(super) user_id: i32,
    pub(super) old_hash: String,
    pub(super) new_hash: String,
    pub(super) max_sessions: usize,
}
#[async_trait]
impl WriteCommand for InstallBootstrap {
    type Output = bool;
    type Error = AuthError;
    async fn execute(
        self,
        db: &DatabaseConnection,
        commit: WriteCommit,
    ) -> Result<bool, AuthError> {
        let Self {
            user_id,
            old_hash,
            new_hash,
            max_sessions,
        } = self;
        let transaction = begin_writer(db).await.map_err(AuthError::storage)?;
        let result = async {
            session_population(&transaction, Some(user_id), max_sessions).await?;

            let changed = transaction
                .execute_raw(Statement::from_sql_and_values(
                    DatabaseBackend::Sqlite,
                    "UPDATE user SET password=? WHERE id=? AND password=?",
                    [new_hash.into(), user_id.into(), old_hash.into()],
                ))
                .await
                .map_err(AuthError::storage)?
                .rows_affected()
                == 1;
            if changed {
                transaction
                    .execute_raw(Statement::from_sql_and_values(
                        DatabaseBackend::Sqlite,
                        "UPDATE auth_user_state SET bootstrap_required=1 WHERE user_id=?",
                        [user_id.into()],
                    ))
                    .await
                    .map_err(AuthError::storage)?;
            }
            Ok(changed)
        }
        .await;
        commit.conclude(transaction, result).await
    }
}

pub(super) struct ChangeCredential {
    pub(super) user_id: i32,
    pub(super) old_hash: String,
    pub(super) new_hash: String,
    pub(super) generation: i64,
    pub(super) max_sessions: usize,
}
#[async_trait]
impl WriteCommand for ChangeCredential {
    type Output = ();
    type Error = AuthError;
    async fn execute(self, db: &DatabaseConnection, commit: WriteCommit) -> Result<(), AuthError> {
        let Self {
            user_id,
            old_hash,
            new_hash,
            generation,
            max_sessions,
        } = self;
        let transaction = begin_writer(db).await.map_err(AuthError::storage)?;
        let result = async {
            session_population(&transaction, Some(user_id), max_sessions).await?;

        let changed = transaction.execute_raw(Statement::from_sql_and_values(DatabaseBackend::Sqlite,
            "UPDATE user SET password=? WHERE id=? AND password=? AND status=0 AND EXISTS(SELECT 1 FROM auth_user_state a WHERE a.user_id=user.id AND a.generation=?)",
            [new_hash.into(), user_id.into(), old_hash.into(), generation.into()])).await.map_err(AuthError::storage)?.rows_affected();
        if changed != 1 {
            return Err(AuthError::InvalidCredentials);
        }
        transaction
            .execute_raw(Statement::from_sql_and_values(
                DatabaseBackend::Sqlite,
                "UPDATE auth_user_state SET bootstrap_required=0 WHERE user_id=?",
                [user_id.into()],
            ))
            .await
            .map_err(AuthError::storage)?;
        Ok(())
        }.await;
        commit.conclude(transaction, result).await
    }
}

pub(super) struct IssueSession {
    pub(super) session_rows: usize,
    pub(super) registration: SessionRegistration,
    pub(super) limits: AuthenticationWriteLimits,
}
#[async_trait]
impl WriteCommand for IssueSession {
    type Output = SessionIssue;
    type Error = AuthError;
    async fn execute(
        self,
        db: &DatabaseConnection,
        commit: WriteCommit,
    ) -> Result<SessionIssue, AuthError> {
        let Self {
            registration,
            limits,
            session_rows,
        } = self;
        let transaction = begin_writer(db).await.map_err(AuthError::storage)?;
        let result = async {
            session_population(&transaction, None, session_rows).await?;

        // Cleanup obtains the SQLite writer before quota reads and idempotency checks.
        transaction
            .execute_raw(Statement::from_sql_and_values(
                DatabaseBackend::Sqlite,
                "DELETE FROM auth_session WHERE revoked_at IS NOT NULL OR expires_at<=?",
                [registration.now.into()],
            ))
            .await
            .map_err(AuthError::storage)?;
        let principal = transaction.query_one_raw(Statement::from_sql_and_values(DatabaseBackend::Sqlite,
            "SELECT a.generation FROM user u JOIN auth_user_state a ON a.user_id=u.id WHERE u.id=? AND u.status=0 AND u.password=?",
            [registration.user_id.into(), registration.verified_password_hash.into()])).await.map_err(AuthError::storage)?
            .ok_or(AuthError::InvalidCredentials)?;
        let generation: i64 = principal
            .try_get("", "generation")
            .map_err(AuthError::storage)?;
        let repeated = transaction
            .query_one_raw(Statement::from_sql_and_values(
                DatabaseBackend::Sqlite,
                format!("{SESSION_QUERY} AND s.user_id=? AND s.request_id=? AND s.expires_at>?"),
                [
                    registration.user_id.into(),
                    registration.request_id.to_string().into(),
                    registration.now.into(),
                ],
            ))
            .await
            .map_err(AuthError::storage)?;
        if let Some(row) = repeated {
            let session = session(row)?;
                return Ok(SessionIssue::Replayed(session));
        }
        let counts = transaction.query_one_raw(Statement::from_sql_and_values(DatabaseBackend::Sqlite,
            "SELECT COUNT(*) AS total,COALESCE(SUM(CASE WHEN user_id=? THEN 1 ELSE 0 END),0) AS owned FROM auth_session",
            [registration.user_id.into()])).await.map_err(AuthError::storage)?.ok_or(AuthError::InvalidRequest)?;
        let total = usize::try_from(
            counts
                .try_get::<i64>("", "total")
                .map_err(AuthError::storage)?,
        )
        .map_err(|_| AuthError::InvalidRequest)?;
        if total >= limits.max_sessions {
            return Ok(SessionIssue::GlobalLimit);
        }
        let owned = usize::try_from(
            counts
                .try_get::<i64>("", "owned")
                .map_err(AuthError::storage)?,
        )
        .map_err(|_| AuthError::InvalidRequest)?;
        if owned >= limits.max_sessions_per_user {
            return Ok(SessionIssue::UserLimit);
        }
        transaction.execute_raw(Statement::from_sql_and_values(DatabaseBackend::Sqlite,
            "INSERT INTO auth_session(session_id,request_id,user_id,credential_generation,created_at,expires_at) VALUES(?,?,?,?,?,?)",
            [registration.session_id.to_string().into(), registration.request_id.to_string().into(), registration.user_id.into(), generation.into(), registration.now.into(), registration.expires_at.into()])).await.map_err(AuthError::storage)?;
        let row = transaction
            .query_one_raw(Statement::from_sql_and_values(
                DatabaseBackend::Sqlite,
                format!("{SESSION_QUERY} AND s.session_id=?"),
                [registration.session_id.to_string().into()],
            ))
            .await
            .map_err(AuthError::storage)?
            .ok_or(AuthError::InvalidRequest)?;
        let result = session(row)?;
        Ok(SessionIssue::Created {
            session: result,
            active_sessions: total + 1,
        })
        }.await;
        if matches!(
            result,
            Ok(SessionIssue::GlobalLimit | SessionIssue::UserLimit)
        ) {
            commit.abort(transaction, AuthError::Capacity).await?;
            return result;
        }
        commit.conclude(transaction, result).await
    }
}

pub(super) struct RevokeSession {
    pub(super) id: Uuid,
    pub(super) user_id: i32,
    pub(super) now: i64,
}
#[async_trait]
impl WriteCommand for RevokeSession {
    type Output = ();
    type Error = AuthError;
    async fn execute(self, db: &DatabaseConnection, commit: WriteCommit) -> Result<(), AuthError> {
        let Self { id, user_id, now } = self;
        let transaction = begin_writer(db).await.map_err(AuthError::storage)?;
        let result = async {
            transaction.execute_raw(Statement::from_sql_and_values(DatabaseBackend::Sqlite,
            "UPDATE auth_session SET revoked_at=COALESCE(revoked_at,?) WHERE session_id=? AND user_id=?",
            [now.into(), id.to_string().into(), user_id.into()])).await.map_err(AuthError::storage)?;
        Ok(())
        }.await;
        commit.conclude(transaction, result).await
    }
}

pub(super) struct MutateIdentity {
    pub(super) session_scope: Option<(i32, usize)>,
    pub(super) proof: SessionProof,
    pub(super) revision: i64,
    pub(super) mutation: BackingOwner<IdentityMutation, Shared<DataLease>>,
    pub(super) limits: AuthenticationWriteLimits,
}
#[async_trait]
impl WriteCommand for MutateIdentity {
    type Output = ();
    type Error = AuthError;
    async fn execute(self, db: &DatabaseConnection, commit: WriteCommit) -> Result<(), AuthError> {
        let Self {
            proof,
            session_scope,
            revision,
            mutation,
            limits,
        } = self;
        mutation
            .consume(|mutation| async move {
                let transaction = begin_writer(db).await.map_err(AuthError::storage)?;
                let result = async {
                    if let Some((id, session_rows)) = session_scope {
                        session_population(&transaction, Some(id), session_rows).await?;
                    }
                    AuthIdentityRepository::apply_in(
                        &transaction,
                        proof,
                        revision,
                        mutation,
                        limits.max_policy_entries,
                        limits.max_policy_bytes,
                    )
                    .await
                }
                .await;
                commit.conclude(transaction, result).await
            })
            .await
    }
}
