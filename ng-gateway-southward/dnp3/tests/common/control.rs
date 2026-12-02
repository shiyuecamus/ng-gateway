//! DNP3 control inputs shared by the action and TCP peer tests.

use ng_driver_dnp3::types::{Dnp3Action, Dnp3CommandType, Dnp3ControlMode, Dnp3Parameter};
use ng_gateway_models::value::data_type::DataType;
use ng_gateway_sdk::transform::Transform;
use std::sync::Arc;

pub fn build_test_actions(device_id: i32) -> Vec<Dnp3Action> {
    vec![
        Dnp3Action {
            id: 1,
            device_id,
            name: "Control Relay 0".to_string(),
            command: "control_relay".to_string(),
            input_parameters: vec![Arc::new(Dnp3Parameter {
                name: "Value".to_string(),
                key: "value".to_string(),
                data_type: DataType::UInt8,
                required: true,
                default_value: None,
                max_value: None,
                min_value: None,
                transform: Transform::default(),
                group: Dnp3CommandType::CROB,
                index: 0,
                control_mode: Some(Dnp3ControlMode::SelectBeforeOperate),
                // CROB-only fields. Tests keep them empty so driver defaults are exercised.
                crob_count: None,
                crob_on_time_ms: None,
                crob_off_time_ms: None,
            })],
        },
        Dnp3Action {
            id: 2,
            device_id,
            name: "Analog Output 0".to_string(),
            command: "analog_output".to_string(),
            input_parameters: vec![Arc::new(Dnp3Parameter {
                name: "Value".to_string(),
                key: "value".to_string(),
                data_type: DataType::Float32,
                required: true,
                default_value: None,
                max_value: None,
                min_value: None,
                transform: Transform::default(),
                group: Dnp3CommandType::AnalogOutputCommand,
                index: 0,
                control_mode: Some(Dnp3ControlMode::SelectBeforeOperate),
                // CROB-only fields. Not applicable for analog outputs.
                crob_count: None,
                crob_on_time_ms: None,
                crob_off_time_ms: None,
            })],
        },
    ]
}
