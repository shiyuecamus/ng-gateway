//! Shared authentication and authorization authority for HTTP, streams and controls.

use crate::{
    domain::{
        auth::{Claims, LoginAttempt, LoginOutcome},
        role::{ChangeRoleStatus, NewRole, UpdateRole},
        user::{ChangeUserStatus, NewUser, UpdateUser},
    },
    enums::common::{EntityType, Operation},
    error::auth::AuthError,
    rbac,
    web::input::RequestInput,
};
use async_trait::async_trait;
use ng_gateway_models::generation::PolicyGeneration;
use ng_gateway_sdk::cancellation::Authority;
use std::{fmt::Debug, sync::Arc};
use tokio::sync::watch;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;
use watch::Receiver;

/// A newly seeded account has no usable password until protected bootstrap completes.
pub const UNINITIALIZED_PASSWORD: &str = "bootstrap:uninitialized";

/// Permission namespaces are explicit; API, resource and scope policies do not alias.
#[derive(Clone, Debug)]
pub enum Permission {
    /// Evaluate alternatives against one immutable authorization revision.
    Any(Vec<Permission>),
    /// Every permission must hold in the same immutable snapshot.
    All(Vec<Permission>),
    /// At least one of these enabled canonical role codes must belong to the user.
    AnyRole(Vec<String>),
    /// An operation on one declared resource type.
    Resource { resource: String, operation: String },
    /// Access to one named scope.
    Scope(String),
}

/// A decision is tied to the graph revision used by a durable dispatch grant.
#[derive(Clone, Copy, Debug)]
pub struct AuthorizationDecision {
    /// Whether the exact permission is currently held.
    pub allowed: bool,
    /// Credential identity observed while evaluating the permission.
    pub credential_generation: i64,
    /// Transactional permission graph version.
    pub policy_revision: i64,
}

/// Lock-free effective permission projection used by WebSocket admission and shared body caching.
///
/// `cache_projection_key` is a canonical SHA-256 digest over `(policy_generation, visibility_profile,
/// normalized_effective_grants)` — never raw role names or user identifiers — so subscribers with
/// identical effective visibility share serialized bodies while differing projections remain isolated.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct EffectivePermissionProjection {
    /// Whether all requested permissions are currently authorized.
    pub allowed: bool,
    /// Active transactional authorization policy generation (`PolicyGeneration`).
    pub policy_generation: PolicyGeneration,
    /// Canonical SHA-256 effective permission projection key for `SharedWsBodyCache`.
    pub cache_projection_key: [u8; 32],
}

/// Validated server authority is separate from serialized JWT claims.
#[derive(Clone, Debug)]
pub struct AuthenticatedPrincipal {
    pub user_id: i32,
    pub claims: Claims,
    pub credential_generation: i64,
    pub bootstrap_required: bool,
}

/// Fixed authorization facts needed at a write, detached from the presentation claims.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SessionProof {
    /// Signed session identifier bound to the durable session row.
    pub session_id: Uuid,
    /// Authenticated user owning the session.
    pub user_id: i32,
    /// Credential generation observed when the token was authenticated.
    pub generation: i64,
    /// Signed expiry in Unix seconds, checked again in the mutation transaction.
    pub expires_at: i64,
}

impl TryFrom<&AuthenticatedPrincipal> for SessionProof {
    type Error = AuthError;
    fn try_from(principal: &AuthenticatedPrincipal) -> Result<Self, Self::Error> {
        Ok(Self {
            session_id: Uuid::parse_str(&principal.claims.jti)
                .map_err(|_| AuthError::InvalidSession)?,
            user_id: principal.user_id,
            generation: principal.credential_generation,
            expires_at: principal.claims.exp,
        })
    }
}

/// Proof of one current authorization decision for the requested initial channel state.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ChannelCreationGrant {
    /// Durable session identity and generation checked before insertion.
    pub session: SessionProof,
    /// Authorization policy revision that granted the combined operation.
    pub policy_revision: i64,
}

