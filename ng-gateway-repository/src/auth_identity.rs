//! Identity writes commit against the same authorization revision used by the host.
use crate::persistence::{
    auth_session::authorization_snapshot_in,
    integer_enum::{RoleType, Status},
    resource_quota::unresolved_in,
    role, user,
};
use ng_gateway_domain::{
    authentication::{AuthenticatedPrincipal, IdentityMutation},
    domain::resource_quota::authorization_policy::AuthorizationPolicyQuotaPatch,
    enums::role::RoleType as DomainRoleType,
    error::auth::AuthError,
};
use sea_orm::{
    ActiveModelTrait, ConnectionTrait, DatabaseBackend, DatabaseTransaction, EntityTrait, Statement,
};
use uuid::Uuid;

/// Transactional mutations of credentials, typed role membership and declared role grants.
pub struct AuthIdentityRepository;
impl AuthIdentityRepository {
    /// Revalidate an evaluated immutable policy against this writer's live session.
    /// The caller owns the transaction and already holds SQLite's writer fence.
    pub(crate) async fn guard_authorized_session(
        transaction: &DatabaseTransaction,
        principal: &AuthenticatedPrincipal,
        policy_revision: i64,
    ) -> Result<(), AuthError> {
        let id = Uuid::parse_str(&principal.claims.jti).map_err(|_| AuthError::InvalidSession)?;
        let allowed=transaction.query_one_raw(Statement::from_sql_and_values(DatabaseBackend::Sqlite,
            "SELECT 1 AS allowed FROM auth_policy_state p,auth_session s JOIN user u ON u.id=s.user_id JOIN auth_user_state a ON a.user_id=u.id WHERE p.id=1 AND p.revision=? AND s.session_id=? AND s.user_id=? AND s.credential_generation=? AND a.generation=s.credential_generation AND u.status=0 AND a.bootstrap_required=0 AND s.revoked_at IS NULL AND s.expires_at=? AND s.created_at<=unixepoch() AND s.expires_at>unixepoch()",
            vec![policy_revision.into(),id.to_string().into(),principal.user_id.into(),principal.credential_generation.into(),principal.claims.exp.into()],
        )).await.map_err(AuthError::storage)?.is_some();
        if !allowed {
            return Err(AuthError::Forbidden);
        }
        Ok(())
    }
    /// The host hashes password-bearing fields before passing the bounded mutation here.
    pub(crate) async fn apply_in(
        transaction: &DatabaseTransaction,
        principal: &AuthenticatedPrincipal,
        revision: i64,
        mutation: IdentityMutation,
        max_policy_entries: usize,
        max_policy_bytes: usize,
    ) -> Result<(), AuthError> {
        // Obtain the writer before the revision/session checks; no stale read is upgraded later.
        transaction
            .execute_raw(Statement::from_string(
                DatabaseBackend::Sqlite,
                "UPDATE auth_policy_state SET revision=revision WHERE id=1",
            ))
            .await
            .map_err(AuthError::storage)?;
        Self::guard_authorized_session(transaction, principal, revision).await?;
        let had_administrator = has_administrator(transaction).await?;
        match mutation {
            IdentityMutation::CreateUser(user) => {
                user::ActiveModel::from(user)
                    .insert(transaction)
                    .await
                    .map_err(AuthError::storage)?;
            }
            IdentityMutation::UpdateUser(user) => {
                user::ActiveModel::from(user)
                    .update(transaction)
                    .await
                    .map_err(AuthError::storage)?;
            }
            IdentityMutation::DeleteUser(id) => {
                require_user(transaction, id).await?;
                transaction.execute_raw(Statement::from_sql_and_values(DatabaseBackend::Sqlite,
                    "DELETE FROM relation WHERE (from_type='USER' AND from_id=?) OR (to_type='USER' AND to_id=?)", [id.into(),id.into()])).await.map_err(AuthError::storage)?;
                user::Entity::delete_by_id(id)
                    .exec(transaction)
                    .await
                    .map_err(AuthError::storage)?;
            }
            IdentityMutation::ResetPassword { user_id, password } => {
                require_user(transaction, user_id).await?;
                transaction
                    .execute_raw(Statement::from_sql_and_values(
                        DatabaseBackend::Sqlite,
                        "UPDATE user SET password=? WHERE id=?",
                        [password.into(), user_id.into()],
                    ))
                    .await
                    .map_err(AuthError::storage)?;
                transaction
                    .execute_raw(Statement::from_sql_and_values(
                        DatabaseBackend::Sqlite,
                        "UPDATE auth_user_state SET bootstrap_required=1 WHERE user_id=?",
                        [user_id.into()],
                    ))
                    .await
                    .map_err(AuthError::storage)?;
            }
            IdentityMutation::SetUserStatus(status) => {
                require_user(transaction, status.id).await?;
                user::ActiveModel::from(status)
                    .update(transaction)
                    .await
                    .map_err(AuthError::storage)?;
            }
            IdentityMutation::CreateRole(role) => {
                if role.r#type != DomainRoleType::Custom {
                    return Err(AuthError::InvalidRequest);
                }
                role::ActiveModel::from(role)
                    .insert(transaction)
                    .await
                    .map_err(AuthError::storage)?;
            }
            IdentityMutation::UpdateRole(role) => {
                let old = require_custom_role(transaction, role.id).await?;
                if role.r#type != DomainRoleType::Custom {
                    return Err(AuthError::InvalidRequest);
                }
                transaction
                    .execute_raw(Statement::from_sql_and_values(
                        DatabaseBackend::Sqlite,
                        "UPDATE casbin SET v0=? WHERE ptype='p' AND v0=?",
                        [role.code.clone().into(), old.code.into()],
                    ))
                    .await
                    .map_err(AuthError::storage)?;
                role::ActiveModel::from(role)
                    .update(transaction)
                    .await
                    .map_err(AuthError::storage)?;
            }
            IdentityMutation::DeleteRole(id) => {
                let role = require_custom_role(transaction, id).await?;
                transaction
                    .execute_raw(Statement::from_sql_and_values(
                        DatabaseBackend::Sqlite,
                        "DELETE FROM casbin WHERE ptype='p' AND v0=?",
                        [role.code.into()],
                    ))
                    .await
                    .map_err(AuthError::storage)?;
                transaction.execute_raw(Statement::from_sql_and_values(DatabaseBackend::Sqlite,
                    "DELETE FROM relation WHERE (from_type='ROLE' AND from_id=?) OR (to_type='ROLE' AND to_id=?)", [id.into(),id.into()])).await.map_err(AuthError::storage)?;
                role::Entity::delete_by_id(id)
                    .exec(transaction)
                    .await
                    .map_err(AuthError::storage)?;
            }
            IdentityMutation::SetRoleStatus(status) => {
                require_custom_role(transaction, status.id).await?;
                role::ActiveModel::from(status)
                    .update(transaction)
                    .await
                    .map_err(AuthError::storage)?;
            }
            IdentityMutation::SetUserRoles { user_id, role_ids } => {
                require_user(transaction, user_id).await?;
                for id in &role_ids {
                    let role = role::Entity::find_by_id(*id)
                        .one(transaction)
                        .await
                        .map_err(AuthError::storage)?
                        .ok_or(AuthError::InvalidRequest)?;
                    if role.status != Status::Enabled {
                        return Err(AuthError::InvalidRequest);
                    }
                }
                transaction.execute_raw(Statement::from_sql_and_values(DatabaseBackend::Sqlite,
                    "DELETE FROM relation WHERE from_type='USER' AND from_id=? AND to_type='ROLE' AND type='contains'", [user_id.into()])).await.map_err(AuthError::storage)?;
                for id in role_ids {
                    transaction.execute_raw(Statement::from_sql_and_values(DatabaseBackend::Sqlite,
                    "INSERT INTO relation(from_id,from_type,to_id,to_type,type) VALUES(?,'USER',?,'ROLE','contains')", [user_id.into(),id.into()])).await.map_err(AuthError::storage)?;
                }
            }
            IdentityMutation::SetRolePermissions {
                role_id,
                permissions,
            } => {
                let role = require_custom_role(transaction, role_id).await?;
                transaction
                    .execute_raw(Statement::from_sql_and_values(
                        DatabaseBackend::Sqlite,
                        "DELETE FROM casbin WHERE ptype='p' AND v0=?",
                        [role.code.clone().into()],
                    ))
                    .await
                    .map_err(AuthError::storage)?;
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
                        .await
                        .map_err(AuthError::storage)?;
                }
            }
        }
        if had_administrator && !has_administrator(transaction).await? {
            return Err(AuthError::LastAdministrator);
        }
        // The same SQLite writer that registers restart intent orders this mutation.
        // Maintain a graph that fits both the installed policy and the pending boot.
        let pending = unresolved_in::<AuthorizationPolicyQuotaPatch>(transaction)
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
        authorization_snapshot_in(transaction, entries, bytes).await?;
        Ok(())
    }
}

