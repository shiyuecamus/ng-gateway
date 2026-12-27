//! Model converter for the DNP3 driver.
//!
//! Converts DB models (`ChannelModel`, `DeviceModel`, `PointModel`, `ActionModel`) into typed
//! runtime objects used by the driver implementation.
//!
//! IMPORTANT:
//! - Conversions MUST be deterministic.
//! - Conversions MUST NOT perform any network or blocking I/O.

use super::types::{
    Dnp3Action, Dnp3Channel, Dnp3CommandType, Dnp3ControlMode, Dnp3Device, Dnp3Parameter,
    Dnp3Point, Dnp3PointGroup,
};
use crate::types::Dnp3ChannelConfig;
use ng_gateway_models::value::data_type::DataType;
use ng_gateway_sdk::{
    error::{DriverError, DriverResult},
    southward::{
        model::{ActionModel, ChannelModel, DeviceModel, PointModel},
        types::{AccessMode, CollectionType},
        RuntimeAction, RuntimeChannel, RuntimeDevice, RuntimeParameter, RuntimePoint,
    },
    supervision::converter::SouthwardModelConverter,
};
use std::sync::Arc;

#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct PointConfig {
    group: Dnp3PointGroup,
    index: u16,
    control_mode: Option<Dnp3ControlMode>,
}

#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct ParameterConfig {
    group: Dnp3CommandType,
    index: u16,
    control_mode: Option<Dnp3ControlMode>,
    crob_count: Option<u8>,
    crob_on_time_ms: Option<u32>,
    crob_off_time_ms: Option<u32>,
}

/// Default model converter for the DNP3 driver.
#[derive(Debug, Clone, Default)]
pub struct Dnp3Converter;

impl SouthwardModelConverter for Dnp3Converter {
    fn convert_runtime_channel(
        &self,
        channel: ChannelModel,
    ) -> DriverResult<Arc<dyn RuntimeChannel>> {
        let config: Dnp3ChannelConfig = serde_json::from_value(channel.driver_config)
            .map_err(|error| DriverError::ConfigurationError(error.to_string()))?;
        config.validate()?;
        if channel.collection_type != CollectionType::Report {
            return Err(DriverError::ConfigurationError("DNP3 requires Report collection mode; the native association owns integrity/event scans".into()));
        }
        Ok(Arc::new(Dnp3Channel {
            id: channel.id,
            name: channel.name,
            status: channel.status,
            driver_id: channel.driver_id,
            collection_type: channel.collection_type,
            report_type: channel.report_type,
            period: channel.period,
            connection_policy: channel.connection_policy,
            config,
        }))
    }

    fn convert_runtime_device(&self, device: DeviceModel) -> DriverResult<Arc<dyn RuntimeDevice>> {
        Ok(Arc::new(Dnp3Device {
            id: device.id,
            channel_id: device.channel_id,
            device_name: device.device_name,
            device_type: device.device_type,
            status: device.status,
        }))
    }

    fn convert_runtime_point(&self, point: PointModel) -> DriverResult<Arc<dyn RuntimePoint>> {
        let PointConfig {
            group,
            index,
            control_mode,
        } = serde_json::from_value(point.driver_config)
            .map_err(|error| DriverError::ConfigurationError(format!("DNP3 point: {error}")))?;
        let writable = matches!(point.access_mode, AccessMode::Write | AccessMode::ReadWrite);
        if writable
            && (!matches!(
                group,
                Dnp3PointGroup::BinaryOutput | Dnp3PointGroup::AnalogOutput
            ) || control_mode.is_none())
        {
            return Err(DriverError::ConfigurationError(
                "Writable DNP3 output point requires an explicit controlMode".into(),
            ));
        }
        if !writable && control_mode.is_some() {
            return Err(DriverError::ConfigurationError(
                "Read-only DNP3 point cannot configure controlMode".into(),
            ));
        }

        Ok(Arc::new(Dnp3Point {
            id: point.id,
            device_id: point.device_id,
            name: point.name,
            key: point.key,
            r#type: point.r#type,
            data_type: point.data_type,
            access_mode: point.access_mode,
            unit: point.unit,
            min_value: point.min_value,
            max_value: point.max_value,
            transform: point.transform,
            group,
            index,
            control_mode,
        }))
    }

