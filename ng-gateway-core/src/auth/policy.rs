//! Bounded immutable role grants, keyed by stable SQL identity and explicit namespace.
use chrono::Utc;
use ng_gateway_domain::{
    authentication::{AuthorizationDecision, EffectivePermissionProjection, Permission},
    domain::{
        auth_session::{AuthorizationSnapshot, AuthorizationUser},
        resource_quota::{
            authorization_policy::AuthorizationPolicyQuotaSnapshot, QuotaAmount, QuotaUsage,
        },
    },
    error::auth::AuthError,
    rbac::SYSTEM_ADMIN_ROLE_CODE,
    settings::AuthorizationPolicyQuotaLimits,
};
use sha2::{Digest, Sha256};
use std::{
    collections::{HashMap, HashSet},
    sync::atomic::{AtomicU64, AtomicUsize, Ordering},
};
use uuid::Uuid;

// The model permits exact names and flat membership only. There is no expression
// evaluator, username bypass, wildcard expansion or second mutable role authority.
type Grants = HashMap<String, HashMap<String, HashSet<String>>>;
pub(super) struct PolicySnapshot {
    pub revision: i64,
    charged_entries: usize,
    charged_bytes: usize,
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
            charged_entries: snapshot.charged_entries,
            charged_bytes: snapshot.charged_bytes,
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

    /// Evaluate authorization and compute the canonical SHA-256 effective permission projection
    /// key over `(policy_generation, effective_visibility_outcomes)` without hashing raw role codes
    /// or user identifiers (P06.16, P06.20).
    pub fn effective_projection(
        &self,
        user_id: i32,
        generation: i64,
        permission: &Permission,
    ) -> Result<EffectivePermissionProjection, AuthError> {
        let user = self.users.get(&user_id).ok_or(AuthError::InvalidSession)?;
        let identity_valid = user.generation == generation && !user.bootstrap_required;
        let allowed = identity_valid && self.permits(user_id, permission);
        let mut hasher = Sha256::new();
        hasher.update(b"ng-gateway:ws-effective-projection:v1\0");
        hasher.update(self.revision.to_le_bytes());
        hasher.update([u8::from(allowed)]);
        self.hash_effective_projection(&mut hasher, user_id, identity_valid, permission);
        let digest = hasher.finalize();
        let mut cache_projection_key = [0u8; 32];
        cache_projection_key.copy_from_slice(&digest);
        Ok(EffectivePermissionProjection {
            allowed,
            policy_generation: self
                .revision
                .try_into()
                .map_err(|_| AuthError::InvalidSession)?,
            cache_projection_key,
        })
    }

