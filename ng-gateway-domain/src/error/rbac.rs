use super::auth::AuthError;
use thiserror::Error;

#[derive(Error, Debug)]
pub enum RBACError {
    /// Retain the authority's error for transport classification.
    #[error(transparent)]
    Authorization(#[from] AuthError),
    #[error("invalid value: {0}")]
    InvalidValue(String),
    #[error("invalid grant: {0}")]
    InvalidGrant(String),
    #[error("rule already exists for method '{method}' and path '{path}'")]
    RuleExists { method: String, path: String },
}
