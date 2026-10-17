//! Bounded immutable role grants, keyed by stable SQL identity and explicit namespace.
use ng_gateway_error::auth::AuthError;
use ng_gateway_models::{
    authentication::{AuthorizationDecision, Permission},
    constants::SYSTEM_ADMIN_ROLE_CODE,
    domain::auth_session::{AuthorizationSnapshot, AuthorizationUser},
};
use std::collections::{HashMap, HashSet};

// The model permits exact names and flat membership only. There is no expression
// evaluator, username bypass, wildcard expansion or second mutable role authority.
type Grants = HashMap<String, HashMap<String, HashSet<String>>>;
pub(super) struct PolicySnapshot {
    pub revision: i64,
    users: HashMap<i32, AuthorizationUser>,
    roles: HashMap<String, i32>,
    memberships: HashMap<i32, HashSet<i32>>,
    grants: HashMap<i32, Grants>,
}
impl PolicySnapshot {
    pub fn new(snapshot: AuthorizationSnapshot) -> Result<Self, AuthError> {
        let users = snapshot
            .users
            .into_iter()
            .map(|user| (user.user_id, user))
            .collect::<HashMap<_, _>>();
        let role_ids = snapshot
            .roles
            .iter()
            .map(|role| role.role_id)
            .collect::<HashSet<_>>();
        let roles = snapshot
            .roles
            .into_iter()
            .map(|role| (role.code, role.role_id))
            .collect::<HashMap<_, _>>();
        let mut memberships: HashMap<i32, HashSet<i32>> = HashMap::new();
        for (user, role) in snapshot.memberships {
            if !users.contains_key(&user) || !role_ids.contains(&role) {
                return Err(AuthError::Configuration(
                    "membership has no enabled user or role".into(),
                ));
            }
            memberships.entry(user).or_default().insert(role);
        }
        let mut grants: HashMap<i32, Grants> = HashMap::new();
        for policy in snapshot.policies {
            let role = roles
                .get(&policy.role)
                .ok_or_else(|| AuthError::Configuration("permission has no enabled role".into()))?;
            grants
                .entry(*role)
                .or_default()
                .entry(policy.kind)
                .or_default()
                .entry(policy.object)
                .or_default()
                .insert(policy.action);
        }
        Ok(Self {
            revision: snapshot.revision,
            users,
            roles,
            memberships,
            grants,
        })
    }
    pub fn has_ready_administrator(&self) -> bool {
        self.users.values().any(|user| {
            !user.bootstrap_required && self.has_role(user.user_id, SYSTEM_ADMIN_ROLE_CODE)
        })
    }
    pub fn authorize(
        &self,
        user_id: i32,
        generation: i64,
        permission: &Permission,
    ) -> Result<AuthorizationDecision, AuthError> {
        let user = self.users.get(&user_id).ok_or(AuthError::InvalidSession)?;
        Ok(AuthorizationDecision {
            allowed: user.generation == generation
                && !user.bootstrap_required
                && self.permits(user_id, permission),
            credential_generation: user.generation,
            policy_revision: self.revision,
        })
    }
    fn has_role(&self, user: i32, code: &str) -> bool {
        self.roles.get(code).is_some_and(|id| {
            self.memberships
                .get(&user)
                .is_some_and(|roles| roles.contains(id))
        })
    }
    fn grant(&self, user: i32, kind: &str, resource: &str, operation: &str) -> bool {
        self.memberships.get(&user).is_some_and(|roles| {
            roles.iter().any(|role| {
                self.grants
                    .get(role)
                    .and_then(|grants| grants.get(kind))
                    .and_then(|resources| resources.get(resource))
                    .is_some_and(|actions| actions.contains(operation))
            })
        })
    }
    fn permits(&self, user: i32, permission: &Permission) -> bool {
        match permission {
            Permission::All(permissions) => permissions
                .iter()
                .all(|permission| self.permits(user, permission)),
            Permission::Any(permissions) => permissions
                .iter()
                .any(|permission| self.permits(user, permission)),
            Permission::AnyRole(roles) => roles.iter().any(|role| self.has_role(user, role)),
            Permission::Resource {
                resource,
                operation,
            } => self.grant(user, "resource", resource, operation),
            Permission::Scope(scope) => self.grant(user, "scope", scope, "access"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ng_gateway_models::domain::auth_session::{AuthorizationPolicy, AuthorizationRole};

    #[test]
    fn role_membership_generation_and_permission_namespaces_are_independent(
    ) -> Result<(), AuthError> {
        let snapshot = PolicySnapshot::new(AuthorizationSnapshot {
            revision: 4,
            users: vec![
                AuthorizationUser {
                    user_id: 1,
                    generation: 7,
                    bootstrap_required: false,
                },
                AuthorizationUser {
                    user_id: 2,
                    generation: 1,
                    bootstrap_required: false,
                },
            ],
            roles: vec![AuthorizationRole {
                role_id: 3,
                code: "OPERATOR".into(),
            }],
            memberships: vec![(1, 3)],
            policies: vec![
                AuthorizationPolicy {
                    role: "OPERATOR".into(),
                    object: "POINT".into(),
                    action: "WRITE".into(),
                    kind: "api".into(),
                },
                AuthorizationPolicy {
                    role: "OPERATOR".into(),
                    object: "monitor:read".into(),
                    action: "access".into(),
                    kind: "scope".into(),
                },
            ],
        })?;
        assert!(
            snapshot
                .authorize(1, 7, &Permission::Scope("monitor:read".into()))?
                .allowed
        );
        assert!(
            !snapshot
                .authorize(1, 6, &Permission::Scope("monitor:read".into()))?
                .allowed
        );
        assert!(
            !snapshot
                .authorize(2, 1, &Permission::Scope("monitor:read".into()))?
                .allowed
        );
        assert!(
            !snapshot
                .authorize(
                    1,
                    7,
                    &Permission::Resource {
                        resource: "POINT".into(),
                        operation: "WRITE".into()
                    }
                )?
                .allowed
        );
        assert!(
            !snapshot
                .authorize(1, 7, &Permission::AnyRole(vec!["SYSTEM_ADMIN".into()]))?
                .allowed
        );
        Ok(())
    }
}