    fn convert_runtime_action(&self, action: ActionModel) -> DriverResult<Arc<dyn RuntimeAction>> {
        let inputs = action
            .inputs
            .into_iter()
            .map(|input| {
                let ParameterConfig { group, index, control_mode, crob_count, crob_on_time_ms, crob_off_time_ms } = serde_json::from_value(input.driver_config)
                    .map_err(|error| DriverError::ConfigurationError(format!("DNP3 parameter: {error}")))?;
                if crob_count == Some(0) || (group != Dnp3CommandType::CROB && (crob_count.is_some() || crob_on_time_ms.is_some() || crob_off_time_ms.is_some())) {
                    return Err(DriverError::ConfigurationError("CROB timing/count applies only to CROB and count must be positive".into()));
                }
                match group {
                    Dnp3CommandType::AnalogOutputCommand if !matches!(input.data_type, DataType::Int16 | DataType::Int32 | DataType::Float32 | DataType::Float64) => {
                        return Err(DriverError::ConfigurationError("DNP3 analog output requires native Int16, Int32, Float32 or Float64 wire type".into()));
                    }
                    Dnp3CommandType::CROB if input.data_type != DataType::UInt8 => {
                        return Err(DriverError::ConfigurationError(
                            "DNP3 CROB command requires UInt8 control-code input".into(),
                        ));
                    }
                    Dnp3CommandType::CROB | Dnp3CommandType::AnalogOutputCommand
                        if control_mode.is_none() =>
                    {
                        return Err(DriverError::ConfigurationError(
                            "DNP3 output command requires an explicit controlMode".into(),
                        ));
                    }
                    Dnp3CommandType::WarmRestart | Dnp3CommandType::ColdRestart
                        if control_mode.is_some() || input.data_type != DataType::Boolean =>
                    {
                        return Err(DriverError::ConfigurationError(
                            "DNP3 restart requires a Boolean confirmation and no controlMode"
                                .into(),
                        ));
                    }
                    _ => {}
                }

                Ok(Dnp3Parameter {
                    name: input.name,
                    key: input.key,
                    data_type: input.data_type,
                    required: input.required,
                    default_value: input.default_value,
                    max_value: input.max_value,
                    min_value: input.min_value,
                    transform: input.transform,
                    group,
                    index,
                    control_mode,
                    crob_count,
                    crob_on_time_ms,
                    crob_off_time_ms,
                })
            })
            .collect::<DriverResult<Vec<Dnp3Parameter>>>()?;

        Ok(Arc::new(Dnp3Action {
            id: action.id,
            device_id: action.device_id,
            name: action.name,
            command: action.command,
            input_parameters: inputs
                .into_iter()
                .map(|parameter| Arc::new(parameter) as Arc<dyn RuntimeParameter>)
                .collect(),
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ng_gateway_sdk::{southward::model::Parameter, transform::Transform};
    use serde_json::{json, Value};

    fn action(data_type: DataType, driver_config: Value) -> ActionModel {
        ActionModel {
            target: ng_gateway_models::control::method::ActionTarget::Parameters,
            id: 1,
            device_id: 1,
            name: "native command".into(),
            command: "output".into(),
            inputs: vec![Parameter {
                name: "value".into(),
                key: "value".into(),
                data_type,
                required: true,
                default_value: None,
                max_value: None,
                min_value: None,
                transform: Transform::default(),
                driver_config,
            }],
        }
    }

    #[test]
    fn malformed_control_fields_are_rejected_before_native_builder_defaults() {
        for config in [
            json!({"group":12,"index":0,"controlMode":"directOperate","crobCount":"invalid"}),
            json!({"group":12,"index":0,"controlMode":"directOperate","crobCount":0}),
            json!({"group":12,"index":0,"controlMode":"directOperate","crobCount":256}),
            json!({"group":12,"index":0,"controlMode":"directOperate","crobOnTimeMs":-1}),
            json!({"group":12,"index":0,"controlMode":"directOperate","crobOffTimeMs":4294967296_u64}),
            json!({"group":12,"index":65536,"controlMode":"directOperate"}),
            json!({"group":12,"index":0,"controlMode":"directOperate","control_mode":"selectBeforeOperate"}),
        ] {
            assert!(matches!(
                Dnp3Converter.convert_runtime_action(action(DataType::UInt8, config)),
                Err(DriverError::ConfigurationError(_))
            ));
        }
    }

    #[test]
    fn analog_wire_types_match_native_variations_and_crob_fields_do_not_leak_to_other_services() {
        let config = json!({"group":41,"index":0,"controlMode":"directOperate"});
        for data_type in [
            DataType::Int16,
            DataType::Int32,
            DataType::Float32,
            DataType::Float64,
        ] {
            assert!(Dnp3Converter
                .convert_runtime_action(action(data_type, config.clone()))
                .is_ok());
        }
        for data_type in [
            DataType::Boolean,
            DataType::UInt16,
            DataType::UInt32,
            DataType::Int64,
        ] {
            assert!(Dnp3Converter
                .convert_runtime_action(action(data_type, config.clone()))
                .is_err());
        }
        assert!(Dnp3Converter
            .convert_runtime_action(action(
                DataType::Float64,
                json!({"group":41,"index":0,"controlMode":"directOperate","crobCount":1})
            ))
            .is_err());
        assert!(Dnp3Converter
            .convert_runtime_action(action(
                DataType::Boolean,
                json!({"group":200,"index":0,"crobOnTimeMs":1})
            ))
            .is_err());
    }
}
