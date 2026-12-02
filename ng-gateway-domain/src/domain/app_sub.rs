use ng_gateway_models::{
    change::{NullablePatch, Patch},
    query::PageWindow,
};
use serde::{Deserialize, Serialize};
use validator::Validate;

/// Device node within a channel device tree
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DeviceTreeNode {
    pub id: i32,
    pub name: String,
}

/// Channel with its devices for selection trees
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ChannelDeviceTree {
    pub id: i32,
    pub name: String,
    pub devices: Vec<DeviceTreeNode>,
}

/// Validated northward subscription query.
pub struct AppSubPageQuery {
    /// Exact owning application filter.
    pub app_id: Option<i32>,
    /// Validated one-based window.
    pub window: PageWindow,
}

/// Northward subscription information used for read-only responses
#[derive(Debug, Serialize, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AppSubInfo {
    pub id: i32,
    pub app_id: i32,
    pub all_devices: bool,
    pub device_ids: Option<Vec<i32>>,
    pub priority: i16,
}

/// New northward subscription for insertion
#[derive(Clone, Debug, PartialEq, Validate, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct NewAppSub {
    pub app_id: i32,
    pub all_devices: bool,
    pub device_ids: Option<Vec<i32>>,
    pub priority: i16,
}

/// Fields an admitted update can change on an existing northward subscription.
#[derive(Debug)]
pub struct AppSubUpdate {
    /// Persisted subscription identifier.
    pub id: i32,
    /// Select every eligible device when enabled.
    pub all_devices: Patch<bool>,
    /// Keep, replace or clear the original ordered device identifiers.
    pub device_ids: NullablePatch<Vec<i32>>,
    /// Change the signed delivery priority.
    pub priority: Patch<i16>,
}

/// The subscription selection used to prepare routing for a committed update.
pub struct AppSubSelection<'a> {
    /// The application that owns the subscription.
    pub app_id: i32,
    /// The application's durable desired state is disabled.
    pub app_disabled: bool,
    /// Whether every eligible device is in scope.
    pub all_devices: bool,
    /// The optional ordered list of explicitly selected devices.
    pub device_ids: Option<&'a [i32]>,
    /// The signed delivery priority.
    pub priority: i16,
}

impl AppSubUpdate {
    /// Report whether the caller supplied any field changes.
    pub fn has_changes(&self) -> bool {
        !matches!(self.all_devices, Patch::Keep)
            || !matches!(self.device_ids, NullablePatch::Keep)
            || !matches!(self.priority, Patch::Keep)
    }

    /// Resolve the requested changes against the same durable row being updated.
    pub fn resolve<'a>(&'a self, stored: AppSubSelection<'a>) -> AppSubSelection<'a> {
        AppSubSelection {
            app_id: stored.app_id,
            app_disabled: stored.app_disabled,
            all_devices: match self.all_devices {
                Patch::Keep => stored.all_devices,
                Patch::Set(value) => value,
            },
            device_ids: match &self.device_ids {
                NullablePatch::Keep => stored.device_ids,
                NullablePatch::Set(values) => Some(values),
                NullablePatch::Clear => None,
            },
            priority: match self.priority {
                Patch::Keep => stored.priority,
                Patch::Set(value) => value,
            },
        }
    }
}
