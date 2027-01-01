//! Point page request and response roots.

use super::query::{self, PageQueryError, SortDirection};
use ng_gateway_models::{
    change::NullablePatch,
    query::PageWindow,
    value::{data_type::DataType, range::NumericBound},
};
use serde::{Deserialize, Serialize};
use serde_aux::prelude::deserialize_option_number_from_string;
use serde_json::Value;
use validator::Validate;

/// A decoded point page query. Omitted page fields select the shared defaults.
#[derive(Debug, Deserialize, Validate)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
pub struct PointPageRequest {
    /// Point name substring filter.
    pub name: Option<String>,
    /// Exact point key filter.
    pub key: Option<String>,
    /// Exact owning device filter.
    #[serde(default, deserialize_with = "deserialize_option_number_from_string")]
    #[cfg_attr(test, schemars(schema_with = "super::schema::numeric_filter_schema"))]
    pub device_id: Option<i32>,
    /// Exact point kind filter.
    #[serde(default, deserialize_with = "deserialize_option_number_from_string")]
    #[cfg_attr(test, schemars(schema_with = "super::schema::numeric_filter_schema"))]
    pub r#type: Option<i32>,
    /// Exact wire data type filter.
    #[serde(default, deserialize_with = "deserialize_option_number_from_string")]
    #[cfg_attr(test, schemars(schema_with = "super::schema::numeric_filter_schema"))]
    pub data_type: Option<i32>,
    /// Exact access mode filter.
    #[serde(default, deserialize_with = "deserialize_option_number_from_string")]
    #[cfg_attr(test, schemars(schema_with = "super::schema::numeric_filter_schema"))]
    pub access_mode: Option<i32>,
    /// One-based page number expressed in the query string.
    pub page: Option<String>,
    /// Maximum number of rows expressed in the query string.
    pub page_size: Option<String>,
    /// Requested sort field, interpreted against the point whitelist.
    pub sort_by: Option<String>,
    /// Direction when the requested sort field is recognized.
    pub sort_order: Option<SortDirection>,
}

impl PointPageRequest {
    /// Parse the explicit paging fields and validate them with the shared window.
    pub fn window(&self) -> Result<PageWindow, PageQueryError> {
        query::window(self.page.as_deref(), self.page_size.as_deref())
    }
}

/// One complete point configuration returned by detail, list and page.
#[derive(Debug, Serialize)]
#[cfg_attr(test, derive(schemars::JsonSchema), schemars(deny_unknown_fields))]
pub struct PointDetailView {
    /// Point identifier.
    pub id: i32,
    /// Owning device identifier.
    pub device_id: i32,
    /// Point name.
    pub name: String,
    /// Point key.
    pub key: String,
    /// Original numeric point kind.
    pub r#type: i16,
    /// Original numeric wire data type.
    #[cfg_attr(test, schemars(with = "super::schema::DataTypeCode"))]
    pub data_type: DataType,
    /// Original numeric access mode.
    pub access_mode: i16,
    /// Optional physical unit.
    pub unit: Option<String>,
    /// Optional lower bound.
    #[cfg_attr(test, schemars(with = "Option<super::schema::NumericBound>"))]
    pub min_value: Option<NumericBound>,
    /// Optional upper bound.
    #[cfg_attr(test, schemars(with = "Option<super::schema::NumericBound>"))]
    pub max_value: Option<NumericBound>,
    /// Optional logical type after transformation.
    #[cfg_attr(test, schemars(with = "Option<super::schema::DataTypeCode>"))]
    pub transform_data_type: Option<DataType>,
    /// Optional affine scale.
    pub transform_scale: Option<f64>,
    /// Optional affine offset.
    pub transform_offset: Option<f64>,
    /// Whether to negate the transformed value.
    pub transform_negate: bool,
    /// Driver-specific configuration JSON.
    #[cfg_attr(test, schemars(with = "super::schema::JsonValue"))]
    pub driver_config: Value,
}

/// Path of a single point detail read.
#[derive(Deserialize, Validate)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
pub struct PointDetailRequest {
    /// Requested point identifier.
    pub id: i32,
}