impl ChannelCreationGrant {
    /// Keep only the fixed facts needed by the writer, never caller-supplied claims.
    pub fn granted(
        principal: &AuthenticatedPrincipal,
        decision: AuthorizationDecision,
    ) -> Result<Self, AuthError> {
        if !decision.allowed
            || principal.bootstrap_required
            || decision.credential_generation != principal.credential_generation
        {
            return Err(AuthError::Forbidden);
        }
        Ok(Self {
            session: SessionProof::try_from(principal)?,
            policy_revision: decision.policy_revision,
        })
    }
}

/// Live transports retain the lease; the authority keeps only a weak reference.
#[derive(Debug)]
pub struct AuthenticatedSessionLease {
    pub principal: AuthenticatedPrincipal,
    /// Original process-domain authority retained by every live session consumer.
    pub cancellation: Authority,
}

/// A registered control retains user authority, independently of login session lifetime.
#[derive(Debug)]
pub struct ControlAuthorizationLease {
    /// Immutable SQL user identity.
    pub user_id: i32,
    /// Credential version at admission; passwords and status changes invalidate it.
    pub credential_generation: i64,
    /// Exact operation permission, including explicit alternatives.
    pub permission: Permission,
    /// Revokes future native sends; previously submitted effects remain evidence.
    pub cancellation: CancellationToken,
    // The same execution reservation survives as long as this authority is retained.
    _execution: Box<dyn Debug + Send + Sync>,
}

impl ControlAuthorizationLease {
    /// Retain the already admitted execution while creating its credential lease.
    pub fn new(
        principal: &AuthenticatedPrincipal,
        permission: Permission,
        execution: Box<dyn Debug + Send + Sync>,
    ) -> Self {
        Self {
            user_id: principal.user_id,
            credential_generation: principal.credential_generation,
            permission,
            cancellation: CancellationToken::new(),
            _execution: execution,
        }
    }
}

/// The session is required until the operation's first durable registration.
#[derive(Clone, Copy, Debug)]
pub struct ControlRegistrationSession {
    pub session_id: Uuid,
    pub user_id: i32,
    pub credential_generation: i64,
}
impl TryFrom<&AuthenticatedPrincipal> for ControlRegistrationSession {
    type Error = AuthError;
    fn try_from(principal: &AuthenticatedPrincipal) -> Result<Self, Self::Error> {
        Ok(Self {
            session_id: Uuid::parse_str(&principal.claims.jti)
                .map_err(|_| AuthError::InvalidSession)?,
            user_id: principal.user_id,
            credential_generation: principal.credential_generation,
        })
    }
}

/// A dispatch transaction must still observe this authorization revision and credential.
#[derive(Clone, Copy, Debug)]
pub struct DispatchAuthorization {
    pub user_id: i32,
    pub credential_generation: i64,
    pub policy_revision: i64,
}

impl Permission {
    /// Standard management/control authority shared by endpoint and dispatch checks.
    pub fn operation(resource: EntityType, operation: Operation, scope: &str) -> Self {
        Self::Any(vec![
            Self::AnyRole(vec![rbac::SYSTEM_ADMIN_ROLE_CODE.into()]),
            Self::Resource {
                resource: resource.to_string(),
                operation: operation.to_string(),
            },
            Self::Scope(scope.into()),
        ])
    }
}

/// Concrete identity changes are owned through commit, revocation and stream notification.
/// Password-bearing variants deliberately do not implement Debug or Serialize.
pub enum IdentityMutation {
    CreateUser(NewUser),
    UpdateUser(UpdateUser),
    DeleteUser(i32),
    ResetPassword {
        user_id: i32,
        password: String,
    },
    SetUserStatus(ChangeUserStatus),
    CreateRole(NewRole),
    UpdateRole(UpdateRole),
    DeleteRole(i32),
    SetRoleStatus(ChangeRoleStatus),
    SetUserRoles {
        user_id: i32,
        role_ids: Vec<i32>,
    },
    SetRolePermissions {
        role_id: i32,
        permissions: Vec<RolePermission>,
    },
}

/// A stored role grant has an explicit namespace; no executable expression is accepted.
#[derive(Clone, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct RolePermission {
    pub kind: String,
    pub resource: String,
    pub operation: String,
}

