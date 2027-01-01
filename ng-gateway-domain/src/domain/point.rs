use super::common::SortParams;
use crate::enums::common::{AccessMode, DataPointType};
use ng_gateway_models::{
    query::PageWindow,
    value::{
        data_type::DataType,
        range::{NumericBound, TypedRange},
    },
};
use ng_gateway_sdk::{
    error::DriverError,
    ui_schema::{FromValidatedRow, RowMappingContext, ValidatedRow},
};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value as Json};
use validator::Validate;

/// Validated point filters, sorting and numbered window for persistence.
pub struct PointPageQuery {
    /// Optional fuzzy search by name
    pub name: Option<String>,
    /// Optional exact search by key
    pub key: Option<String>,
    /// Optional filter by device id
    pub device_id: Option<i32>,
    /// Optional filter by data point type
    pub r#type: Option<i32>,
    /// Optional filter by data type
    pub data_type: Option<i32>,
    /// Optional filter by access mode
    pub access_mode: Option<i32>,
    /// Validated one-based window.
    pub window: PageWindow,
    /// Original repository sort selection.
    pub sort: SortParams,
}

/// Payload to create a new point
#[derive(Clone, Debug, PartialEq, Deserialize, Validate, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct NewPoint {
    /// Device id
    pub device_id: i32,
    /// Name
    pub name: String,
    /// Key
    pub key: String,
    /// Type
    pub r#type: DataPointType,
    /// Data type
    pub data_type: DataType,
    /// Access mode
    pub access_mode: AccessMode,
    /// Unit
    pub unit: Option<String>,
    /// Min value
    pub min_value: Option<NumericBound>,
    /// Max value
    pub max_value: Option<NumericBound>,
    /// Logical data type for transform (optional).
    pub transform_data_type: Option<DataType>,
    /// Transform scale factor (optional).
    pub transform_scale: Option<f64>,
    /// Transform offset (optional).
    pub transform_offset: Option<f64>,
    /// Whether to negate after affine mapping.
    pub transform_negate: bool,
    /// Driver configuration payload
    pub driver_config: Json,
}

impl FromValidatedRow for NewPoint {
    /// Build `NewPoint` from a validated import row.
    ///
    /// Assumes field-level validation has ensured presence and basic type constraints
    /// for the required fields. Performs minimal checks and maps enum codes.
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
        let name = ensure_str(&row.values, "name", row.row_index)?;
        let key = ensure_str(&row.values, "key", row.row_index)?;

        let typ_code = get_enum_i16(&row.values, "type").ok_or(DriverError::ExecutionError(
            format!("row {}: invalid type", row.row_index),
        ))?;

        let data_type_code = get_enum_i16(&row.values, "data_type").ok_or(
            DriverError::ExecutionError(format!("row {}: invalid data_type", row.row_index)),
        )?;
        let access_mode_code = get_enum_i16(&row.values, "access_mode").ok_or(
            DriverError::ExecutionError(format!("row {}: invalid access_mode", row.row_index)),
        )?;

        let r#type = DataPointType::try_from(typ_code)
            .map_err(|e| DriverError::ExecutionError(format!("row {}: {}", row.row_index, e)))?;

        let data_type = DataType::try_from(data_type_code).map_err(|code| {
            DriverError::ExecutionError(format!(
                "row {}: Unsupported data type: {code}",
                row.row_index
            ))
        })?;

        let access_mode = AccessMode::try_from(access_mode_code)
            .map_err(|e| DriverError::ExecutionError(format!("row {}: {}", row.row_index, e)))?;

        let unit = row
            .values
            .get("unit")
            .and_then(|v| v.as_str())
            .map(|s| s.to_string());
        let transform_data_type = row
            .values
            .get("transform_data_type")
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
        let min_value = limit("min_value")?;
        let max_value = limit("max_value")?;
        TypedRange::new(logical, min_value, max_value).map_err(|cause| {
            DriverError::ValidationError(format!("row {}: {cause}", row.row_index))
        })?;
        let transform_scale = row.values.get("transform_scale").and_then(|v| v.as_f64());
        let transform_offset = row.values.get("transform_offset").and_then(|v| v.as_f64());
        let transform_negate = row
            .values
            .get("transform_negate")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);

        let driver_config = row
            .values
            .get("driver_config")
            .cloned()
            .unwrap_or(Json::Object(Map::new()));

        Ok(NewPoint {
            device_id,
            name,
            key,
            r#type,
            data_type,
            access_mode,
            unit,
            min_value,
            max_value,
            transform_data_type,
            transform_scale,
            transform_offset,
            transform_negate,
            driver_config,
        })
    }
}

/// Configuration command for an existing point.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UpdatePoint {
    /// Point id
    pub id: i32,
    /// Device ID
    pub device_id: i32,
    /// Name
    pub name: String,
    /// Key
    pub key: String,
    /// Type
    pub r#type: DataPointType,
    /// Data type
    pub data_type: DataType,
    /// Access mode
    pub access_mode: AccessMode,
    /// Unit (use Some(None) to clear)
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        with = "serde_with::rust::double_option"
    )]
    pub unit: Option<Option<String>>,
    /// Min value (use Some(None) to clear)
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        with = "serde_with::rust::double_option"
    )]
    pub min_value: Option<Option<NumericBound>>,
    /// Max value (use Some(None) to clear)
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        with = "serde_with::rust::double_option"
    )]
    pub max_value: Option<Option<NumericBound>>,
    /// Logical data type change, including an explicit clear.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        with = "serde_with::rust::double_option"
    )]
    pub transform_data_type: Option<Option<DataType>>,
    /// Transform scale change, including an explicit clear.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        with = "serde_with::rust::double_option"
    )]
    pub transform_scale: Option<Option<f64>>,
    /// Transform offset change, including an explicit clear.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        with = "serde_with::rust::double_option"
    )]
    pub transform_offset: Option<Option<f64>>,
    /// Whether to negate after affine mapping.
    pub transform_negate: bool,
    /// Driver configuration payload
    pub driver_config: Json,
}