/// The point list accepts no JSON body.
#[derive(Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
pub struct PointListRequest;

/// Points in the repository's selected order.
#[derive(Debug, Serialize)]
#[cfg_attr(test, derive(schemars::JsonSchema), schemars(rename = "PointListView"))]
#[serde(transparent)]
pub struct PointListView(pub Vec<PointDetailView>);

/// Create a point under the selected device.
#[derive(Debug, Deserialize, Validate)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
pub struct PointCreateRequest {
    /// Owning device.
    pub device_id: i32,
    /// Point name.
    pub name: String,
    /// Unique configured key on this device.
    pub key: String,
    /// Attribute or telemetry kind.
    #[validate(range(min = 0, max = 1))]
    pub r#type: i16,
    /// Native value type.
    #[cfg_attr(test, schemars(with = "super::schema::DataTypeCode"))]
    pub data_type: DataType,
    /// Read, write or read/write access.
    #[validate(range(min = 0, max = 2))]
    pub access_mode: i16,
    /// Physical unit.
    pub unit: Option<String>,
    /// Physical lower bound.
    #[cfg_attr(test, schemars(with = "Option<super::schema::NumericBound>"))]
    pub min_value: Option<NumericBound>,
    /// Physical upper bound.
    #[cfg_attr(test, schemars(with = "Option<super::schema::NumericBound>"))]
    pub max_value: Option<NumericBound>,
    /// Value type after transformation.
    #[cfg_attr(test, schemars(with = "Option<super::schema::DataTypeCode>"))]
    pub transform_data_type: Option<DataType>,
    /// Transform scale.
    pub transform_scale: Option<f64>,
    /// Transform offset.
    pub transform_offset: Option<f64>,
    /// Negation after affine conversion.
    pub transform_negate: bool,
    /// Driver-owned configuration, whose keys follow that driver's schema.
    #[cfg_attr(test, schemars(with = "super::schema::JsonValue"))]
    pub driver_config: Value,
}

/// The `data` payload of a successful point page response.
#[derive(Debug, Serialize)]
#[cfg_attr(test, derive(schemars::JsonSchema), schemars(deny_unknown_fields))]
pub struct PointPageView {
    /// Complete rows in the selected window.
    pub records: Vec<PointDetailView>,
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

/// Update one point with explicit changes to nullable settings.
#[derive(Debug, Deserialize, Validate)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
pub struct PointUpdateRequest {
    /// Existing point identifier.
    pub id: i32,
    /// Owning device selected for the point.
    pub device_id: i32,
    /// Configured name.
    pub name: String,
    /// Configured key.
    pub key: String,
    /// Numeric point kind, attribute or telemetry.
    #[validate(range(min = 0, max = 1))]
    pub r#type: i16,
    /// Logical wire data type.
    #[cfg_attr(test, schemars(with = "super::schema::DataTypeCode"))]
    pub data_type: DataType,
    /// Numeric read, write, or read/write access code.
    #[validate(range(min = 0, max = 2))]
    pub access_mode: i16,
    /// Unit change. Null clears the configured unit.
    #[serde(default)]
    #[cfg_attr(test, schemars(with = "Option<String>"))]
    pub unit: NullablePatch<String>,
    /// Lower bound change. Null clears the configured lower bound.
    #[serde(default)]
    #[cfg_attr(test, schemars(with = "Option<super::schema::NumericBound>"))]
    pub min_value: NullablePatch<NumericBound>,
    /// Upper bound change. Null clears the configured upper bound.
    #[serde(default)]
    #[cfg_attr(test, schemars(with = "Option<super::schema::NumericBound>"))]
    pub max_value: NullablePatch<NumericBound>,
    /// Output data type change. Null clears the override.
    #[serde(default)]
    #[cfg_attr(test, schemars(with = "Option<super::schema::DataTypeCode>"))]
    pub transform_data_type: NullablePatch<DataType>,
    /// Affine scale change. Null clears the override.
    #[serde(default)]
    #[cfg_attr(test, schemars(with = "Option<f64>"))]
    pub transform_scale: NullablePatch<f64>,
    /// Affine offset change. Null clears the override.
    #[serde(default)]
    #[cfg_attr(test, schemars(with = "Option<f64>"))]
    pub transform_offset: NullablePatch<f64>,
    /// Whether to negate the transformed value.
    pub transform_negate: bool,
    /// Driver-specific configuration JSON.
    #[cfg_attr(test, schemars(with = "super::schema::JsonValue"))]
    pub driver_config: Value,
}

#[cfg(test)]
mod tests {
    use super::{
        DataType, NullablePatch, PointCreateRequest, PointDetailRequest, PointDetailView,
        PointListRequest, PointListView, PointPageRequest, PointPageView, PointUpdateRequest,
        SortDirection,
    };
    use crate::management::{
        commissioning::{wire::edit_review, EditReviewView},
        schema,
    };
    use serde_json::json;
    use std::{env, error::Error, path::Path};
    use validator::Validate;

