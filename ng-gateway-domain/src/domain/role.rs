use crate::enums::{common::Status, role::RoleType};
use chrono::{DateTime, Utc};
use ng_gateway_models::query::PageWindow;
use serde::{Deserialize, Serialize};
use serde_json::Value as Json;
use validator::Validate;

/// Validated role filters and a numbered window for the repository.
pub struct RolePageQuery {
    /// Optional name substring filter.
    pub name: Option<String>,
    /// Optional code substring filter.
    pub code: Option<String>,
    /// Exact status value selected by the caller.
    pub status: Option<i32>,
    /// Validated one-based window.
    pub window: PageWindow,
    /// Inclusive lower bound for the role creation time.
    pub start_time: Option<DateTime<Utc>>,
    /// Inclusive upper bound for the role creation time.
    pub end_time: Option<DateTime<Utc>>,
}

/// Role information
#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RoleInfo {
    pub id: i32,
    pub name: String,
    pub code: String,
    pub sort: Option<i32>,
    pub r#type: RoleType,
    pub status: Status,
    pub additional_info: Option<Json>,
    pub created_at: Option<DateTime<Utc>>,
    pub updated_at: Option<DateTime<Utc>>,
}

#[derive(Clone, Debug, PartialEq, Validate, Deserialize)]
pub struct NewRole {
    pub name: String,
    pub code: String,
    pub sort: Option<i32>,
    pub r#type: RoleType,
    pub additional_info: Option<Json>,
}

#[derive(Clone, Debug, PartialEq, Validate, Deserialize)]
pub struct UpdateRole {
    pub id: i32,
    pub name: String,
    pub code: String,
    pub sort: Option<Option<i32>>,
    pub r#type: RoleType,
    pub additional_info: Option<Option<Json>>,
}

#[derive(Clone, Debug, PartialEq, Validate, Deserialize)]
pub struct ChangeRoleStatus {
    pub id: i32,
    pub status: Status,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SimpleRole {
    pub id: i32,
    pub code: String,
}

impl From<RoleInfo> for SimpleRole {
    fn from(role: RoleInfo) -> Self {
        Self {
            id: role.id,
            code: role.code,
        }
    }
}
