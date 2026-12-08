//! Transport inputs for bulk operations on installed topology.

use serde::Deserialize;
use validator::Validate;

/// Delete the listed rows of the addressed topology resource.
#[derive(Debug, Deserialize, Validate)]
#[serde(deny_unknown_fields)]
pub struct BatchDeleteRequest {
    /// Identifiers from the addressed resource.
    #[validate(length(min = 1, message = "ids is required"))]
    pub ids: Vec<i32>,
}

/// Clear child rows belonging to the exact device.
#[derive(Clone, Copy, Debug, Deserialize, Validate)]
#[serde(deny_unknown_fields)]
pub struct ClearByDeviceRequest {
    /// Identifier of the parent device.
    #[validate(range(min = 1, message = "device_id is required"))]
    pub device_id: i32,
}

/// Clear devices belonging to the exact channel.
#[derive(Clone, Copy, Debug, Deserialize, Validate)]
#[serde(deny_unknown_fields)]
pub struct ClearByChannelRequest {
    /// Identifier of the parent channel.
    #[validate(range(min = 1, message = "channel_id is required"))]
    pub channel_id: i32,
}
