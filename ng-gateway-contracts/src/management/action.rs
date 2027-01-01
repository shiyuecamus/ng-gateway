//! Action page request and response roots.

use super::query::{self, PageQueryError, SortDirection};
use ng_gateway_models::{
    control::method::ActionTarget,
    query::PageWindow,
    value::{data_type::DataType, range::NumericBound},
};
use serde::{Deserialize, Serialize};
use serde_aux::prelude::deserialize_option_number_from_string;
use serde_json::Value;
use validator::Validate;

/// A decoded action page query. Omitted page fields select the shared defaults.
#[derive(Debug, Deserialize, Validate)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
pub struct ActionPageRequest {
    /// Action name substring filter.
    pub name: Option<String>,
    /// Exact command filter.
    pub command: Option<String>,
    /// Exact owning device filter.
    #[serde(default, deserialize_with = "deserialize_option_number_from_string")]
    #[cfg_attr(test, schemars(schema_with = "super::schema::numeric_filter_schema"))]
    pub device_id: Option<i32>,
    /// One-based page number expressed in the query string.
    pub page: Option<String>,
    /// Maximum number of rows expressed in the query string.
    pub page_size: Option<String>,
    /// Requested sort field, interpreted against the action whitelist.
    pub sort_by: Option<String>,
    /// Direction when the requested sort field is recognized.
    pub sort_order: Option<SortDirection>,
}

impl ActionPageRequest {
    /// Parse the explicit paging fields and validate them with the shared window.
    pub fn window(&self) -> Result<PageWindow, PageQueryError> {
        query::window(self.page.as_deref(), self.page_size.as_deref())
    }
}

/// A configured action input on the management wire.
#[derive(Debug, Deserialize, Serialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
pub struct ActionParameter {
    /// Parameter display name.
    pub name: String,
    /// Parameter key.
    pub key: String,
    /// Original numeric wire data type.
    #[cfg_attr(test, schemars(with = "super::schema::DataTypeCode"))]
    pub data_type: DataType,
    /// Whether callers must supply the parameter.
    pub required: bool,
    /// Optional configured JSON value.
    #[cfg_attr(test, schemars(with = "Option<super::schema::JsonValue>"))]
    pub default_value: Option<Value>,
    /// Optional upper bound.
    #[cfg_attr(test, schemars(with = "Option<super::schema::NumericBound>"))]
    pub max_value: Option<NumericBound>,
    /// Optional lower bound.
    #[cfg_attr(test, schemars(with = "Option<super::schema::NumericBound>"))]
    pub min_value: Option<NumericBound>,
    /// Optional logical data type after transformation.
    #[cfg_attr(test, schemars(with = "Option<super::schema::DataTypeCode>"))]
    pub transform_data_type: Option<DataType>,
    /// Optional affine scale.
    pub transform_scale: Option<f64>,
    /// Optional affine offset.
    pub transform_offset: Option<f64>,
    /// Whether to negate the transformed value.
    #[serde(default)]
    pub transform_negate: bool,
    /// Driver-specific configuration JSON.
    #[cfg_attr(test, schemars(with = "super::schema::JsonValue"))]
    pub driver_config: Value,
}

/// One complete action in the management list.
#[derive(Debug, Serialize)]
#[cfg_attr(test, derive(schemars::JsonSchema), schemars(deny_unknown_fields))]
pub struct ActionDetailView {
    /// Action identifier.
    pub id: i32,
    /// Owning device identifier.
    pub device_id: i32,
    /// Action name.
    pub name: String,
    /// Driver command.
    pub command: String,
    /// Persisted input parameters in declaration order.
    pub inputs: Vec<ActionParameter>,
    /// Exact target carried separately from parameter-bound write addresses.
    #[cfg_attr(test, schemars(schema_with = "super::schema::action_target"))]
    pub target: ActionTarget,
}

/// Path to a configured action.
#[derive(Deserialize, Validate)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
pub struct ActionDetailRequest {
    /// Action identifier.
    pub id: i32,
}

/// Sorting for actions selected beneath the device identified by the route.
#[derive(Deserialize, Validate)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
pub struct ActionListRequest {
    /// Field used to order the action records.
    pub sort_by: Option<String>,
    /// Direction of the requested ordering.
    pub sort_order: Option<SortDirection>,
}

