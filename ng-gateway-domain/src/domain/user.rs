use crate::{domain::role::SimpleRole, enums::common::Status};
use chrono::{DateTime, Utc};
use ng_gateway_models::query::PageWindow;
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::Value as Json;
use validator::Validate;

/// Validated user filters and a numbered window for the repository.
pub struct UserPageQuery {
    /// Optional user name substring filter.
    pub username: Option<String>,
    /// Optional email substring filter.
    pub email: Option<String>,
    /// Exact status value selected by the caller.
    pub status: Option<i32>,
    /// Validated one-based window.
    pub window: PageWindow,
    /// Inclusive lower bound for account creation time.
    pub start_time: Option<DateTime<Utc>>,
    /// Inclusive upper bound for account creation time.
    pub end_time: Option<DateTime<Utc>>,
}

/// User information
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UserInfo {
    pub id: i32,
    pub username: String,
    pub nickname: String,
    pub avatar: Option<String>,
    pub phone: Option<String>,
    pub email: Option<String>,
    pub status: Status,
    pub additional_info: Option<Json>,
    pub created_at: Option<DateTime<Utc>>,
    pub updated_at: Option<DateTime<Utc>>,
}

/// User information with roles
#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UserInfoWithRoles {
    pub must_change_password: bool,
    pub id: i32,
    pub username: String,
    pub nickname: String,
    pub avatar: Option<String>,
    pub phone: Option<String>,
    pub email: Option<String>,
    pub status: Status,
    pub additional_info: Option<Json>,
    pub roles: Option<Vec<SimpleRole>>,
    pub created_at: Option<DateTime<Utc>>,
    pub updated_at: Option<DateTime<Utc>>,
}

impl From<UserInfo> for UserInfoWithRoles {
    fn from(user: UserInfo) -> Self {
        Self {
            must_change_password: false,
            id: user.id,
            username: user.username,
            nickname: user.nickname,
            avatar: user.avatar,
            phone: user.phone,
            email: user.email,
            status: user.status,
            additional_info: user.additional_info,
            created_at: user.created_at,
            updated_at: user.updated_at,
            roles: None,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Deserialize, Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct NewUser {
    pub username: String,
    pub password: String,
    pub nickname: String,
    pub avatar: Option<String>,
    pub phone: Option<String>,
    pub email: Option<String>,
    pub additional_info: Option<Json>,
}

#[derive(Clone, Debug, PartialEq, Deserialize, Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct UpdateUser {
    pub id: i32,
    pub nickname: String,
    #[serde(default, deserialize_with = "nullable_patch")]
    pub avatar: Option<Option<String>>,
    #[serde(default, deserialize_with = "nullable_patch")]
    pub phone: Option<Option<String>>,
    #[serde(default, deserialize_with = "nullable_patch")]
    pub email: Option<Option<String>>,
    #[serde(default, deserialize_with = "nullable_patch")]
    pub additional_info: Option<Option<Json>>,
}

#[derive(Clone, Debug, PartialEq, Deserialize, Validate)]
#[serde(rename_all = "camelCase")]
pub struct ResetUserPassword {
    pub id: i32,
    #[serde(default)]
    #[validate(required(message = "New password is required"))]
    pub new_password: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Validate, Deserialize)]
pub struct ChangeUserStatus {
    pub id: i32,
    pub status: Status,
}

/// An explicit JSON null clears a nullable column; an absent field leaves it unchanged.
fn nullable_patch<'de, D, T>(deserializer: D) -> Result<Option<Option<T>>, D::Error>
where
    D: Deserializer<'de>,
    T: Deserialize<'de>,
{
    Option::<T>::deserialize(deserializer).map(Some)
}
