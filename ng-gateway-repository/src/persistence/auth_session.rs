//! SQLite is authoritative for session issuance, credential races and revocation.

use crate::auth_identity::AuthIdentityRepository;
use async_trait::async_trait;
use ng_gateway_domain::{
    authentication::{AuthenticatedPrincipal, IdentityMutation},
    domain::auth_session::{
        AuthenticatedSession, AuthorizationPolicy, AuthorizationRole, AuthorizationSnapshot,
        AuthorizationUser, CredentialSnapshot, SessionIssue, SessionLimits, SessionRegistration,
    },
    error::auth::AuthError,
    ports::authentication::AuthenticationStore,
};
use sea_orm::{
    ConnectionTrait, DatabaseBackend, DatabaseConnection, DatabaseTransaction, QueryResult,
    Statement, TransactionTrait,
};
use uuid::Uuid;

/// The installed pool shared by credentials, durable sessions and identity writes.
pub(crate) struct SqliteAuthentication {
    db: DatabaseConnection,
}

const SESSION_QUERY: &str = "SELECT s.session_id,s.user_id,s.credential_generation,s.created_at,s.expires_at,u.username,a.bootstrap_required,p.revision AS policy_revision FROM auth_session s JOIN user u ON u.id=s.user_id JOIN auth_user_state a ON a.user_id=u.id JOIN auth_policy_state p ON p.id=1 WHERE s.revoked_at IS NULL AND u.status=0 AND s.credential_generation=a.generation";

impl SqliteAuthentication {
    pub(crate) fn new(db: DatabaseConnection) -> Self {
        Self { db }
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
    async fn bind_signing_identity(&self, digest: &str) -> Result<(), AuthError> {
        if digest.len() != 64 || !digest.bytes().all(|byte| byte.is_ascii_hexdigit()) {
            return Err(AuthError::InvalidRequest);
        }
        let transaction = self.db.begin().await.map_err(AuthError::storage)?;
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
        transaction.commit().await.map_err(AuthError::storage)?;
        Ok(())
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
        old_hash: &str,
        new_hash: &str,
    ) -> Result<bool, AuthError> {
        let transaction = self.db.begin().await.map_err(AuthError::storage)?;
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
        transaction.commit().await.map_err(AuthError::storage)?;
        Ok(changed)
    }

    /// Change the authenticated user's password and invalidate all previous sessions atomically.
    async fn change_password(
        &self,
        user_id: i32,
        old_hash: &str,
        new_hash: &str,
        generation: i64,
    ) -> Result<(), AuthError> {
        let transaction = self.db.begin().await.map_err(AuthError::storage)?;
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
        transaction.commit().await.map_err(AuthError::storage)?;
        Ok(())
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
        limits: &SessionLimits,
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
        let transaction = self.db.begin().await.map_err(AuthError::storage)?;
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
            transaction.commit().await.map_err(AuthError::storage)?;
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
        transaction.commit().await.map_err(AuthError::storage)?;
        Ok(SessionIssue::Created {
            session: result,
            active_sessions: total + 1,
        })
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
        self.db.execute_raw(Statement::from_sql_and_values(DatabaseBackend::Sqlite,
            "UPDATE auth_session SET revoked_at=COALESCE(revoked_at,?) WHERE session_id=? AND user_id=?",
            [now.into(), id.to_string().into(), user_id.into()])).await.map_err(AuthError::storage)?;
        Ok(())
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
        mutation: IdentityMutation,
        max_policy_entries: usize,
        max_policy_bytes: usize,
    ) -> Result<(), AuthError> {
        let transaction = self.db.begin().await.map_err(AuthError::storage)?;
        AuthIdentityRepository::apply_in(
            &transaction,
            principal,
            revision,
            mutation,
            max_policy_entries,
            max_policy_bytes,
        )
        .await?;
        transaction.commit().await.map_err(AuthError::storage)?;
        Ok(())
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
            .saturating_mul(std::mem::size_of::<AuthorizationUser>()),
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
            std::mem::size_of::<AuthorizationRole>().saturating_add(code.len()),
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
        rows.len().saturating_mul(std::mem::size_of::<(i32, i32)>()),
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
            std::mem::size_of::<AuthorizationPolicy>()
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

fn session(row: QueryResult) -> Result<AuthenticatedSession, AuthError> {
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
