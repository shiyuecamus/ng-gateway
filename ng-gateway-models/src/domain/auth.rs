use serde::{Deserialize, Serialize};
use uuid::Uuid;
use validator::Validate;

#[derive(Serialize, Deserialize, Validate)]
#[serde(deny_unknown_fields)]
pub struct LoginRequest {
    /// Stable login intent identity, retained across a lost HTTP response.
    #[serde(rename = "requestId")]
    pub request_id: Uuid,
    #[validate(required(message = "username is required"))]
    pub username: Option<String>,
    #[validate(required(message = "password is required"))]
    pub password: Option<String>,
}

#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct LoginResponse {
    /// Restricted first-login sessions must complete credential bootstrap.
    #[serde(rename = "mustChangePassword")]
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
