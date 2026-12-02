use serde::{Deserialize, Serialize};
use uuid::Uuid;

/// Admitted sign-in intent passed to the installed authentication authority.
pub struct LoginAttempt {
    /// Stable login intent identity, retained across a lost HTTP response.
    pub request_id: Uuid,
    /// Supplied account name.
    pub username: Option<String>,
    /// Supplied credential.
    pub password: Option<String>,
}

#[derive(Debug, Clone)]
pub struct LoginOutcome {
    /// Restricted first-login sessions must complete credential bootstrap.
    pub must_change_password: bool,
    pub jti: String,
    pub sub: String,
    pub iss: String,
    pub aud: Option<Vec<String>>,
    pub exp: i64,
    pub nbf: i64,
    pub iat: i64,
    pub user_id: String,
    pub username: String,
    pub token: String,
    pub access_token_expire: i64,
}

#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct Claims {
    pub jti: String,
    pub sub: String,
    pub iss: String,
    pub aud: Option<Vec<String>>,
    pub exp: i64,
    pub nbf: i64,
    pub iat: i64,
    pub user_id: String,
    pub username: String,
    pub access_token_expire: i64,
}
