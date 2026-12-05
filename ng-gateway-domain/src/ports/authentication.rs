//! Durable session and identity operations of the installed authentication owner.

use crate::{
    authentication::{AuthenticatedPrincipal, IdentityMutation},
    domain::auth_session::{
        AuthenticatedSession, AuthenticationWriteLimits, AuthorizationSnapshot, CredentialSnapshot,
        SessionIssue, SessionRegistration,
    },
    error::auth::AuthError,
};
use async_trait::async_trait;
use ng_gateway_runtime::{
    admission::DataLease,
    allocation::{BackingOwner, Shared},
};
use uuid::Uuid;

/// Storage operations admitted by the host authentication service.
#[async_trait]
pub trait AuthenticationStore: Send + Sync {
    /// Read the identity of the original boot installation.
    async fn boot_installation_id(&self) -> Result<Uuid, AuthError>;

    /// Bind the signing identity and invalidate old sessions on material change.
    async fn bind_signing_identity(
        &self,
        digest: String,
        limits: AuthenticationWriteLimits,
    ) -> Result<(), AuthError>;

    /// Read the seeded administrator credential without granting authority.
    async fn bootstrap_credential(&self) -> Result<Option<CredentialSnapshot>, AuthError>;

    /// Replace a still-matching bootstrap hash without completing bootstrap.
    async fn install_bootstrap_hash(
        &self,
        user_id: i32,
        old_hash: String,
        new_hash: String,
        limits: AuthenticationWriteLimits,
    ) -> Result<bool, AuthError>;

    /// Update the still-current credential generation and revoke its old sessions.
    async fn change_password(
        &self,
        user_id: i32,
        old_hash: String,
        new_hash: String,
        generation: i64,
        limits: AuthenticationWriteLimits,
    ) -> Result<(), AuthError>;

    /// Sample the exact enabled credential before proof of possession.
    async fn credential(&self, username: &str) -> Result<Option<CredentialSnapshot>, AuthError>;

    /// Read a consistent role and permission graph with the original size limits.
    async fn authorization_snapshot(
        &self,
        max_entries: usize,
        max_bytes: usize,
    ) -> Result<AuthorizationSnapshot, AuthError>;

    /// Create the proved session or return the same still-valid login intent.
    async fn issue(
        &self,
        registration: SessionRegistration,
        limits: AuthenticationWriteLimits,
    ) -> Result<SessionIssue, AuthError>;

    /// Observe the currently charged durable session slots.
    async fn active_session_count(&self, now: i64) -> Result<usize, AuthError>;

    /// Verify the current durable session under the exact persisted expiry and user.
    async fn validate(
        &self,
        id: Uuid,
        user_id: i32,
        expires_at: i64,
        now: i64,
    ) -> Result<Option<AuthenticatedSession>, AuthError>;

    /// Revoke only the session named by the authenticated caller.
    async fn revoke(&self, id: Uuid, user_id: i32, now: i64) -> Result<(), AuthError>;

    /// Read the current committed authorization revision.
    async fn policy_revision(&self) -> Result<i64, AuthError>;

    /// Commit an authorized identity mutation and verify its graph in one writer transaction.
    async fn apply_identity(
        &self,
        principal: &AuthenticatedPrincipal,
        revision: i64,
        mutation: BackingOwner<IdentityMutation, Shared<DataLease>>,
        limits: AuthenticationWriteLimits,
    ) -> Result<(), AuthError>;
}
