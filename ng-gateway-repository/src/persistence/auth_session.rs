//! SQLite is authoritative for session issuance, credential races and revocation.

use super::auth_write::{
    BindSigningKey, ChangeCredential, ConfirmSigningKey, InstallBootstrap, IssueSession,
    MutateIdentity, RevokeSession,
};
use crate::writer::{SqliteWriter, WriteAdmission, WriteClass};
use async_trait::async_trait;
use ng_gateway_domain::{
    authentication::{AuthenticatedPrincipal, IdentityMutation, SessionProof},
    domain::auth_session::{
        AuthenticatedSession, AuthenticationWriteLimits, AuthorizationPolicy, AuthorizationRole,
        AuthorizationSnapshot, AuthorizationUser, CredentialSnapshot, SessionIssue,
        SessionRegistration,
    },
    error::{auth::AuthError, storage::WriterError},
    ports::authentication::AuthenticationStore,
};
use ng_gateway_runtime::{
    admission::DataLease,
    allocation::{BackingOwner, Shared},
};
use sea_orm::{
    ConnectionTrait, DatabaseBackend, DatabaseConnection, DatabaseTransaction, QueryResult,
    Statement, TransactionTrait,
};
use std::{
    mem::{self, size_of},
    sync::Arc,
    time::Instant,
};
use uuid::Uuid;

/// The installed pool shared by credentials, durable sessions and identity writes.
pub(crate) struct SqliteAuthentication {
    db: DatabaseConnection,
    writer: Arc<SqliteWriter>,
}

pub(super) const SESSION_QUERY: &str = "SELECT s.session_id,s.user_id,s.credential_generation,s.created_at,s.expires_at,u.username,a.bootstrap_required,p.revision AS policy_revision FROM auth_session s JOIN user u ON u.id=s.user_id JOIN auth_user_state a ON a.user_id=u.id JOIN auth_policy_state p ON p.id=1 WHERE s.revoked_at IS NULL AND u.status=0 AND s.credential_generation=a.generation";

impl SqliteAuthentication {
    pub(crate) fn new(db: DatabaseConnection, writer: Arc<SqliteWriter>) -> Self {
        Self { db, writer }
    }

    /// A lower policy after restart caps new issuance. Retained sessions still need to be
    /// revoked or pruned. Count at most the writer's genuine work bound, then recheck in SQL.
    async fn session_work(
        &self,
        user: Option<i32>,
        desired: usize,
        passes: usize,
        fixed: usize,
        limits: AuthenticationWriteLimits,
    ) -> Result<usize, AuthError> {
        if limits
            .deadline
            .is_some_and(|deadline| Instant::now() >= deadline)
        {
            return Err(WriterError::Expired.into());
        }
        let maximum = self.writer.application_work_limit();
        if maximum == 0 {
            return Err(WriterError::Unavailable.into());
        }
        let ceiling = maximum.checked_sub(fixed).ok_or(WriterError::TooLarge)? / passes;
        let limit = i64::try_from(ceiling.saturating_add(1)).unwrap_or(i64::MAX);
        let query = match user {
            Some(id) => Statement::from_sql_and_values(
                DatabaseBackend::Sqlite,
                "SELECT count(*) FROM (SELECT 1 FROM auth_session WHERE user_id=? LIMIT ?)",
                [id.into(), limit.into()],
            ),
            None => Statement::from_sql_and_values(
                DatabaseBackend::Sqlite,
                "SELECT count(*) FROM (SELECT 1 FROM auth_session LIMIT ?)",
                [limit.into()],
            ),
        };
        let count: i64 = self
            .db
            .query_one_raw(query)
            .await
            .map_err(AuthError::storage)?
            .ok_or(AuthError::InvalidRequest)?
            .try_get_by_index(0)
            .map_err(AuthError::storage)?;
        let retained = usize::try_from(count).map_err(|_| AuthError::InvalidRequest)?;
        if retained > ceiling {
            return Err(WriterError::TooLarge.into());
        }
        Ok(desired.min(ceiling).max(retained))
    }
}

