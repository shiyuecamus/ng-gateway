use ng_gateway_sdk::ui_schema::{FieldError, ValidatedRow};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use validator::Validate;

use crate::domain::{device::NewDevice, point::NewPoint};

/// A grouping accumulator for `FlattenEntity::DevicePoints` imports.
///
/// # Purpose
/// The `DevicePoints` template represents a logical "device" repeated across multiple rows
/// (one per point). We group by `device_name` and validate that device-level fields are
/// consistent within the same group.
#[derive(Debug, Clone)]
pub struct DeviceGroup {
    /// The reference `device_type` extracted from the first row of this device group.
    pub ref_device_type: Option<String>,
    /// The reference `device_driver_config` extracted from the first row of this device group.
    pub ref_device_config: Value,
    /// All rows belonging to this device group.
    pub rows: Vec<ValidatedRow>,
}

/// A per-device reference snapshot used for consistency checks.
#[derive(Debug, Clone)]
pub struct DeviceRef {
    /// The reference `device_type` extracted from the first seen row for a device.
    pub device_type: Option<String>,
    /// The reference `device_driver_config` extracted from the first seen row for a device.
    pub device_driver_config: Value,
}

/// New configuration rows carrying their device relationship into one transaction.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ImportedDevicePoints {
    /// The new device in the channel selected by the request.
    pub device: NewDevice,
    /// Fully converted points awaiting the ID allocated to this device by SQLite.
    pub points: Vec<NewPoint>,
}

/// Import preview response for Excel imports.
#[derive(Debug, Clone, Serialize, Validate)]
#[serde(rename_all = "camelCase")]
pub struct ImportPreview {
    /// Total number of rows read from the template.
    pub total_rows: usize,
    /// Number of valid rows (no blocking errors).
    #[serde(default)]
    pub valid: usize,
    /// Number of invalid rows (with blocking errors).
    #[serde(default)]
    pub invalid: usize,
    /// Number of warnings encountered (non-blocking).
    #[serde(default)]
    pub warn: usize,
    /// A small subset of field errors for preview.
    #[serde(default)]
    pub errors: Vec<FieldError>,
}