impl IdentityMutation {
    /// Identity grants and role editing are administrative authority, not ordinary user editing.
    pub fn permission(&self) -> Permission {
        match self {
            Self::CreateUser(_) => {
                Permission::operation(EntityType::User, Operation::Create, "user:create")
            }
            Self::UpdateUser(_) | Self::SetUserStatus(_) => {
                Permission::operation(EntityType::User, Operation::Write, "user:write")
            }
            Self::DeleteUser(_) => {
                Permission::operation(EntityType::User, Operation::Delete, "user:delete")
            }
            Self::ResetPassword { .. } => Permission::operation(
                EntityType::User,
                Operation::ResetPassword,
                "user:reset-password",
            ),
            _ => Permission::AnyRole(vec![rbac::SYSTEM_ADMIN_ROLE_CODE.into()]),
        }
    }
}

/// The gateway owns cryptographic work, credential state and live session revocation.
#[async_trait]
pub trait AuthenticationAuthority: Send + Sync {
    /// Validate bounded credentials and persist an idempotent login before minting a token.
    async fn login(
        &self,
        request: RequestInput<LoginAttempt>,
    ) -> RequestInput<Result<LoginOutcome, AuthError>>;
    /// Validate signature and the matching persisted active session.
    async fn authenticate(&self, token: &str) -> Result<AuthenticatedPrincipal, AuthError>;
    /// Revoke an ordinary session without retracting already registered control intent.
    async fn logout(&self, principal: &AuthenticatedPrincipal) -> Result<(), AuthError>;
    /// Change only the authenticated principal's credential and finish bootstrap.
    async fn change_password(
        &self,
        principal: &AuthenticatedPrincipal,
        passwords: RequestInput<(String, String)>,
    ) -> RequestInput<Result<(), AuthError>>;
    /// Commit a permission/identity change and complete live revocation despite caller cancellation.
    async fn mutate(
        &self,
        principal: &AuthenticatedPrincipal,
        mutation: RequestInput<IdentityMutation>,
    ) -> RequestInput<Result<(), AuthError>>;
    /// Evaluate current enabled membership using immutable user identity.
    async fn authorize(
        &self,
        user_id: i32,
        credential_generation: i64,
        permission: &Permission,
    ) -> Result<AuthorizationDecision, AuthError>;
    /// Evaluate current authorization and canonical cache projection from the lock-free published
    /// policy snapshot with zero mutex contention and zero database I/O (P06.16, P06.18, P06.20).
    ///
    /// Fails closed if the service is shutting down, the session lease is cancelled or expired,
    /// or no published policy snapshot is currently installed.
    fn effective_projection(
        &self,
        lease: &AuthenticatedSessionLease,
        permission: &Permission,
    ) -> Result<EffectivePermissionProjection, AuthError>;
    /// Observe revocation/expiry of a validated session; stream owners retain the token.
    async fn session_lease(
        &self,
        principal: &AuthenticatedPrincipal,
    ) -> Result<Arc<AuthenticatedSessionLease>, AuthError>;
    /// Retain the original execution reservation and register its control permission independently of the session.
    async fn control_lease(
        &self,
        principal: &AuthenticatedPrincipal,
        permission: Permission,
        execution: Box<dyn Debug + Send + Sync>,
    ) -> Result<Arc<ControlAuthorizationLease>, AuthError>;
    /// Re-evaluate a registered control before a transactional native-stage grant.
    async fn dispatch_authorization(
        &self,
        lease: &ControlAuthorizationLease,
    ) -> Result<DispatchAuthorization, AuthError>;
    /// A policy change wakes streams so they re-evaluate their current permission.
    fn policy_events(&self) -> Receiver<i64>;
    /// Refresh and publish committed authentication changes before acknowledging a mutation.
    async fn refresh(&self) -> Result<(), AuthError>;
    /// Whether installation credentials are ready to admit new control operations.
    fn control_ready(&self) -> bool;
    /// Drain admitted authentication work and revoke streams before database shutdown.
    async fn stop(&self) -> Result<(), AuthError>;
}
