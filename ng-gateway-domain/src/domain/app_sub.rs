use ng_gateway_models::{
    change::{NullablePatch, Patch},
    query::{PageWindow, PageWindowError},
};
use serde::{Deserialize, Serialize};

/// One ordered directory level. The cursor excludes the last observed primary key.
#[derive(Debug, Clone, Copy)]
pub struct DeviceDirectoryQuery {
    /// None selects channels. A channel ID selects only its devices.
    pub channel_id: Option<i32>,
    /// Last observed ID in this level.
    pub after_id: Option<i32>,
    page_size: u32,
}

impl DeviceDirectoryQuery {
    /// Validate the physical fetch bound for every caller.
    pub fn new(
        channel_id: Option<i32>,
        after_id: Option<i32>,
        page_size: Option<u16>,
    ) -> Result<Self, PageWindowError> {
        let window = match page_size {
            Some(size) => PageWindow::new(1, i128::from(size))?,
            None => PageWindow::default(),
        };
        Ok(Self {
            channel_id,
            after_id,
            page_size: window.page_size(),
        })
    }

    /// At most one additional row determines whether another page exists.
    pub fn page_size(self) -> u32 {
        self.page_size
    }
}

/// Validated northward subscription query.
pub struct AppSubPageQuery {
    /// Exact owning application filter.
    pub app_id: Option<i32>,
    /// Validated one-based window.
    pub window: PageWindow,
}

/// Northward subscription information used for read-only responses
#[derive(Debug, Serialize, Clone, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct AppSubInfo {
    pub id: i32,
    pub app_id: i32,
    pub all_devices: bool,
    pub device_ids: Option<Vec<i32>>,
    pub priority: i16,
}

/// New northward subscription for insertion
#[derive(Clone, Debug, PartialEq)]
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

/// Application revision and enablement used when preparing subscription routing.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct SubscriptionApp {
    pub id: i32,
    pub desired_revision: i64,
    pub disabled: bool,
}

/// Consistent short-read preimage used for routing preparation and transactional comparison.
#[derive(Debug, Eq, PartialEq)]
pub struct SubscriptionPreimage {
    pub app: SubscriptionApp,
    pub row: AppSubInfo,
}

impl SubscriptionPreimage {
    /// Borrow the original ordered IDs without allocating another routing input.
    pub fn selection(&self) -> AppSubSelection<'_> {
        AppSubSelection {
            app_id: self.app.id,
            app_disabled: self.app.disabled,
            all_devices: self.row.all_devices,
            device_ids: self.row.device_ids.as_deref(),
            priority: self.row.priority,
        }
    }
}

/// Only these mutations can be handed to the installed subscription writer.
pub enum SubscriptionChange {
    Create {
        input: NewAppSub,
        expected: SubscriptionApp,
    },
    Update {
        patch: AppSubUpdate,
        expected: SubscriptionPreimage,
    },
    Delete {
        id: i32,
    },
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
