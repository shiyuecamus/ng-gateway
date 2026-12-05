//! Northward subscription management requests and responses.

use super::query::{self, PageQueryError};
use ng_gateway_models::{
    change::{NullablePatch, Patch},
    query::PageWindow,
};
use serde::{Deserialize, Serialize};
use validator::Validate;

/// Select the devices and delivery priority for a new application subscription.
#[derive(Debug, Deserialize, Validate)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
pub struct AppSubCreateRequest {
    /// Identifier of the installed northward application.
    pub app_id: i32,
    /// Subscribe to every eligible device.
    pub all_devices: bool,
    /// Ordered list of explicitly selected device identifiers.
    pub device_ids: Option<Vec<i32>>,
    /// Signed delivery priority.
    pub priority: i16,
}

/// Acknowledgement of a committed subscription creation.
#[derive(Debug, Serialize)]
#[serde(transparent)]
#[cfg_attr(
    test,
    derive(schemars::JsonSchema),
    schemars(rename = "AppSubCreateView")
)]
pub struct AppSubCreateView(pub bool);

/// A decoded subscription page query. Omitted page fields select the shared defaults.
#[derive(Debug, Deserialize, Validate)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
pub struct AppSubPageRequest {
    /// Exact owning application filter.
    pub app_id: Option<i32>,
    /// One-based page number expressed in the query string.
    pub page: Option<String>,
    /// Maximum number of rows expressed in the query string.
    pub page_size: Option<String>,
}

impl AppSubPageRequest {
    /// Parse the explicit paging fields and validate them with the shared window.
    pub fn window(&self) -> Result<PageWindow, PageQueryError> {
        query::window(self.page.as_deref(), self.page_size.as_deref())
    }
}

/// One complete northward subscription in the management list.
#[derive(Debug, Serialize)]
#[cfg_attr(test, derive(schemars::JsonSchema), schemars(deny_unknown_fields))]
pub struct AppSubPageRecord {
    /// Subscription identifier.
    pub id: i32,
    /// Owning application identifier.
    pub app_id: i32,
    /// Subscribe to every eligible device.
    pub all_devices: bool,
    /// Optional original ordered device identifiers.
    pub device_ids: Option<Vec<i32>>,
    /// Original signed priority.
    pub priority: i16,
}

/// The `data` payload of a successful northward subscription page response.
#[derive(Debug, Serialize)]
#[cfg_attr(test, derive(schemars::JsonSchema), schemars(deny_unknown_fields))]
pub struct AppSubPageView {
    /// Complete rows in the selected window.
    pub records: Vec<AppSubPageRecord>,
    /// Total matching rows, encoded as an unsigned decimal string.
    #[serde(serialize_with = "query::serialize_count")]
    #[cfg_attr(test, schemars(schema_with = "super::schema::count_schema"))]
    pub total: u64,
    /// Total pages at the selected size.
    pub pages: u32,
    /// One-based selected page.
    pub page: u32,
    /// Selected page size.
    pub page_size: u32,
}

/// Update the selection or priority of an existing northward subscription.
#[derive(Debug, Deserialize, Validate)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
pub struct AppSubUpdateRequest {
    /// The subscription to update.
    pub id: i32,
    /// An omitted field keeps the current setting.
    #[serde(default)]
    #[cfg_attr(test, schemars(with = "bool"))]
    pub all_devices: Patch<bool>,
    /// An omitted field keeps the stored IDs. Null clears them.
    #[serde(default)]
    #[cfg_attr(test, schemars(with = "Option<Vec<i32>>"))]
    pub device_ids: NullablePatch<Vec<i32>>,
    /// An omitted field keeps the current signed priority.
    #[serde(default)]
    #[cfg_attr(test, schemars(with = "i16"))]
    pub priority: Patch<i16>,
}

/// Successful subscription update acknowledgment.
#[derive(Debug, Serialize)]
#[serde(transparent)]
#[cfg_attr(
    test,
    derive(schemars::JsonSchema),
    schemars(rename = "AppSubUpdateView")
)]
pub struct AppSubUpdateView(pub bool);

#[cfg(test)]
mod tests {
    use super::{
        AppSubCreateRequest, AppSubCreateView, AppSubPageRecord, AppSubPageRequest, AppSubPageView,
        AppSubUpdateRequest, AppSubUpdateView,
    };
    use crate::management::schema;
    use ng_gateway_models::change::{NullablePatch, Patch};
    use serde_json::json;
    use std::{env, error::Error, path::Path};

