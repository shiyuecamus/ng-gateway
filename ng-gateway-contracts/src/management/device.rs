//! Device page request and response roots.

use super::query::{self, PageQueryError, SortDirection};
use ng_gateway_models::{change::NullablePatch, query::PageWindow};
use serde::{Deserialize, Serialize};
use serde_aux::prelude::deserialize_option_number_from_string;
use serde_json::Value;
use validator::Validate;

/// A decoded device page query. Omitted page fields select the shared defaults.
#[derive(Debug, Deserialize, Validate)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
pub struct DevicePageRequest {
    /// Device name substring filter.
    pub device_name: Option<String>,
    /// Device type substring filter.
    pub device_type: Option<String>,
    /// Exact owning channel filter.
    #[serde(default, deserialize_with = "deserialize_option_number_from_string")]
    #[cfg_attr(test, schemars(schema_with = "super::schema::numeric_filter_schema"))]
    pub channel_id: Option<i32>,
    /// Exact status filter.
    #[serde(default, deserialize_with = "deserialize_option_number_from_string")]
    #[cfg_attr(test, schemars(schema_with = "super::schema::numeric_filter_schema"))]
    pub status: Option<i32>,
    /// One-based page number expressed in the query string.
    pub page: Option<String>,
    /// Maximum number of rows expressed in the query string.
    pub page_size: Option<String>,
    /// Requested sort field, interpreted against the device page whitelist.
    pub sort_by: Option<String>,
    /// Direction when the requested sort field is recognized.
    pub sort_order: Option<SortDirection>,
}

impl DevicePageRequest {
    /// Parse the explicit paging fields and validate them with the shared window.
    pub fn window(&self) -> Result<PageWindow, PageQueryError> {
        query::window(self.page.as_deref(), self.page_size.as_deref())
    }
}

/// One complete device in the management list.
#[derive(Debug, Serialize)]
#[cfg_attr(test, derive(schemars::JsonSchema), schemars(deny_unknown_fields))]
pub struct DeviceDetailView {
    /// Device identifier.
    pub id: i32,
    /// Owning channel identifier.
    pub channel_id: i32,
    /// Device name.
    pub device_name: String,
    /// Driver-defined device type identifier.
    pub device_type: String,
    /// Original numeric device status.
    pub status: i16,
    /// Optional driver-specific configuration JSON.
    #[cfg_attr(test, schemars(with = "super::schema::JsonValue"))]
    pub driver_config: Option<Value>,
}

/// Strict device creation input.
#[derive(Debug, Deserialize, Validate)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
pub struct DeviceCreateRequest {
    /// Owning channel.
    pub channel_id: i32,
    /// Device name.
    pub device_name: String,
    /// Driver-defined device type.
    pub device_type: String,
    /// Optional opaque driver configuration.
    #[cfg_attr(test, schemars(with = "Option<super::schema::JsonValue>"))]
    pub driver_config: Option<Value>,
}

/// Acknowledgment after the device creation commits.
#[derive(Serialize)]
#[cfg_attr(
    test,
    derive(schemars::JsonSchema),
    schemars(rename = "DeviceCreateView")
)]
#[serde(transparent)]
pub struct DeviceCreateView(pub bool);

/// Point to one installed device.
#[derive(Deserialize, Validate)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
pub struct DeviceDetailRequest {
    /// Device identifier.
    pub id: i32,
}

/// Sorting for the devices beneath the channel identified by the route.
#[derive(Deserialize, Validate)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
pub struct DeviceListRequest {
    /// Field used to order the device records.
    pub sort_by: Option<String>,
    /// Direction of the requested ordering.
    pub sort_order: Option<SortDirection>,
}

/// Devices configured under a channel, in selection order.
#[derive(Debug, Serialize)]
#[cfg_attr(
    test,
    derive(schemars::JsonSchema),
    schemars(rename = "DeviceListView")
)]
#[serde(transparent)]
pub struct DeviceListView(pub Vec<DeviceDetailView>);

