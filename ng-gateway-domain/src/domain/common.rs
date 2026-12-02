use serde::{Deserialize, Serialize};
use validator::Validate;

/// 通用的批量删除请求体
#[derive(Debug, Clone, Deserialize, Validate)]
#[serde(rename_all = "camelCase")]
pub struct BatchDeletePayload {
    /// 要删除的主键 ID 列表
    #[validate(length(min = 1, message = "ids is required"))]
    pub ids: Vec<i32>,
}

/// 根据设备清空资源的通用请求体
#[derive(Debug, Clone, Deserialize, Validate)]
#[serde(rename_all = "camelCase")]
pub struct ClearByDevicePayload {
    /// 设备 ID
    #[validate(range(min = 1, message = "deviceId is required"))]
    pub device_id: i32,
}

/// 根据通道清空资源的通用请求体
#[derive(Debug, Clone, Deserialize, Validate)]
#[serde(rename_all = "camelCase")]
pub struct ClearByChannelPayload {
    /// 通道 ID
    #[validate(range(min = 1, message = "channelId is required"))]
    pub channel_id: i32,
}

/// Sort direction for query results.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum SortOrder {
    #[default]
    Asc,
    Desc,
}

/// Optional sort parameters accepted by page and list endpoints.
///
/// Both fields are optional so callers can omit sorting entirely (the
/// repository will fall back to its own default). When `sort_by` is
/// provided without `sort_order`, ascending is assumed.
#[derive(Debug, Clone, Default, Deserialize, Validate)]
#[serde(rename_all = "camelCase")]
pub struct SortParams {
    /// Field name to sort by (validated per resource).
    pub sort_by: Option<String>,
    /// Sort direction. Defaults to `asc` when omitted.
    pub sort_order: Option<SortOrder>,
}

impl SortParams {
    /// Effective sort order, defaulting to ascending.
    pub fn order(&self) -> SortOrder {
        self.sort_order.unwrap_or_default()
    }
}

/// Path parameter for resources addressed by a signed database identifier.
#[derive(Debug, Deserialize, Serialize, Validate)]
pub struct PathId {
    /// Original resource identifier.
    pub id: i32,
}
