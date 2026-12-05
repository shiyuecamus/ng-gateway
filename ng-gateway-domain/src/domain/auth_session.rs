//! Durable authentication identities and resource policy.

use std::time::Instant;
use uuid::Uuid;

/// Password verification input is never serialized or debug-printed.
pub struct CredentialSnapshot {
    pub user_id: i32,
    pub username: String,
    pub password_hash: String,
    pub generation: i64,
    pub bootstrap_required: bool,
}

/// One consistent database image of enabled authorization inputs.
pub struct AuthorizationSnapshot {
    pub revision: i64,
    /// Number of successfully charged source graph inputs.
    pub charged_entries: usize,
    /// Logical bytes successfully charged by the original source load.
    pub charged_bytes: usize,
    pub users: Vec<AuthorizationUser>,
    pub roles: Vec<AuthorizationRole>,
    pub memberships: Vec<(i32, i32)>,
    pub policies: Vec<AuthorizationPolicy>,
}

/// Stable enabled principal, independent of its mutable display/login name.
pub struct AuthorizationUser {
    pub user_id: i32,
    pub generation: i64,
    pub bootstrap_required: bool,
}

/// Enabled role identity and its unique policy code.
pub struct AuthorizationRole {
    pub role_id: i32,
    pub code: String,
}

/// One validated policy in the declared flat-role permission model.
pub struct AuthorizationPolicy {
    pub role: String,
    pub object: String,
    pub action: String,
    pub kind: String,
}

/// Installed authentication limits for the original SQLite operation.
#[derive(Clone, Copy, Debug)]
pub struct AuthenticationWriteLimits {
    /// Original request deadline, when admission belongs to a timed request.
    pub deadline: Option<Instant>,
    /// Policy graph validation row limit.
    pub max_policy_entries: usize,
    /// Policy graph validation retained byte limit.
    pub max_policy_bytes: usize,
    /// Maximum retained active sessions across the gateway.
    pub max_sessions: usize,
    /// Maximum retained active sessions for one user.
    pub max_sessions_per_user: usize,
    /// Maximum token lifetime in seconds, never milliseconds.
    pub max_lifetime_seconds: i64,
}

/// Password proof is bound to the exact row read before expensive verification.
pub struct SessionRegistration {
    /// Server-generated identity; callers never choose their own JWT session ID.
    pub session_id: Uuid,
    /// Client login intent identity, retained across response-loss retries.
    pub request_id: Uuid,
    /// Immutable database principal.
    pub user_id: i32,
    /// Previously verified hash, compared again in the issuance transaction.
    pub verified_password_hash: String,
    /// Current trusted service wall-clock time in seconds.
    pub now: i64,
    /// Requested expiry in seconds.
    pub expires_at: i64,
}

/// The actual SQLite session issuance outcome, including authoritative capacity decisions.
pub enum SessionIssue {
    /// A newly committed session and the charged session count at its commit.
    Created {
        /// Actual identity written by the issuance transaction.
        session: AuthenticatedSession,
        /// Active sessions counted by the same write transaction after issuance.
        active_sessions: usize,
    },
    /// The existing durable outcome of this request ID.
    Replayed(AuthenticatedSession),
    /// The gateway-wide bound refused a new session.
    GlobalLimit,
    /// The authenticated user's bound refused a new session.
    UserLimit,
}

/// Persisted identity with current principal and policy evidence.
#[derive(Clone, Debug)]
pub struct AuthenticatedSession {
    /// Canonical JWT jti.
    pub session_id: Uuid,
    /// Canonical user identity.
    pub user_id: i32,
    /// Current display/login name; it never grants administrator authority.
    pub username: String,
    /// Credential generation captured by this login.
    pub credential_generation: i64,
    /// Current authorization graph revision.
    pub policy_revision: i64,
    /// Persisted issue time.
    pub created_at: i64,
    /// Persisted expiry, matched to the presented JWT.
    pub expires_at: i64,
    /// Restricted bootstrap sessions cannot use ordinary application endpoints.
    pub bootstrap_required: bool,
}