fn admission<C>(limits: AuthenticationWriteLimits, bytes: usize, work: usize) -> WriteAdmission {
    WriteAdmission {
        class: WriteClass::Application,
        bytes: bytes.saturating_add(size_of::<C>()),
        work,
        deadline: limits.deadline,
    }
}

#[async_trait]
impl AuthenticationStore for SqliteAuthentication {
    /// Bind filesystem identity to the exact boot installation.
    async fn boot_installation_id(&self) -> Result<Uuid, AuthError> {
        let row = self
            .db
            .query_one_raw(Statement::from_string(
                DatabaseBackend::Sqlite,
                "SELECT installation_id FROM gateway_boot WHERE name='boot'",
            ))
            .await
            .map_err(AuthError::storage)?
            .ok_or_else(|| {
                AuthError::Configuration("boot installation identity is missing".into())
            })?;
        let value: String = row
            .try_get("", "installation_id")
            .map_err(AuthError::storage)?;
        Uuid::parse_str(&value)
            .ok()
            .filter(|identity| !identity.is_nil())
            .ok_or_else(|| AuthError::Configuration("boot installation identity is invalid".into()))
    }

    /// Key replacement invalidates previous tokens and releases their session quota.
    async fn bind_signing_identity(
        &self,
        digest: String,
        limits: AuthenticationWriteLimits,
    ) -> Result<(), AuthError> {
        if digest.len() != 64 || !digest.bytes().all(|byte| byte.is_ascii_hexdigit()) {
            return Err(AuthError::InvalidRequest);
        }
        if self
            .writer
            .submit(
                admission::<ConfirmSigningKey>(limits, digest.len(), 1),
                || Ok(ConfirmSigningKey(digest.clone())),
            )
            .await?
        {
            return Ok(());
        }
        let session_rows = self
            .session_work(None, limits.max_sessions, 2, 4, limits)
            .await?;
        let admission = admission::<BindSigningKey>(
            limits,
            digest.capacity(),
            session_rows.saturating_mul(2).saturating_add(4),
        );
        self.writer
            .submit(admission, || {
                Ok(BindSigningKey {
                    digest,
                    max_sessions: session_rows,
                })
            })
            .await
    }

    /// Read the seeded administrator without treating its name as authorization.
    async fn bootstrap_credential(&self) -> Result<Option<CredentialSnapshot>, AuthError> {
        let row = self.db.query_one_raw(Statement::from_string(DatabaseBackend::Sqlite,
            "SELECT u.id,u.username,u.password,a.generation,a.bootstrap_required FROM user u JOIN auth_user_state a ON a.user_id=u.id WHERE u.id=1")).await.map_err(AuthError::storage)?;
        row.map(|row| {
            Ok(CredentialSnapshot {
                user_id: row.try_get("", "id").map_err(AuthError::storage)?,
                username: row.try_get("", "username").map_err(AuthError::storage)?,
                password_hash: row.try_get("", "password").map_err(AuthError::storage)?,
                generation: row.try_get("", "generation").map_err(AuthError::storage)?,
                bootstrap_required: row
                    .try_get::<i64>("", "bootstrap_required")
                    .map_err(AuthError::storage)?
                    != 0,
            })
        })
        .transpose()
    }

    /// Replace a still-matching demonstration credential and keep bootstrap restricted.
    async fn install_bootstrap_hash(
        &self,
        user_id: i32,
        old_hash: String,
        new_hash: String,
        limits: AuthenticationWriteLimits,
    ) -> Result<bool, AuthError> {
        let bytes = old_hash.capacity().saturating_add(new_hash.capacity());
        let session_rows = self
            .session_work(Some(user_id), limits.max_sessions_per_user, 2, 6, limits)
            .await?;
        let admission = admission::<InstallBootstrap>(
            limits,
            bytes,
            session_rows.saturating_mul(2).saturating_add(6),
        );
        self.writer
            .submit(admission, || {
                Ok(InstallBootstrap {
                    user_id,
                    old_hash,
                    new_hash,
                    max_sessions: session_rows,
                })
            })
            .await
    }