async fn require_user(db: &DatabaseTransaction, id: i32) -> Result<(), AuthError> {
    user::Entity::find_by_id(id)
        .one(db)
        .await
        .map_err(AuthError::storage)?
        .ok_or(AuthError::InvalidRequest)?;
    Ok(())
}
async fn require_custom_role(db: &DatabaseTransaction, id: i32) -> Result<role::Model, AuthError> {
    let role = role::Entity::find_by_id(id)
        .one(db)
        .await
        .map_err(AuthError::storage)?
        .ok_or(AuthError::InvalidRequest)?;
    if role.r#type != RoleType::Custom {
        return Err(AuthError::Forbidden);
    }
    Ok(role)
}

async fn has_administrator(db: &DatabaseTransaction) -> Result<bool, AuthError> {
    Ok(db.query_one_raw(Statement::from_string(DatabaseBackend::Sqlite,
        "SELECT 1 AS enabled FROM user u JOIN auth_user_state a ON a.user_id=u.id JOIN relation m ON m.from_type='USER' AND m.from_id=u.id AND m.to_type='ROLE' AND m.type='contains' JOIN role r ON r.id=m.to_id WHERE u.status=0 AND a.bootstrap_required=0 AND r.status=0 AND r.code='SYSTEM_ADMIN' LIMIT 1")).await.map_err(AuthError::storage)?.is_some())
}
