//! Identity writes commit against the same authorization revision used by the host.
use crate::resource_quota::QuotaChange;
use ng_gateway_error::auth::AuthError;
use ng_gateway_models::{
    authentication::{AuthenticatedPrincipal, IdentityMutation},
    domain::resource_quota::authorization_policy::AuthorizationPolicyQuotaPatch,
    entities::{role, user},
    enums::{common::Status, role::RoleType},
};
use sea_orm::{
    ActiveModelTrait, ConnectionTrait, DatabaseBackend, DatabaseConnection, DatabaseTransaction,
    EntityTrait, IntoActiveModel, Statement, TransactionTrait,
};
use uuid::Uuid;

/// Transactional mutations of credentials, typed role membership and declared role grants.
pub struct AuthIdentityRepository;
impl AuthIdentityRepository {
    /// Revalidate an evaluated immutable policy against this writer's live session.
    /// The caller owns the transaction and already holds SQLite's writer fence.
    pub async fn guard_authorized_session(
        transaction: &DatabaseTransaction,
        principal: &AuthenticatedPrincipal,
        policy_revision: i64,
    ) -> Result<(), AuthError> {
        let id = Uuid::parse_str(&principal.claims.jti).map_err(|_| AuthError::InvalidSession)?;
        let allowed=transaction.query_one_raw(Statement::from_sql_and_values(DatabaseBackend::Sqlite,
            "SELECT 1 AS allowed FROM auth_policy_state p,auth_session s JOIN user u ON u.id=s.user_id JOIN auth_user_state a ON a.user_id=u.id WHERE p.id=1 AND p.revision=? AND s.session_id=? AND s.user_id=? AND s.credential_generation=? AND a.generation=s.credential_generation AND u.status=0 AND a.bootstrap_required=0 AND s.revoked_at IS NULL AND s.expires_at=? AND s.created_at<=unixepoch() AND s.expires_at>unixepoch()",
            vec![policy_revision.into(),id.to_string().into(),principal.user_id.into(),principal.credential_generation.into(),principal.claims.exp.into()],
        )).await?.is_some();
        if !allowed {
            return Err(AuthError::Forbidden);
        }
        Ok(())
    }
    /// The host hashes password-bearing fields before passing the bounded mutation here.
    pub async fn apply(
        db: &DatabaseConnection,
        principal: &AuthenticatedPrincipal,
        revision: i64,
        mutation: IdentityMutation,
        max_policy_entries: usize,
        max_policy_bytes: usize,
    ) -> Result<(), AuthError> {
        let transaction = db.begin().await?;
        // Obtain the writer before the revision/session checks; no stale read is upgraded later.
        transaction
            .execute_raw(Statement::from_string(
                DatabaseBackend::Sqlite,
                "UPDATE auth_policy_state SET revision=revision WHERE id=1",
            ))
            .await?;
        Self::guard_authorized_session(&transaction, principal, revision).await?;
        let had_administrator = has_administrator(&transaction).await?;
        match mutation {
            IdentityMutation::CreateUser(user) => {
                user.into_active_model().insert(&transaction).await?;
            }
            IdentityMutation::UpdateUser(user) => {
                user.into_active_model().update(&transaction).await?;
            }
            IdentityMutation::DeleteUser(id) => {
                require_user(&transaction, id).await?;
                transaction.execute_raw(Statement::from_sql_and_values(DatabaseBackend::Sqlite,
                    "DELETE FROM relation WHERE (from_type='USER' AND from_id=?) OR (to_type='USER' AND to_id=?)", [id.into(),id.into()])).await?;
                user::Entity::delete_by_id(id).exec(&transaction).await?;
            }
            IdentityMutation::ResetPassword { user_id, password } => {
                require_user(&transaction, user_id).await?;
                transaction
                    .execute_raw(Statement::from_sql_and_values(
                        DatabaseBackend::Sqlite,
                        "UPDATE user SET password=? WHERE id=?",
                        [password.into(), user_id.into()],
                    ))
                    .await?;
                transaction
                    .execute_raw(Statement::from_sql_and_values(
                        DatabaseBackend::Sqlite,
                        "UPDATE auth_user_state SET bootstrap_required=1 WHERE user_id=?",
                        [user_id.into()],
                    ))
                    .await?;
            }
            IdentityMutation::SetUserStatus(status) => {
                require_user(&transaction, status.id).await?;
                status.into_active_model().update(&transaction).await?;
            }
            IdentityMutation::CreateRole(role) => {
                if role.r#type != RoleType::Custom {
                    return Err(AuthError::InvalidRequest);
                }
                role.into_active_model().insert(&transaction).await?;
            }
            IdentityMutation::UpdateRole(role) => {
                let old = require_custom_role(&transaction, role.id).await?;
                if role.r#type != RoleType::Custom {
                    return Err(AuthError::InvalidRequest);
                }
                transaction
                    .execute_raw(Statement::from_sql_and_values(
                        DatabaseBackend::Sqlite,
                        "UPDATE casbin SET v0=? WHERE ptype='p' AND v0=?",
                        [role.code.clone().into(), old.code.into()],
                    ))
                    .await?;
                role.into_active_model().update(&transaction).await?;
            }
            IdentityMutation::DeleteRole(id) => {
                let role = require_custom_role(&transaction, id).await?;
                transaction
                    .execute_raw(Statement::from_sql_and_values(
                        DatabaseBackend::Sqlite,
                        "DELETE FROM casbin WHERE ptype='p' AND v0=?",
                        [role.code.into()],
                    ))
                    .await?;
                transaction.execute_raw(Statement::from_sql_and_values(DatabaseBackend::Sqlite,
                    "DELETE FROM relation WHERE (from_type='ROLE' AND from_id=?) OR (to_type='ROLE' AND to_id=?)", [id.into(),id.into()])).await?;
                role::Entity::delete_by_id(id).exec(&transaction).await?;
            }
            IdentityMutation::SetRoleStatus(status) => {
                require_custom_role(&transaction, status.id).await?;
                status.into_active_model().update(&transaction).await?;
            }
            IdentityMutation::SetUserRoles { user_id, role_ids } => {
                require_user(&transaction, user_id).await?;
                for id in &role_ids {
                    let role = role::Entity::find_by_id(*id)
                        .one(&transaction)
                        .await?
                        .ok_or(AuthError::InvalidRequest)?;
                    if role.status != Status::Enabled {
                        return Err(AuthError::InvalidRequest);
                    }
                }
                transaction.execute_raw(Statement::from_sql_and_values(DatabaseBackend::Sqlite,
                    "DELETE FROM relation WHERE from_type='USER' AND from_id=? AND to_type='ROLE' AND type='contains'", [user_id.into()])).await?;
                for id in role_ids {
                    transaction.execute_raw(Statement::from_sql_and_values(DatabaseBackend::Sqlite,
                    "INSERT INTO relation(from_id,from_type,to_id,to_type,type) VALUES(?,'USER',?,'ROLE','contains')", [user_id.into(),id.into()])).await?;
                }
            }
            IdentityMutation::SetRolePermissions {
                role_id,
                permissions,
            } => {
                let role = require_custom_role(&transaction, role_id).await?;
                transaction
                    .execute_raw(Statement::from_sql_and_values(
                        DatabaseBackend::Sqlite,
                        "DELETE FROM casbin WHERE ptype='p' AND v0=?",
                        [role.code.clone().into()],
                    ))
                    .await?;
                for permission in permissions {
                    transaction
                        .execute_raw(Statement::from_sql_and_values(
                            DatabaseBackend::Sqlite,
                            "INSERT INTO casbin(ptype,v0,v1,v2,v3) VALUES('p',?,?,?,?)",
                            [
                                role.code.clone().into(),
                                permission.resource.into(),
                                permission.operation.into(),
                                permission.kind.into(),
                            ],
                        ))
                        .await?;
                }
            }
        }
        if had_administrator && !has_administrator(&transaction).await? {
            return Err(AuthError::LastAdministrator);
        }
        // The same SQLite writer that registers restart intent orders this mutation.
        // Maintain a graph that fits both the installed policy and the pending boot.
        let pending = QuotaChange::<AuthorizationPolicyQuotaPatch>::unresolved(&transaction)
            .await
            .map_err(|error| {
                AuthError::Unavailable(format!("pending authorization quota: {error}"))
            })?;
        let (entries, bytes) = pending.map_or((max_policy_entries, max_policy_bytes), |change| {
            (
                max_policy_entries.min(change.intent.desired.max_policy_entries),
                max_policy_bytes.min(change.intent.desired.max_policy_bytes),
            )
        });
        super::auth_session::AuthSessionRepository::authorization_snapshot_in(
            &transaction,
            entries,
            bytes,
        )
        .await?;
        transaction.commit().await?;
        Ok(())
    }
}

async fn require_user(db: &DatabaseTransaction, id: i32) -> Result<(), AuthError> {
    user::Entity::find_by_id(id)
        .one(db)
        .await?
        .ok_or(AuthError::InvalidRequest)?;
    Ok(())
}
async fn require_custom_role(db: &DatabaseTransaction, id: i32) -> Result<role::Model, AuthError> {
    let role = role::Entity::find_by_id(id)
        .one(db)
        .await?
        .ok_or(AuthError::InvalidRequest)?;
    if role.r#type != RoleType::Custom {
        return Err(AuthError::Forbidden);
    }
    Ok(role)
}

async fn has_administrator(db: &DatabaseTransaction) -> Result<bool, AuthError> {
    Ok(db.query_one_raw(Statement::from_string(DatabaseBackend::Sqlite,
        "SELECT 1 AS enabled FROM user u JOIN auth_user_state a ON a.user_id=u.id JOIN relation m ON m.from_type='USER' AND m.from_id=u.id AND m.to_type='ROLE' AND m.type='contains' JOIN role r ON r.id=m.to_id WHERE u.status=0 AND a.bootstrap_required=0 AND r.status=0 AND r.code='SYSTEM_ADMIN' LIMIT 1")).await?.is_some())
}