    /// Change the authenticated user's password and invalidate all previous sessions atomically.
    async fn change_password(
        &self,
        user_id: i32,
        old_hash: String,
        new_hash: String,
        generation: i64,
        limits: AuthenticationWriteLimits,
    ) -> Result<(), AuthError> {
        let bytes = old_hash.capacity().saturating_add(new_hash.capacity());
        let session_rows = self
            .session_work(Some(user_id), limits.max_sessions_per_user, 2, 6, limits)
            .await?;
        let admission = admission::<ChangeCredential>(
            limits,
            bytes,
            session_rows.saturating_mul(2).saturating_add(6),
        );
        self.writer
            .submit(admission, || {
                Ok(ChangeCredential {
                    user_id,
                    old_hash,
                    new_hash,
                    generation,
                    max_sessions: session_rows,
                })
            })
            .await
    }

    /// Read the exact enabled credential version before performing password verification.
    async fn credential(&self, username: &str) -> Result<Option<CredentialSnapshot>, AuthError> {
        let row = self.db.query_one_raw(Statement::from_sql_and_values(DatabaseBackend::Sqlite,
            "SELECT u.id,u.username,u.password,a.generation,a.bootstrap_required FROM user u JOIN auth_user_state a ON a.user_id=u.id WHERE u.username=? AND u.status=0",
            [username.into()])).await.map_err(AuthError::storage)?;
        row.map(|row| {
            Ok(CredentialSnapshot {
                user_id: row.try_get("", "id").map_err(AuthError::storage)?,
                username: row.try_get("", "username").map_err(AuthError::storage)?,
                password_hash: row.try_get("", "password").map_err(AuthError::storage)?,
                generation: row.try_get("", "generation").map_err(AuthError::storage)?,
                bootstrap_required: row
                    .try_get::<i64>("", "bootstrap_required")
                    .map_err(AuthError::storage)?
                    != 0,
            })
        })
        .transpose()
    }

    /// Load membership and policy rows from one bounded SQLite snapshot.
    async fn authorization_snapshot(
        &self,
        max_entries: usize,
        max_bytes: usize,
    ) -> Result<AuthorizationSnapshot, AuthError> {
        let transaction = self.db.begin().await.map_err(AuthError::storage)?;
        let snapshot = authorization_snapshot_in(&transaction, max_entries, max_bytes).await?;
        transaction.commit().await.map_err(AuthError::storage)?;
        Ok(snapshot)
    }

    /// Register one proved login or recover the same still-valid login intent.
    async fn issue(
        &self,
        registration: SessionRegistration,
        limits: AuthenticationWriteLimits,
    ) -> Result<SessionIssue, AuthError> {
        if registration.session_id.is_nil()
            || registration.request_id.is_nil()
            || registration.user_id <= 0
            || registration.now < 0
            || registration.expires_at <= registration.now
            || registration.expires_at.saturating_sub(registration.now)
                > limits.max_lifetime_seconds
            || limits.max_sessions == 0
            || limits.max_sessions_per_user == 0
        {
            return Err(AuthError::InvalidRequest);
        }
        let session_rows = self
            .session_work(None, limits.max_sessions, 4, 8, limits)
            .await?;
        let admission = admission::<IssueSession>(
            limits,
            registration.verified_password_hash.capacity(),
            session_rows.saturating_mul(4).saturating_add(8),
        );
        self.writer
            .submit(admission, || {
                Ok(IssueSession {
                    session_rows,
                    registration,
                    limits,
                })
            })
            .await
    }

    /// Count the same live rows charged after the issuance cleanup.
    async fn active_session_count(&self, now: i64) -> Result<usize, AuthError> {
        let row = self.db
            .query_one_raw(Statement::from_sql_and_values(
                DatabaseBackend::Sqlite,
                "SELECT COUNT(*) AS total FROM auth_session WHERE expires_at>? AND revoked_at IS NULL",
                [now.into()],
            ))
            .await.map_err(AuthError::storage)?
            .ok_or(AuthError::InvalidRequest)?;
        usize::try_from(
            row.try_get::<i64>("", "total")
                .map_err(AuthError::storage)?,
        )
        .map_err(|_| AuthError::InvalidRequest)
    }