    fn sample_point() -> PointDetailView {
        PointDetailView {
            id: 7,
            device_id: 42,
            name: "Pressure".into(),
            key: "pressure".into(),
            r#type: 0,
            data_type: DataType::Int32,
            access_mode: 2,
            unit: Some("kPa".into()),
            min_value: Some((-1.25_f64).try_into().expect("finite fixture bound")),
            max_value: Some((200.5_f64).try_into().expect("finite fixture bound")),
            transform_data_type: Some(DataType::Int64),
            transform_scale: Some(0.125),
            transform_offset: None,
            transform_negate: true,
            driver_config: json!({"register": [7, 8]}),
        }
    }

    #[test]
    fn point_create_schema_and_wire_match() -> Result<(), Box<dyn Error>> {
        let mut object = serde_json::to_value(sample_point())?;
        object
            .as_object_mut()
            .ok_or("expected point record")?
            .remove("id");
        let input: PointCreateRequest = serde_json::from_value(object.clone())?;
        input.validate()?;
        assert_eq!(input.min_value, sample_point().min_value);
        object["minValue"] = json!(13);
        assert!(serde_json::from_value::<PointCreateRequest>(object).is_err());
        let (mut input, mut output) = schema::roots::<PointCreateRequest, EditReviewView>()?;
        output["title"] = json!("PointCreateView");
        let fields = [
            "device_id",
            "name",
            "key",
            "type",
            "data_type",
            "access_mode",
            "unit",
            "min_value",
            "max_value",
            "transform_data_type",
            "transform_scale",
            "transform_offset",
            "transform_negate",
            "driver_config",
        ];
        schema::allow_positional(&mut input, &fields, fields.len())?;
        if let Some(directory) = env::var_os("NG_GATEWAY_POINT_CREATE_SCHEMA_OUTPUT") {
            schema::write(
                Path::new(&directory),
                &input,
                &output,
                &serde_json::to_value(edit_review())?,
            )?;
        }
        Ok(())
    }

    #[test]
    fn point_detail_schema_and_wire_match() -> Result<(), Box<dyn Error>> {
        let (input, output) = schema::roots::<PointDetailRequest, PointDetailView>()?;
        let response = serde_json::to_value(sample_point())?;
        assert_eq!(response["data_type"], 5);
        assert!(response.get("driver_config").is_some());
        if let Some(directory) = env::var_os("NG_GATEWAY_POINT_DETAIL_SCHEMA_OUTPUT") {
            schema::write(Path::new(&directory), &input, &output, &response)?;
        }
        Ok(())
    }

    #[test]
    fn point_list_schema_and_wire_match() -> Result<(), Box<dyn Error>> {
        let (input, output) = schema::roots::<PointListRequest, PointListView>()?;
        let response = serde_json::to_value(PointListView(vec![sample_point()]))?;
        assert_eq!(response[0], serde_json::to_value(sample_point())?);
        if let Some(directory) = env::var_os("NG_GATEWAY_POINT_LIST_SCHEMA_OUTPUT") {
            schema::write(Path::new(&directory), &input, &output, &response)?;
        }
        Ok(())
    }