/// The `data` payload of a successful device page response.
#[derive(Debug, Serialize)]
#[cfg_attr(test, derive(schemars::JsonSchema), schemars(deny_unknown_fields))]
pub struct DevicePageView {
    /// Complete rows in the selected window.
    pub records: Vec<DeviceDetailView>,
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

/// Update device configuration. Status is changed by its own command.
#[derive(Debug, Deserialize, Validate)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
pub struct DeviceUpdateRequest {
    /// Existing device identifier.
    pub id: i32,
    /// Owning channel selected for this device.
    pub channel_id: i32,
    /// Configured device name.
    pub device_name: String,
    /// Driver-defined device type.
    pub device_type: String,
    /// Omission preserves the configuration. Null clears it.
    #[serde(default)]
    #[cfg_attr(test, schemars(with = "Option<super::schema::JsonValue>"))]
    pub driver_config: NullablePatch<Value>,
}

/// Acknowledgment after the device update commits.
#[derive(Serialize)]
#[cfg_attr(
    test,
    derive(schemars::JsonSchema),
    schemars(rename = "DeviceUpdateView")
)]
#[serde(transparent)]
pub struct DeviceUpdateView(pub bool);

#[cfg(test)]
mod tests {
    use super::{
        DeviceCreateRequest, DeviceCreateView, DeviceDetailRequest, DeviceDetailView,
        DeviceListRequest, DeviceListView, DevicePageRequest, DevicePageView, DeviceUpdateRequest,
        DeviceUpdateView, NullablePatch, SortDirection,
    };
    use crate::management::schema;
    use serde_json::json;
    use std::{env, error::Error, path::Path};

    fn sample_device() -> DeviceDetailView {
        DeviceDetailView {
            id: 7,
            channel_id: 42,
            device_name: "Pump".into(),
            device_type: "fixture".into(),
            status: 0,
            driver_config: Some(json!({"intervals": [5, null]})),
        }
    }
    #[test]
    fn device_create_schema_and_wire_match() -> Result<(), Box<dyn Error>> {
        let request = json!({"channel_id":42,"device_name":"Meter","device_type":"modbus","driver_config":{"slaveId":3}});
        let received: DeviceCreateRequest = serde_json::from_value(request.clone())?;
        assert_eq!(received.driver_config, Some(json!({"slaveId":3})));
        let (mut input, output) = schema::roots::<DeviceCreateRequest, DeviceCreateView>()?;
        schema::allow_positional(
            &mut input,
            &["channel_id", "device_name", "device_type", "driver_config"],
            4,
        )?;
        if let Some(directory) = env::var_os("NG_GATEWAY_DEVICE_CREATE_SCHEMA_OUTPUT") {
            schema::write(
                Path::new(&directory),
                &input,
                &output,
                &serde_json::to_value(DeviceCreateView(true))?,
            )?;
        }
        Ok(())
    }
    #[test]
    fn device_detail_schema_and_wire_match() -> Result<(), Box<dyn Error>> {
        let (input, output) = schema::roots::<DeviceDetailRequest, DeviceDetailView>()?;
        let response = serde_json::to_value(sample_device())?;
        assert!(response.get("device_name").is_some() && response.get("driverConfig").is_none());
        if let Some(directory) = env::var_os("NG_GATEWAY_DEVICE_DETAIL_SCHEMA_OUTPUT") {
            schema::write(Path::new(&directory), &input, &output, &response)?;
        }
        Ok(())
    }
    #[test]
    fn device_list_schema_and_wire_match() -> Result<(), Box<dyn Error>> {
        let (input, output) = schema::roots::<DeviceListRequest, DeviceListView>()?;
        let response = serde_json::to_value(DeviceListView(vec![sample_device()]))?;
        assert_eq!(response[0], serde_json::to_value(sample_device())?);
        if let Some(directory) = env::var_os("NG_GATEWAY_DEVICE_LIST_SCHEMA_OUTPUT") {
            schema::write(Path::new(&directory), &input, &output, &response)?;
        }
        Ok(())
    }
    #[test]
    fn device_update_schema_and_wire_match() -> Result<(), Box<dyn Error>> {
        let request =
            json!({"id": 7, "channel_id": 3, "device_name": "line", "device_type": "demo"});
        let keep: DeviceUpdateRequest = serde_json::from_value(request.clone())?;
        assert_eq!(keep.driver_config, NullablePatch::Keep);
        let mut changed = request.clone();
        changed["driver_config"] = json!({"address": 4});
        assert_eq!(
            serde_json::from_value::<DeviceUpdateRequest>(changed.clone())?.driver_config,
            NullablePatch::Set(json!({"address": 4}))
        );
        changed["driver_config"] = json!(null);
        assert_eq!(
            serde_json::from_value::<DeviceUpdateRequest>(changed)?.driver_config,
            NullablePatch::Clear
        );
        let positional: DeviceUpdateRequest =
            serde_json::from_value(json!([7, 3, "line", "demo"]))?;
        assert_eq!(positional.driver_config, NullablePatch::Keep);
        let mut obsolete = request;
        obsolete["status"] = json!(1);
        assert!(serde_json::from_value::<DeviceUpdateRequest>(obsolete).is_err());
        let (mut input, output) = schema::roots::<DeviceUpdateRequest, DeviceUpdateView>()?;
        schema::allow_positional(
            &mut input,
            &[
                "id",
                "channel_id",
                "device_name",
                "device_type",
                "driver_config",
            ],
            4,
        )?;
        if let Some(directory) = env::var_os("NG_GATEWAY_DEVICE_UPDATE_SCHEMA_OUTPUT") {
            let response = serde_json::to_value(DeviceUpdateView(true))?;
            assert_eq!(response, json!(true));
            schema::write(Path::new(&directory), &input, &output, &response)?;
        }
        Ok(())
    }

