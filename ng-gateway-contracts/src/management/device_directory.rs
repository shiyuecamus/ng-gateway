//! Subscription device selector query and its one-level, cursor-paged response.
use serde::{Deserialize, Serialize};
use validator::Validate;

/// Select channels or the devices under one channel in ascending primary-key order.
#[derive(Debug, Default, Deserialize, Validate)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
pub struct DeviceDirectoryRequest {
    /// Omit to browse channels.
    pub channel_id: Option<i32>,
    /// Exclude this ID and every smaller ID.
    pub after_id: Option<i32>,
    /// Maximum returned entries. Defaults to 50.
    #[validate(range(min = 1, max = 500))]
    pub page_size: Option<u16>,
}

/// Narrow persisted selector entry.
#[derive(Debug, PartialEq, Eq, Serialize)]
#[cfg_attr(test, derive(schemars::JsonSchema), schemars(deny_unknown_fields))]
pub struct DeviceDirectoryEntry {
    /// Identifier within the selected level.
    pub id: i32,
    /// Stored channel or device name.
    pub name: String,
}

/// Selected level and cursor for the following page.
#[derive(Debug, Serialize)]
#[cfg_attr(test, derive(schemars::JsonSchema), schemars(deny_unknown_fields))]
pub struct DeviceDirectoryView {
    /// Records in ascending primary-key order.
    pub records: Vec<DeviceDirectoryEntry>,
    /// Repeat the query with this exclusive cursor, or finish when null.
    pub next_after_id: Option<i32>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::management::schema;
    use serde_json::json;
    use std::{env, error::Error, path::Path};

    #[test]
    fn device_directory_schema_and_wire_match() -> Result<(), Box<dyn Error>> {
        let (input, output) = schema::roots::<DeviceDirectoryRequest, DeviceDirectoryView>()?;
        let response = serde_json::to_value(DeviceDirectoryView {
            records: vec![DeviceDirectoryEntry {
                id: 5,
                name: "Meter".into(),
            }],
            next_after_id: Some(5),
        })?;
        assert_eq!(
            response,
            json!({"records":[{"id":5,"name":"Meter"}],"next_after_id":5})
        );
        assert!(serde_json::from_value::<DeviceDirectoryRequest>(json!({"channelId":5})).is_err());
        if let Some(path) = env::var_os("NG_GATEWAY_DEVICE_DIRECTORY_BROWSE_SCHEMA_OUTPUT") {
            schema::write(Path::new(&path), &input, &output, &response)?;
        }
        Ok(())
    }
}