    #[test]
    fn point_update_schema_and_wire_match() -> Result<(), Box<dyn Error>> {
        let request = json!({"id": 7, "device_id": 3, "name": "Temperature", "key": "temp", "type": 1,
            "data_type": 14, "access_mode": 0, "transform_negate": false, "driver_config": {"register": 4}});
        let keep: PointUpdateRequest = serde_json::from_value(request.clone())?;
        keep.validate()?;
        assert_eq!(keep.data_type, DataType::Int128);
        assert_eq!(keep.unit, NullablePatch::Keep);
        assert_eq!(keep.transform_scale, NullablePatch::Keep);
        let mut edited = request.clone();
        edited["unit"] = json!(null);
        edited["min_value"] = json!(-12.5);
        edited["transform_data_type"] = json!(null);
        edited["transform_scale"] = json!(0);
        let changed: PointUpdateRequest = serde_json::from_value(edited)?;
        assert_eq!(changed.unit, NullablePatch::Clear);
        assert_eq!(
            changed.min_value,
            NullablePatch::Set((-12.5_f64).try_into()?)
        );
        assert_eq!(changed.transform_data_type, NullablePatch::Clear);
        assert_eq!(changed.transform_scale, NullablePatch::Set(0.0));
        let mut invalid = request.clone();
        invalid["type"] = json!(2);
        assert!(serde_json::from_value::<PointUpdateRequest>(invalid)?
            .validate()
            .is_err());
        let mut obsolete = request;
        obsolete["unit_name"] = json!("C");
        assert!(serde_json::from_value::<PointUpdateRequest>(obsolete).is_err());
        let (mut input, mut output) = schema::roots::<PointUpdateRequest, EditReviewView>()?;
        output["title"] = json!("PointUpdateView");
        let fields = [
            "id",
            "device_id",
            "name",
            "key",
            "type",
            "data_type",
            "access_mode",
            "unit",
            "min_value",
            "max_value",
            "transform_data_type",
            "transform_scale",
            "transform_offset",
            "transform_negate",
            "driver_config",
        ];
        schema::allow_positional(&mut input, &fields, fields.len())?;
        if let Some(directory) = env::var_os("NG_GATEWAY_POINT_UPDATE_SCHEMA_OUTPUT") {
            let response = serde_json::to_value(edit_review())?;
            assert_eq!(
                response["channels"][0]["expected"],
                json!("9007199254740993")
            );
            schema::write(Path::new(&directory), &input, &output, &response)?;
        }
        Ok(())
    }

    #[test]
    fn point_page_schema_and_wire_match() -> Result<(), Box<dyn Error>> {
        let request: PointPageRequest =
            serde_json::from_str(r#"{"device_id":"42","sort_by":"name","sort_order":"desc"}"#)?;
        assert_eq!(request.device_id, Some(42));
        assert_eq!(request.sort_order, Some(SortDirection::Desc));
        assert_eq!(request.window()?.page(), 1);
        assert_eq!(request.window()?.page_size(), 50);
        for query in [r#"{"sortBy":"name"}"#, r#"{"driver_config":{}}"#] {
            assert!(serde_json::from_str::<PointPageRequest>(query).is_err());
        }
        let response = serde_json::to_value(PointPageView {
            records: vec![sample_point()],
            total: u64::MAX,
            pages: 1,
            page: 1,
            page_size: 50,
        })?;
        assert_eq!(response["total"], "18446744073709551615");
        assert_eq!(response["records"][0]["min_value"], -1.25);
        assert_eq!(
            response["records"][0]["driver_config"],
            json!({"register": [7, 8]})
        );
        let (input, output) = schema::roots::<PointPageRequest, PointPageView>()?;
        assert_eq!(input["additionalProperties"], false);
        assert!(input["properties"]["sortBy"].is_null());
        assert_eq!(output["additionalProperties"], false);
        assert_eq!(
            output["$defs"]["PointDetailView"]["additionalProperties"],
            false
        );
        assert_eq!(output["properties"]["total"]["type"], "string");
        if let Some(directory) = env::var_os("NG_GATEWAY_POINT_PAGE_SCHEMA_OUTPUT") {
            schema::write(Path::new(&directory), &input, &output, &response)?;
        }
        Ok(())
    }
}