/// Configured actions in repository order.
#[derive(Debug, Serialize)]
#[cfg_attr(
    test,
    derive(schemars::JsonSchema),
    schemars(rename = "ActionListView")
)]
#[serde(transparent)]
pub struct ActionListView(pub Vec<ActionDetailView>);

/// Create the action configuration and ordered parameters.
#[derive(Debug, Deserialize, Validate)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
pub struct ActionCreateRequest {
    /// Owning device.
    pub device_id: i32,
    /// Display name.
    pub name: String,
    /// Driver command.
    pub command: String,
    /// Complete configured input parameters in their declared order.
    pub inputs: Vec<ActionParameter>,
    /// Exact target carried separately from parameter-bound write addresses.
    #[cfg_attr(test, schemars(schema_with = "super::schema::action_target"))]
    pub target: ActionTarget,
}

/// Update the action configuration and ordered parameters.
#[derive(Debug, Deserialize, Validate)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
pub struct ActionUpdateRequest {
    /// Existing action identifier.
    pub id: i32,
    /// Owning device.
    pub device_id: i32,
    /// Display name.
    pub name: String,
    /// Driver command.
    pub command: String,
    /// Complete configured input parameters in their declared order.
    pub inputs: Vec<ActionParameter>,
    /// Exact target carried separately from parameter-bound write addresses.
    #[cfg_attr(test, schemars(schema_with = "super::schema::action_target"))]
    pub target: ActionTarget,
}

/// The `data` payload of a successful action page response.
#[derive(Debug, Serialize)]
#[cfg_attr(test, derive(schemars::JsonSchema), schemars(deny_unknown_fields))]
pub struct ActionPageView {
    /// Complete rows in the selected window.
    pub records: Vec<ActionDetailView>,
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

#[cfg(test)]
mod tests {
    use super::{
        ActionCreateRequest, ActionDetailRequest, ActionDetailView, ActionListRequest,
        ActionListView, ActionPageRequest, ActionPageView, ActionParameter, ActionTarget,
        ActionUpdateRequest, DataType, SortDirection,
    };
    use crate::management::{
        commissioning::{wire::edit_review, EditReviewView},
        schema,
    };
    use serde_json::json;
    use std::{env, error::Error, path::Path};

