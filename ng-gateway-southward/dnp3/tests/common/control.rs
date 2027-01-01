//! DNP3 control inputs shared by the action and TCP peer tests.

use ng_driver_dnp3::types::{
    Command, CrobTiming, Dnp3Action, Dnp3ControlMode, Dnp3Parameter, Output, OutputCommand,
};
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
                index: 0,
                command: Command::Output(OutputCommand {
                    mode: Dnp3ControlMode::SelectBeforeOperate,
                    output: Output::Relay(CrobTiming::default()),
                }),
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
                index: 0,
                command: Command::Output(OutputCommand {
                    mode: Dnp3ControlMode::SelectBeforeOperate,
                    output: Output::Analog,
                }),
            })],
        },
    ]
}