    /// A valid signature alone never authenticates a revoked, disabled or unknown session.
    async fn validate(
        &self,
        id: Uuid,
        user_id: i32,
        expires_at: i64,
        now: i64,
    ) -> Result<Option<AuthenticatedSession>, AuthError> {
        let row = self.db.query_one_raw(Statement::from_sql_and_values(DatabaseBackend::Sqlite,
            format!("{SESSION_QUERY} AND s.session_id=? AND s.user_id=? AND s.expires_at=? AND s.created_at<=? AND s.expires_at>?"),
            [id.to_string().into(), user_id.into(), expires_at.into(), now.into(), now.into()])).await.map_err(AuthError::storage)?;
        row.map(session).transpose()
    }

    /// Ordinary logout revokes the session, not the user's credential generation.
    async fn revoke(&self, id: Uuid, user_id: i32, now: i64) -> Result<(), AuthError> {
        let admission = WriteAdmission {
            class: WriteClass::Application,
            bytes: size_of::<RevokeSession>(),
            work: 2,
            deadline: None,
        };
        self.writer
            .submit(admission, || Ok(RevokeSession { id, user_id, now }))
            .await
    }

    /// Read the revision committed in the same transaction as permission changes.
    async fn policy_revision(&self) -> Result<i64, AuthError> {
        self.db
            .query_one_raw(Statement::from_string(
                DatabaseBackend::Sqlite,
                "SELECT revision FROM auth_policy_state WHERE id=1",
            ))
            .await
            .map_err(AuthError::storage)?
            .ok_or(AuthError::InvalidRequest)?
            .try_get("", "revision")
            .map_err(AuthError::storage)
    }

    async fn apply_identity(
        &self,
        principal: &AuthenticatedPrincipal,
        revision: i64,
        mutation: BackingOwner<IdentityMutation, Shared<DataLease>>,
        limits: AuthenticationWriteLimits,
    ) -> Result<(), AuthError> {
        // Policy evaluation allocates the retained graph and traverses its ordered sources.
        let graph_bytes = limits
            .max_policy_entries
            .saturating_mul(size_of::<AuthorizationPolicy>())
            .saturating_add(limits.max_policy_bytes);
        let extra = match &*mutation {
            IdentityMutation::CreateUser(user) => user.password.capacity(),
            IdentityMutation::ResetPassword { password, .. } => password.capacity(),
            _ => 0,
        };
        let grants = match &*mutation {
            IdentityMutation::SetUserRoles { role_ids, .. } => role_ids.len(),
            IdentityMutation::SetRolePermissions { permissions, .. } => permissions.len(),
            _ => 0,
        };
        let bytes = mutation
            .retained()
            .bytes()
            .saturating_add(extra)
            .saturating_add(graph_bytes);
        let fixed = limits
            .max_policy_entries
            .saturating_mul(8)
            .saturating_add(grants)
            .saturating_add(16);
        let user = match &*mutation {
            IdentityMutation::DeleteUser(id) => Some(*id),
            IdentityMutation::ResetPassword { user_id, .. } => Some(*user_id),
            IdentityMutation::SetUserStatus(change) => Some(change.id),
            _ => None,
        };
        let session_rows = match user {
            Some(id) => {
                self.session_work(Some(id), limits.max_sessions_per_user, 2, fixed, limits)
                    .await?
            }
            None => 0,
        };
        let work = fixed.saturating_add(session_rows.saturating_mul(2));
        let admission = admission::<MutateIdentity>(limits, bytes, work);
        self.writer
            .submit(admission, || {
                Ok(MutateIdentity {
                    session_scope: user.map(|id| (id, session_rows)),
                    proof: SessionProof::try_from(principal)?,
                    revision,
                    mutation,
                    limits,
                })
            })
            .await
    }
}