    fn sample_action() -> ActionDetailView {
        ActionDetailView {
            id: 7,
            device_id: 42,
            name: "Set threshold".into(),
            command: "set".into(),
            target: ActionTarget::Parameters,
            inputs: vec![ActionParameter {
                name: "Threshold".into(),
                key: "threshold".into(),
                data_type: DataType::Int32,
                required: true,
                default_value: Some(json!(12)),
                max_value: Some((200.5_f64).try_into().expect("finite fixture bound")),
                min_value: Some((-1.25_f64).try_into().expect("finite fixture bound")),
                transform_data_type: Some(DataType::Int64),
                transform_scale: Some(0.125),
                transform_offset: None,
                transform_negate: false,
                driver_config: json!({"register":[5,6]}),
            }],
        }
    }
    #[test]
    fn action_create_schema_and_wire_match() -> Result<(), Box<dyn Error>> {
        let (mut input, mut output) = schema::roots::<ActionCreateRequest, EditReviewView>()?;
        output["title"] = json!("ActionCreateView");
        let fields = ["device_id", "name", "command", "inputs", "target"];
        schema::allow_positional(&mut input, &fields, fields.len())?;
        let parameters = [
            "name",
            "key",
            "data_type",
            "required",
            "default_value",
            "max_value",
            "min_value",
            "transform_data_type",
            "transform_scale",
            "transform_offset",
            "transform_negate",
            "driver_config",
        ];
        schema::allow_positional(
            &mut input["$defs"]["ActionParameter"],
            &parameters,
            parameters.len(),
        )?;
        let mut original = serde_json::to_value(sample_action())?;
        original
            .as_object_mut()
            .ok_or("expected action")?
            .remove("id");
        let received: ActionCreateRequest = serde_json::from_value(original.clone())?;
        assert_eq!(received.inputs[0].data_type, DataType::Int32);
        original["inputs"][0]["defaultValue"] = json!(7);
        assert!(serde_json::from_value::<ActionCreateRequest>(original).is_err());
        if let Some(dir) = env::var_os("NG_GATEWAY_ACTION_CREATE_SCHEMA_OUTPUT") {
            schema::write(
                Path::new(&dir),
                &input,
                &output,
                &serde_json::to_value(edit_review())?,
            )?;
        }
        Ok(())
    }
    #[test]
    fn action_update_schema_and_wire_match() -> Result<(), Box<dyn Error>> {
        let (mut input, mut output) = schema::roots::<ActionUpdateRequest, EditReviewView>()?;
        output["title"] = json!("ActionUpdateView");
        let fields = ["id", "device_id", "name", "command", "inputs", "target"];
        schema::allow_positional(&mut input, &fields, fields.len())?;
        let parameters = [
            "name",
            "key",
            "data_type",
            "required",
            "default_value",
            "max_value",
            "min_value",
            "transform_data_type",
            "transform_scale",
            "transform_offset",
            "transform_negate",
            "driver_config",
        ];
        schema::allow_positional(
            &mut input["$defs"]["ActionParameter"],
            &parameters,
            parameters.len(),
        )?;
        let mut original = serde_json::to_value(sample_action())?;
        let received: ActionUpdateRequest = serde_json::from_value(original.clone())?;
        assert_eq!(received.inputs[0].data_type, DataType::Int32);
        original["inputs"][0]["defaultValue"] = json!(7);
        assert!(serde_json::from_value::<ActionUpdateRequest>(original).is_err());
        if let Some(dir) = env::var_os("NG_GATEWAY_ACTION_UPDATE_SCHEMA_OUTPUT") {
            schema::write(
                Path::new(&dir),
                &input,
                &output,
                &serde_json::to_value(edit_review())?,
            )?;
        }
        Ok(())
    }
    #[test]
    fn action_detail_schema_and_wire_match() -> Result<(), Box<dyn Error>> {
        let (input, output) = schema::roots::<ActionDetailRequest, ActionDetailView>()?;
        let response = serde_json::to_value(sample_action())?;
        if let Some(dir) = env::var_os("NG_GATEWAY_ACTION_DETAIL_SCHEMA_OUTPUT") {
            schema::write(Path::new(&dir), &input, &output, &response)?;
        }
        Ok(())
    }
    #[test]
    fn action_list_schema_and_wire_match() -> Result<(), Box<dyn Error>> {
        let (input, output) = schema::roots::<ActionListRequest, ActionListView>()?;
        let response = serde_json::to_value(ActionListView(vec![sample_action()]))?;
        if let Some(dir) = env::var_os("NG_GATEWAY_ACTION_LIST_SCHEMA_OUTPUT") {
            schema::write(Path::new(&dir), &input, &output, &response)?;
        }
        Ok(())
    }
    #[test]
    fn action_page_schema_and_wire_match() -> Result<(), Box<dyn Error>> {
        let request: ActionPageRequest = serde_json::from_str(
            r#"{"device_id":"42","command":"set","sort_by":"name","sort_order":"desc"}"#,
        )?;
        assert_eq!(request.device_id, Some(42));
        assert_eq!(request.sort_order, Some(SortDirection::Desc));
        assert_eq!(request.window()?.page(), 1);
        assert_eq!(request.window()?.page_size(), 50);
        for query in [
            r#"{"deviceId":42}"#,
            r#"{"inputs":[]}"#,
            r#"{"start_time":"2026-11-01T00:00:00Z"}"#,
        ] {
            assert!(serde_json::from_str::<ActionPageRequest>(query).is_err());
        }
        let response = serde_json::to_value(ActionPageView {
            records: vec![sample_action()],
            total: u64::MAX,
            pages: 1,
            page: 1,
            page_size: 50,
        })?;
        assert_eq!(response["total"], "18446744073709551615");
        let input = &response["records"][0]["inputs"][0];
        assert_eq!(input["data_type"], 5);
        assert_eq!(input["default_value"], 12);
        assert_eq!(input["driver_config"], json!({"register":[5,6]}));
        let (input, output) = schema::roots::<ActionPageRequest, ActionPageView>()?;
        assert_eq!(input["additionalProperties"], false);
        assert!(input["properties"]["deviceId"].is_null());
        assert_eq!(output["additionalProperties"], false);
        assert_eq!(
            output["$defs"]["ActionParameter"]["additionalProperties"],
            false
        );
        assert_eq!(output["properties"]["total"]["type"], "string");
        if let Some(directory) = env::var_os("NG_GATEWAY_ACTION_PAGE_SCHEMA_OUTPUT") {
            schema::write(Path::new(&directory), &input, &output, &response)?;
        }
        Ok(())
    }
}