    /// Deterministically hash the effective visibility outcomes of `permission` without leaking
    /// raw role names or user IDs into the cache key.
    fn hash_effective_projection(
        &self,
        hasher: &mut Sha256,
        user_id: i32,
        identity_valid: bool,
        permission: &Permission,
    ) {
        match permission {
            Permission::All(children) => {
                hasher.update(b"all:");
                hasher.update((children.len() as u64).to_le_bytes());
                for child in children {
                    self.hash_effective_projection(hasher, user_id, identity_valid, child);
                }
            }
            Permission::Any(children) => {
                // Hash the canonical effective capability targets and the overall effective grant
                // rather than which specific role code satisfied the disjunction.
                let granted = identity_valid && self.permits(user_id, permission);
                hasher.update(b"any:");
                hasher.update([u8::from(granted)]);
                let mut targets = Vec::new();
                collect_effective_targets(children, &mut targets);
                targets.sort_unstable();
                targets.dedup();
                hasher.update((targets.len() as u64).to_le_bytes());
                for target in targets {
                    hasher.update((target.len() as u64).to_le_bytes());
                    hasher.update(target.as_bytes());
                }
            }
            Permission::AnyRole(_) => {
                let granted = identity_valid && self.permits(user_id, permission);
                hasher.update(b"role_gate:");
                hasher.update([u8::from(granted)]);
            }
            Permission::Resource {
                resource,
                operation,
            } => {
                let granted = identity_valid && self.permits(user_id, permission);
                hasher.update(b"res:");
                hasher.update([u8::from(granted)]);
                hasher.update((resource.len() as u64).to_le_bytes());
                hasher.update(resource.as_bytes());
                hasher.update((operation.len() as u64).to_le_bytes());
                hasher.update(operation.as_bytes());
            }
            Permission::Scope(scope) => {
                let granted = identity_valid && self.permits(user_id, permission);
                hasher.update(b"scope:");
                hasher.update([u8::from(granted)]);
                hasher.update((scope.len() as u64).to_le_bytes());
                hasher.update(scope.as_bytes());
            }
        }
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

/// Collect canonical resource/scope targets from a `Permission::Any` tree, deliberately excluding
/// raw role codes so different roles granting identical effective visibility share cache keys.
fn collect_effective_targets(permissions: &[Permission], out: &mut Vec<String>) {
    for perm in permissions {
        match perm {
            Permission::Any(children) | Permission::All(children) => {
                collect_effective_targets(children, out);
            }
            Permission::AnyRole(_) => {}
            Permission::Resource {
                resource,
                operation,
            } => {
                out.push(format!("r:{resource}:{operation}"));
            }
            Permission::Scope(scope) => {
                out.push(format!("s:{scope}"));
            }
        }
    }
}

/// Original authorization stages with independent capacity decisions.
pub(super) enum PolicyLimit {
    Input,
    GraphWrite,
    GraphLoad,
}

/// Counters of the actual authorization service and its immutable current graph.
#[derive(Default)]
pub(super) struct PolicyQuota {
    entries_peak: AtomicUsize,
    bytes_peak: AtomicUsize,
    input_refusals: AtomicU64,
    write_refusals: AtomicU64,
    load_refusals: AtomicU64,
}

impl PolicyQuota {
    pub fn observe(&self, graph: &PolicySnapshot) {
        if graph.charged_entries > self.entries_peak.load(Ordering::Relaxed) {
            self.entries_peak
                .fetch_max(graph.charged_entries, Ordering::Relaxed);
        }
        if graph.charged_bytes > self.bytes_peak.load(Ordering::Relaxed) {
            self.bytes_peak
                .fetch_max(graph.charged_bytes, Ordering::Relaxed);
        }
    }

    pub fn refuse(&self, limit: PolicyLimit) {
        let counter = match limit {
            PolicyLimit::Input => &self.input_refusals,
            PolicyLimit::GraphWrite => &self.write_refusals,
            PolicyLimit::GraphLoad => &self.load_refusals,
        };
        let _ = counter.try_update(Ordering::Relaxed, Ordering::Relaxed, |value| {
            Some(value.saturating_add(1))
        });
    }

    pub fn sample(
        &self,
        owner_id: Uuid,
        accepting: bool,
        graph: &PolicySnapshot,
        limits: AuthorizationPolicyQuotaLimits,
    ) -> Option<AuthorizationPolicyQuotaSnapshot> {
        let usage = |used: usize, limit: usize, peak: &AtomicUsize| QuotaUsage {
            limit: limit.into(),
            used: used.into(),
            peak: peak.load(Ordering::Relaxed).max(used).into(),
            available: limit.saturating_sub(used).into(),
        };
        Some(AuthorizationPolicyQuotaSnapshot {
            owner_id,
            policy_revision: QuotaAmount(u64::try_from(graph.revision).ok()?),
            sampled_at: Utc::now(),
            accepting,
            entries: usage(
                graph.charged_entries,
                limits.max_policy_entries,
                &self.entries_peak,
            ),
            input_bytes: usage(
                graph.charged_bytes,
                limits.max_policy_bytes,
                &self.bytes_peak,
            ),
            refused_input: QuotaAmount(self.input_refusals.load(Ordering::Relaxed)),
            refused_graph_write: QuotaAmount(self.write_refusals.load(Ordering::Relaxed)),
            refused_graph_load: QuotaAmount(self.load_refusals.load(Ordering::Relaxed)),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ng_gateway_domain::domain::auth_session::{AuthorizationPolicy, AuthorizationRole};

    #[test]
    fn role_membership_generation_and_permission_namespaces_are_independent(
    ) -> Result<(), AuthError> {
        let snapshot = PolicySnapshot::new(AuthorizationSnapshot {
            revision: 4,
            charged_entries: 6,
            charged_bytes: 0,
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

    /// Two users with distinct role names granting identical effective device monitor visibility
    /// share the exact same `cache_projection_key`, while policy generation advance or revocation
    /// isolates the projection immediately (P06.16, P06.20).
    #[test]
    fn effective_projection_shares_across_roles_and_isolates_policy_generation_or_revocation(
    ) -> Result<(), AuthError> {
        let build = |revision: i64, revoke_viewer: bool| -> Result<PolicySnapshot, AuthError> {
            let mut policies = vec![
                AuthorizationPolicy {
                    role: "PLANT_VIEWER".into(),
                    object: "monitor:read".into(),
                    action: "access".into(),
                    kind: "scope".into(),
                },
                AuthorizationPolicy {
                    role: "PLANT_VIEWER".into(),
                    object: "device:7:read".into(),
                    action: "access".into(),
                    kind: "scope".into(),
                },
            ];
            if revoke_viewer {
                policies.pop();
            }
            PolicySnapshot::new(AuthorizationSnapshot {
                revision,
                charged_entries: 6,
                charged_bytes: 512,
                users: vec![
                    AuthorizationUser {
                        user_id: 1,
                        generation: 1,
                        bootstrap_required: false,
                    },
                    AuthorizationUser {
                        user_id: 2,
                        generation: 1,
                        bootstrap_required: false,
                    },
                ],
                roles: vec![
                    AuthorizationRole {
                        role_id: 1,
                        code: "SYSTEM_ADMIN".into(),
                    },
                    AuthorizationRole {
                        role_id: 2,
                        code: "PLANT_VIEWER".into(),
                    },
                ],
                memberships: vec![(1, 1), (2, 2)],
                policies,
            })
        };

        let monitor_dev7 = Permission::All(vec![
            Permission::Any(vec![
                Permission::AnyRole(vec!["SYSTEM_ADMIN".into()]),
                Permission::Scope("monitor:read".into()),
            ]),
            Permission::Any(vec![
                Permission::AnyRole(vec!["SYSTEM_ADMIN".into()]),
                Permission::Scope("device:7:read".into()),
            ]),
        ]);

        let rev1 = build(1, false)?;
        let admin_p1 = rev1.effective_projection(1, 1, &monitor_dev7)?;
        let viewer_p1 = rev1.effective_projection(2, 1, &monitor_dev7)?;
        assert!(admin_p1.allowed && viewer_p1.allowed);
        assert_eq!(admin_p1.policy_generation.get(), 1);
        assert_eq!(
            admin_p1.cache_projection_key, viewer_p1.cache_projection_key,
            "different role names with identical effective visibility must share projection key"
        );

        let rev2 = build(2, false)?;
        let admin_p2 = rev2.effective_projection(1, 1, &monitor_dev7)?;
        assert_ne!(
            admin_p1.cache_projection_key, admin_p2.cache_projection_key,
            "policy generation advance must change projection key"
        );

        let rev3_revoked = build(3, true)?;
        let admin_p3 = rev3_revoked.effective_projection(1, 1, &monitor_dev7)?;
        let viewer_p3 = rev3_revoked.effective_projection(2, 1, &monitor_dev7)?;
        assert!(admin_p3.allowed);
        assert!(!viewer_p3.allowed);
        assert_ne!(
            admin_p3.cache_projection_key, viewer_p3.cache_projection_key,
            "revoked user must never share projection key with authorized user"
        );
        Ok(())
    }
}