    #[test]
    fn app_sub_create_schema_and_wire_match() -> Result<(), Box<dyn Error>> {
        let input = json!({"app_id":17,"all_devices":false,"device_ids":[9,3],"priority":-7});
        let decoded: AppSubCreateRequest = serde_json::from_value(input.clone())?;
        assert_eq!(
            (decoded.app_id, decoded.all_devices, decoded.priority),
            (17, false, -7)
        );
        assert_eq!(decoded.device_ids.as_deref(), Some([9, 3].as_slice()));
        for misspelled in ["appId", "allDevices", "deviceIds"] {
            let mut invalid = input.clone();
            invalid[misspelled] = json!(0);
            assert!(serde_json::from_value::<AppSubCreateRequest>(invalid).is_err());
        }
        let (input, output) = schema::roots::<AppSubCreateRequest, AppSubCreateView>()?;
        assert_eq!(input["additionalProperties"], false);
        let response = serde_json::to_value(AppSubCreateView(true))?;
        if let Some(directory) = env::var_os("NG_GATEWAY_APP_SUB_CREATE_SCHEMA_OUTPUT") {
            schema::write(Path::new(&directory), &input, &output, &response)?;
        }
        Ok(())
    }

    #[test]
    fn app_sub_page_schema_and_wire_match() -> Result<(), Box<dyn Error>> {
        let request: AppSubPageRequest = serde_json::from_str(r#"{"app_id":42}"#)?;
        assert_eq!(request.app_id, Some(42));
        assert_eq!(request.window()?.page(), 1);
        assert_eq!(request.window()?.page_size(), 50);
        for query in [
            r#"{"appId":42}"#,
            r#"{"start_time":"2026-11-01T00:00:00Z"}"#,
        ] {
            assert!(serde_json::from_str::<AppSubPageRequest>(query).is_err());
        }
        let response = serde_json::to_value(AppSubPageView {
            records: vec![AppSubPageRecord {
                id: 7,
                app_id: 42,
                all_devices: false,
                device_ids: Some(vec![22, -3, 22]),
                priority: -2,
            }],
            total: u64::MAX,
            pages: 1,
            page: 1,
            page_size: 50,
        })?;
        assert_eq!(response["total"], "18446744073709551615");
        assert_eq!(response["records"][0]["device_ids"], json!([22, -3, 22]));
        let (input, output) = schema::roots::<AppSubPageRequest, AppSubPageView>()?;
        assert_eq!(input["additionalProperties"], false);
        assert!(input["properties"]["start_time"].is_null());
        assert_eq!(output["additionalProperties"], false);
        assert_eq!(
            output["$defs"]["AppSubPageRecord"]["additionalProperties"],
            false
        );
        assert_eq!(output["properties"]["total"]["type"], "string");
        if let Some(directory) = env::var_os("NG_GATEWAY_APP_SUB_PAGE_SCHEMA_OUTPUT") {
            schema::write(Path::new(&directory), &input, &output, &response)?;
        }
        Ok(())
    }

    #[test]
    fn app_sub_update_schema_and_wire_match() -> Result<(), Box<dyn Error>> {
        let keep: AppSubUpdateRequest = serde_json::from_str(r#"{"id":7}"#)?;
        assert_eq!(keep.all_devices, Patch::Keep);
        assert_eq!(keep.device_ids, NullablePatch::Keep);
        assert_eq!(keep.priority, Patch::Keep);

        let assigned: AppSubUpdateRequest = serde_json::from_str(
            r#"{"id":7,"all_devices":false,"device_ids":[9,3,9],"priority":0}"#,
        )?;
        assert_eq!(assigned.all_devices, Patch::Set(false));
        assert_eq!(assigned.device_ids, NullablePatch::Set(vec![9, 3, 9]));
        assert_eq!(assigned.priority, Patch::Set(0));

        let empty: AppSubUpdateRequest = serde_json::from_str(r#"{"id":7,"device_ids":[]}"#)?;
        assert_eq!(empty.device_ids, NullablePatch::Set(Vec::new()));
        let clear: AppSubUpdateRequest = serde_json::from_str(r#"{"id":7,"device_ids":null}"#)?;
        assert_eq!(clear.device_ids, NullablePatch::Clear);
        for invalid in [
            r#"{"id":7,"priority":null}"#,
            r#"{"id":7,"all_devices":null}"#,
            r#"{"id":7,"deviceIds":null}"#,
            r#"{"id":7,"app_id":42}"#,
        ] {
            assert!(serde_json::from_str::<AppSubUpdateRequest>(invalid).is_err());
        }
        let (input, output) = schema::roots::<AppSubUpdateRequest, AppSubUpdateView>()?;
        assert_eq!(input["additionalProperties"], false);
        assert_eq!(input["required"], json!(["id"]));
        let response = serde_json::to_value(AppSubUpdateView(true))?;
        assert_eq!(response, true);
        if let Some(directory) = env::var_os("NG_GATEWAY_APP_SUB_UPDATE_SCHEMA_OUTPUT") {
            schema::write(Path::new(&directory), &input, &output, &response)?;
        }
        Ok(())
    }
}