    #[test]
    fn device_page_schema_and_wire_match() -> Result<(), Box<dyn Error>> {
        let request: DevicePageRequest = serde_json::from_str(
            r#"{"channel_id":"42","sort_by":"device_name","sort_order":"asc","status":"0"}"#,
        )?;
        assert_eq!(request.channel_id, Some(42));
        assert_eq!(request.status, Some(0));
        assert_eq!(request.sort_order, Some(SortDirection::Asc));
        assert_eq!(request.window()?.page(), 1);
        assert_eq!(request.window()?.page_size(), 50);
        for query in [
            r#"{"channelId":42}"#,
            r#"{"start_time":"2026-11-01T00:00:00Z"}"#,
        ] {
            assert!(serde_json::from_str::<DevicePageRequest>(query).is_err());
        }
        let response = serde_json::to_value(DevicePageView {
            records: vec![sample_device()],
            total: u64::MAX,
            pages: 1,
            page: 1,
            page_size: 50,
        })?;
        assert_eq!(response["total"], "18446744073709551615");
        assert_eq!(
            response["records"][0]["driver_config"],
            json!({"intervals":[5,null]})
        );
        let (input, output) = schema::roots::<DevicePageRequest, DevicePageView>()?;
        assert_eq!(input["additionalProperties"], false);
        assert!(input["properties"]["channelId"].is_null());
        assert_eq!(output["additionalProperties"], false);
        assert_eq!(
            output["$defs"]["DeviceDetailView"]["additionalProperties"],
            false
        );
        assert_eq!(output["properties"]["total"]["type"], "string");
        if let Some(directory) = env::var_os("NG_GATEWAY_DEVICE_PAGE_SCHEMA_OUTPUT") {
            schema::write(Path::new(&directory), &input, &output, &response)?;
        }
        Ok(())
    }
}
