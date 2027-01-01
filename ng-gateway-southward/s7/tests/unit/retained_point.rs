//! The native model owner adds the value and Arc layout to this backing charge.

use crate::converter::S7Converter;
use ng_gateway_models::value::data_type::DataType;
use ng_gateway_sdk::{
    southward::{
        model::PointModel,
        types::{AccessMode, DataPointType},
    },
    supervision::converter::SouthwardModelConverter,
    transform::Transform,
};
use serde_json::json;
use std::error::Error;

#[test]
fn converted_point_keeps_string_capacities_and_releases_address_input() -> Result<(), Box<dyn Error>>
{
    for unit in [None, Some("°C")] {
        let mut name = String::with_capacity(79);
        name.push_str("Temperature");
        let mut key = String::with_capacity(71);
        key.push_str("t1");
        let unit = unit.map(|value| {
            let mut text = String::with_capacity(37);
            text.push_str(value);
            text
        });
        let expected = name.capacity() + key.capacity() + unit.as_ref().map_or(0, String::capacity);
        let point = S7Converter.convert_runtime_point(PointModel {
            id: 1,
            device_id: 2,
            name,
            key,
            r#type: DataPointType::Telemetry,
            data_type: DataType::UInt16,
            access_mode: AccessMode::Read,
            unit,
            min_value: None,
            max_value: None,
            transform: Transform::default(),
            driver_config: json!({"address": "DB1.W3500"}),
        })?;
        assert_eq!(point.retained_backing_bytes(), Some(expected));
    }
    Ok(())
}