/// Verify the complete candidate graph before an identity mutation is committed.
pub(crate) async fn authorization_snapshot_in(
    transaction: &DatabaseTransaction,
    max_entries: usize,
    max_bytes: usize,
) -> Result<AuthorizationSnapshot, AuthError> {
    if max_entries == 0 || max_bytes == 0 {
        return Err(AuthError::InvalidRequest);
    }
    let limit = i64::try_from(max_entries)
        .ok()
        .and_then(|value| value.checked_add(1))
        .ok_or(AuthError::InvalidRequest)?;
    let revision = transaction
        .query_one_raw(Statement::from_string(
            DatabaseBackend::Sqlite,
            "SELECT revision FROM auth_policy_state WHERE id=1",
        ))
        .await
        .map_err(AuthError::storage)?
        .ok_or(AuthError::InvalidRequest)?
        .try_get("", "revision")
        .map_err(AuthError::storage)?;
    // Measure variable-width columns in SQLite before loading their bytes into the host.
    for sql in [
        "SELECT COALESCE(SUM(size),0) AS bytes FROM (SELECT length(CAST(code AS BLOB)) AS size FROM role WHERE status=0 ORDER BY id LIMIT ?)",
        "SELECT COALESCE(SUM(size),0) AS bytes FROM (SELECT COALESCE(length(CAST(c.ptype AS BLOB)),0)+COALESCE(length(CAST(c.v0 AS BLOB)),0)+COALESCE(length(CAST(c.v1 AS BLOB)),0)+COALESCE(length(CAST(c.v2 AS BLOB)),0)+COALESCE(length(CAST(c.v3 AS BLOB)),0)+COALESCE(length(CAST(c.v4 AS BLOB)),0)+COALESCE(length(CAST(c.v5 AS BLOB)),0) AS size FROM casbin c JOIN role r ON r.code=c.v0 WHERE r.status=0 ORDER BY c.id LIMIT ?)"
    ] {
        let size = transaction.query_one_raw(Statement::from_sql_and_values(DatabaseBackend::Sqlite,sql,[limit.into()])).await.map_err(AuthError::storage)?.ok_or(AuthError::InvalidRequest)?.try_get::<i64>("","bytes").map_err(AuthError::storage)?;
        if usize::try_from(size).map_err(|_| AuthError::Capacity)? > max_bytes { return Err(AuthError::Capacity); }
    }
    let mut entries = 0usize;
    let mut bytes = 0usize;
    let mut charge = |count: usize, size: usize| -> Result<(), AuthError> {
        entries = entries.checked_add(count).ok_or(AuthError::Capacity)?;
        bytes = bytes.checked_add(size).ok_or(AuthError::Capacity)?;
        if entries > max_entries || bytes > max_bytes {
            return Err(AuthError::Capacity);
        }
        Ok(())
    };
    let rows = transaction.query_all_raw(Statement::from_sql_and_values(DatabaseBackend::Sqlite,
        "SELECT u.id,a.generation,a.bootstrap_required FROM user u JOIN auth_user_state a ON a.user_id=u.id WHERE u.status=0 ORDER BY u.id LIMIT ?", [limit.into()])).await.map_err(AuthError::storage)?;
    charge(
        rows.len(),
        rows.len()
            .saturating_mul(mem::size_of::<AuthorizationUser>()),
    )?;
    let mut users = Vec::with_capacity(rows.len());
    for row in rows {
        users.push(AuthorizationUser {
            user_id: row.try_get("", "id").map_err(AuthError::storage)?,
            generation: row.try_get("", "generation").map_err(AuthError::storage)?,
            bootstrap_required: row
                .try_get::<i64>("", "bootstrap_required")
                .map_err(AuthError::storage)?
                != 0,
        });
    }
    let rows = transaction
        .query_all_raw(Statement::from_sql_and_values(
            DatabaseBackend::Sqlite,
            "SELECT id,code FROM role WHERE status=0 ORDER BY id LIMIT ?",
            [limit.into()],
        ))
        .await
        .map_err(AuthError::storage)?;
    let mut roles = Vec::with_capacity(rows.len());
    for row in rows {
        let code: String = row.try_get("", "code").map_err(AuthError::storage)?;
        charge(
            1,
            mem::size_of::<AuthorizationRole>().saturating_add(code.len()),
        )?;
        roles.push(AuthorizationRole {
            role_id: row.try_get("", "id").map_err(AuthError::storage)?,
            code,
        });
    }
    let rows = transaction.query_all_raw(Statement::from_sql_and_values(DatabaseBackend::Sqlite,
        "SELECT r.from_id,r.to_id FROM relation r JOIN user u ON u.id=r.from_id JOIN role v ON v.id=r.to_id WHERE r.from_type='USER' AND r.to_type='ROLE' AND r.type='contains' AND u.status=0 AND v.status=0 ORDER BY r.id LIMIT ?", [limit.into()])).await.map_err(AuthError::storage)?;
    charge(
        rows.len(),
        rows.len().saturating_mul(mem::size_of::<(i32, i32)>()),
    )?;
    let mut memberships = Vec::with_capacity(rows.len());
    for row in rows {
        memberships.push((
            row.try_get("", "from_id").map_err(AuthError::storage)?,
            row.try_get("", "to_id").map_err(AuthError::storage)?,
        ));
    }
    // Membership comes only from typed user/role relations. Unsupported
    // policies fail closed under the boot authorization graph.
    let rows = transaction.query_all_raw(Statement::from_sql_and_values(DatabaseBackend::Sqlite,
        "SELECT c.ptype,c.v0,c.v1,c.v2,c.v3,c.v4,c.v5 FROM casbin c JOIN role r ON r.code=c.v0 WHERE r.status=0 ORDER BY c.id LIMIT ?", [limit.into()])).await.map_err(AuthError::storage)?;
    let mut policies = Vec::with_capacity(rows.len());
    for row in rows {
        let ptype: String = row.try_get("", "ptype").map_err(AuthError::storage)?;
        let policy = AuthorizationPolicy {
            role: row.try_get("", "v0").map_err(AuthError::storage)?,
            object: row.try_get("", "v1").map_err(AuthError::storage)?,
            action: row.try_get("", "v2").map_err(AuthError::storage)?,
            kind: row.try_get("", "v3").map_err(AuthError::storage)?,
        };
        let extra4: Option<String> = row.try_get("", "v4").map_err(AuthError::storage)?;
        let extra5: Option<String> = row.try_get("", "v5").map_err(AuthError::storage)?;
        if ptype != "p"
            || !matches!(policy.kind.as_str(), "resource" | "api" | "scope")
            || policy.role.is_empty()
            || policy.object.is_empty()
            || policy.action.is_empty()
            || extra4.is_some_and(|value| !value.is_empty())
            || extra5.is_some_and(|value| !value.is_empty())
        {
            return Err(AuthError::Configuration(
                "unsupported authorization policy shape".into(),
            ));
        }
        charge(
            1,
            mem::size_of::<AuthorizationPolicy>()
                .saturating_add(policy.role.len())
                .saturating_add(policy.object.len())
                .saturating_add(policy.action.len())
                .saturating_add(policy.kind.len()),
        )?;
        policies.push(policy);
    }
    Ok(AuthorizationSnapshot {
        revision,
        charged_entries: entries,
        charged_bytes: bytes,
        users,
        roles,
        memberships,
        policies,
    })
}

pub(super) fn session(row: QueryResult) -> Result<AuthenticatedSession, AuthError> {
    let id: String = row.try_get("", "session_id").map_err(AuthError::storage)?;
    Ok(AuthenticatedSession {
        session_id: Uuid::parse_str(&id).map_err(|_| AuthError::InvalidRequest)?,
        user_id: row.try_get("", "user_id").map_err(AuthError::storage)?,
        username: row.try_get("", "username").map_err(AuthError::storage)?,
        credential_generation: row
            .try_get("", "credential_generation")
            .map_err(AuthError::storage)?,
        policy_revision: row
            .try_get("", "policy_revision")
            .map_err(AuthError::storage)?,
        created_at: row.try_get("", "created_at").map_err(AuthError::storage)?,
        expires_at: row.try_get("", "expires_at").map_err(AuthError::storage)?,
        bootstrap_required: row
            .try_get::<i64>("", "bootstrap_required")
            .map_err(AuthError::storage)?
            != 0,
    })
}
