//! Authentication errors never contain credentials or bearer tokens.

use super::storage::WriterError;
use std::error::Error as StdError;

#[derive(Debug, thiserror::Error)]
pub enum AuthError {
    /// Invalid proof, disabled principal, or a password changed during verification.
    #[error("credentials are not valid")]
    InvalidCredentials,
    /// Unknown, revoked or expired session.
    #[error("authentication session is not valid")]
    InvalidSession,
    /// Invalid identity, expiry or bounded request shape.
    #[error("invalid authentication request")]
    InvalidRequest,
    /// This session is restricted to completing credential bootstrap.
    #[error("password change is required")]
    PasswordChangeRequired,
    /// The enabled identity no longer has permission for the requested operation.
    #[error("authorization has been revoked")]
    Forbidden,
    /// A mutation cannot lock out the last configured administrator.
    #[error("at least one enabled administrator with a changed password must remain")]
    LastAdministrator,
    /// Configured authentication admission or session capacity is exhausted.
    #[error("authentication capacity is exhausted")]
    Capacity,
    /// Required signing material or policy configuration is unavailable.
    #[error("authentication configuration: {0}")]
    Configuration(String),
    /// A failure to read authority never permits cached authorization.
    #[error("authentication storage failed: {0}")]
    Storage(#[source] Box<dyn StdError + Send + Sync>),
    /// The writer retains the original classified rejection or unresolved commit evidence.
    #[error(transparent)]
    Writer(#[from] WriterError),
    /// Bounded cryptographic or lifecycle work could not complete.
    #[error("authentication service unavailable: {0}")]
    Unavailable(String),
}

impl AuthError {
    /// Retain a storage failure without exposing persistence types to authority callers.
    pub fn storage(cause: impl StdError + Send + Sync + 'static) -> Self {
        Self::Storage(Box::new(cause))
    }
}
