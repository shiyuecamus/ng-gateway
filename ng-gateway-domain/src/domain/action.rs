use super::common::SortParams;
use ng_gateway_models::{
    control::method::ActionTarget,
    query::PageWindow,
    value::{
        data_type::DataType,
        range::{NumericBound, TypedRange},
    },
};
use ng_gateway_sdk::{
    error::DriverError,
    southward::model::Parameter as ModelParameter,
    transform::Transform,
    ui_schema::{FromValidatedRow, RowMappingContext, ValidatedRow},
};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value as Json};
use validator::Validate;

/// Validated action filters, sorting and numbered window for persistence.
pub struct ActionPageQuery {
    /// Optional fuzzy search by action name
    pub name: Option<String>,
    /// Optional exact filter by command
    pub command: Option<String>,
    /// Optional filter by device id
    pub device_id: Option<i32>,
    /// Validated one-based window.
    pub window: PageWindow,
    /// Original repository sort selection.
    pub sort: SortParams,
}

/// Parameters in their original declaration order and numeric wire representation.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Parameters(pub Vec<Parameter>);

/// One configured action parameter, independent of the SQLite row that stores it.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Parameter {
    /// Name
    pub name: String,
    /// Key
    pub key: String,
    /// Data type
    pub data_type: DataType,
    /// Required
    pub required: bool,
    /// Default value
    pub default_value: Option<Json>,
    /// Max value
    pub max_value: Option<NumericBound>,
    /// Min value
    pub min_value: Option<NumericBound>,
    /// Optional logical data type. When `None`, logical type follows wire type.
    pub transform_data_type: Option<DataType>,
    /// Optional scale factor \(s\). When `None`, defaults to \(1.0\).
    pub transform_scale: Option<f64>,
    /// Optional offset \(o\). When `None`, defaults to \(0.0\).
    pub transform_offset: Option<f64>,
    /// Whether to negate after affine transform.
    #[serde(default)]
    pub transform_negate: bool,
    /// Driver configuration
    pub driver_config: Json,
}

impl From<Parameter> for ModelParameter {
    fn from(value: Parameter) -> Self {
        Self {
            name: value.name,
            key: value.key,
            data_type: value.data_type,
            required: value.required,
            default_value: value.default_value,
            max_value: value.max_value,
            min_value: value.min_value,
            transform: Transform {
                transform_data_type: value.transform_data_type,
                transform_scale: value.transform_scale,
                transform_offset: value.transform_offset,
                transform_negate: value.transform_negate,
            },
            driver_config: value.driver_config,
        }
    }
}

/// Action information used for read-only responses
#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ActionInfo {
    /// Action id
    pub id: i32,
    /// Device id
    pub device_id: i32,
    /// Action name
    pub name: String,
    /// Command name
    pub command: String,
    /// Input parameters
    pub inputs: Parameters,
    /// Exact operation declared for this action.
    pub target: ActionTarget,
}

/// Payload to create a new action
#[derive(Clone, Debug, PartialEq, Deserialize, Validate, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct NewAction {
    /// Device id
    pub device_id: i32,
    /// Action name
    pub name: String,
    /// Command name
    pub command: String,
    /// Input parameters
    pub inputs: Parameters,
    /// Exact operation declared for this action.
    pub target: ActionTarget,
}

impl FromValidatedRow for NewAction {
    /// Build `NewAction` from a validated import row. One row corresponds to one parameter.
    /// Caller may aggregate multiple rows (same name/command) into a single action by merging
    /// their `inputs` vectors at the web layer.
    fn from_validated_row(
        row: &ValidatedRow,
        context: &RowMappingContext,
    ) -> Result<Self, DriverError> {
        fn ensure_str(
            map: &Map<String, Json>,
            key: &str,
            row_idx: usize,
        ) -> Result<String, DriverError> {
            map.get(key)
                .and_then(|v| v.as_str())
                .filter(|s| !s.is_empty())
                .map(|s| s.to_string())
                .ok_or(DriverError::ExecutionError(format!(
                    "row {}: missing {}",
                    row_idx, key
                )))
        }

        fn as_i64(v: &Json) -> Option<i64> {
            match v {
                Json::Number(n) => n.as_i64(),
                Json::String(s) => s.parse::<i64>().ok(),
                _ => None,
            }
        }

        fn get_enum_i16(map: &Map<String, Json>, key: &str) -> Option<i16> {
            map.get(key)
                .and_then(as_i64)
                .and_then(|n| i16::try_from(n).ok())
        }

        let device_id = context.entity_id;
        let name = ensure_str(&row.values, "action_name", row.row_index)?;
        let command = ensure_str(&row.values, "command", row.row_index)?;

        // One parameter per row
        let param_name = ensure_str(&row.values, "param_name", row.row_index)?;
        let param_key = ensure_str(&row.values, "param_key", row.row_index)?;
        let dt_code = get_enum_i16(&row.values, "param_data_type").ok_or(
            DriverError::ExecutionError(format!("row {}: invalid param_data_type", row.row_index)),
        )?;
        let data_type = DataType::try_from(dt_code).map_err(|code| {
            DriverError::ExecutionError(format!(
                "row {}: Unsupported data type: {code}",
                row.row_index
            ))
        })?;

        let required = row
            .values
            .get("param_required")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        let default_value = row.values.get("param_default_value").cloned();
        let transform_data_type = row
            .values
            .get("param_transform_data_type")
            .and_then(|v| v.as_i64())
            .and_then(|n| i16::try_from(n).ok())
            .and_then(|n| DataType::try_from(n).ok());
        let logical = transform_data_type.unwrap_or(data_type);
        let limit = |key: &str| {
            row.values
                .get(key)
                .filter(|cell| !cell.is_null())
                .map(|cell| {
                    NumericBound::from_cell(logical, cell).map_err(|cause| {
                        DriverError::ValidationError(format!(
                            "row {}: invalid {key}: {cause}",
                            row.row_index
                        ))
                    })
                })
                .transpose()
        };
        let min_value = limit("param_min_value")?;
        let max_value = limit("param_max_value")?;
        TypedRange::new(logical, min_value, max_value).map_err(|cause| {
            DriverError::ValidationError(format!("row {}: {cause}", row.row_index))
        })?;
        let transform_scale = row
            .values
            .get("param_transform_scale")
            .and_then(|v| v.as_f64());
        let transform_offset = row
            .values
            .get("param_transform_offset")
            .and_then(|v| v.as_f64());
        let transform_negate = row
            .values
            .get("param_transform_negate")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        let driver_config = row
            .values
            .get("driver_config")
            .cloned()
            .unwrap_or(Json::Object(Map::new()));

        Ok(NewAction {
            target: ActionTarget::Parameters,
            device_id,
            name,
            command,
            inputs: Parameters(vec![Parameter {
                name: param_name,
                key: param_key,
                data_type,
                required,
                default_value,
                max_value,
                min_value,
                transform_data_type,
                transform_scale,
                transform_offset,
                transform_negate,
                driver_config,
            }]),
        })
    }
}

/// Payload to update an existing action
#[derive(Clone, Debug, PartialEq, Deserialize, Validate, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct UpdateAction {
    /// Action id
    pub id: i32,
    /// Device id
    pub device_id: i32,
    /// Action name
    pub name: String,
    /// Command name
    pub command: String,
    /// Input parameters
    pub inputs: Parameters,
    /// Exact operation declared for this action.
    pub target: ActionTarget,
}
