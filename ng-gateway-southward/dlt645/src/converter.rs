//! Model converter for the DL/T 645 driver.
//!
//! This module converts DB models (`ChannelModel`, `DeviceModel`, `PointModel`, `ActionModel`)
//! into typed runtime objects used by the driver implementation.
//!
//! IMPORTANT:
//! - Conversions MUST be deterministic.
//! - Conversions MUST NOT perform any network or blocking I/O.

use super::types::{
    parse_di_from_config, Dl645Action, Dl645Channel, Dl645Device, Dl645FunctionCode,
    Dl645Parameter, Dl645Point,
};
use ng_gateway_sdk::{
    error::{DriverError, DriverResult},
    southward::{
        model::{ActionModel, ChannelModel, DeviceModel, PointModel},
        RuntimeAction, RuntimeChannel, RuntimeDevice, RuntimePoint,
    },
    supervision::converter::SouthwardModelConverter,
};
use ng_proto_dlt645::{address::Address, di::Di};
use std::sync::Arc;

/// Default model converter for the DL/T 645 driver.
#[derive(Debug, Clone, Default)]
pub struct Dl645Converter;

impl SouthwardModelConverter for Dl645Converter {
    fn convert_runtime_channel(
        &self,
        channel: ChannelModel,
    ) -> DriverResult<Arc<dyn RuntimeChannel>> {
        Ok(Arc::new(Dl645Channel {
            id: channel.id,
            name: channel.name,
            status: channel.status,
            driver_id: channel.driver_id,
            collection_type: channel.collection_type,
            report_type: channel.report_type,
            period: channel.period,
            connection_policy: channel.connection_policy,
            config: serde_json::from_value(channel.driver_config).map_err(|e| {
                DriverError::ConfigurationError(format!(
                    "Failed to deserialize Dl645ChannelConfig: {e}"
                ))
            })?,
        }))
    }

    fn convert_runtime_device(&self, device: DeviceModel) -> DriverResult<Arc<dyn RuntimeDevice>> {
        let driver_config = device.driver_config.unwrap_or(serde_json::json!({}));
        let address = driver_config
            .get("address")
            .and_then(|v| v.as_str())
            .ok_or(DriverError::ConfigurationError(
                "Device address is required for DL/T 645 device".to_string(),
            ))?
            .to_string();
        let address = address.parse::<Address>().map_err(|e| {
            DriverError::ConfigurationError(format!("Invalid DL/T 645 address {address}: {e}"))
        })?;

        let password = driver_config
            .get("password")
            .and_then(|v| v.as_str())
            .ok_or(DriverError::ConfigurationError(
                "Device password is required for DL/T 645 device".to_string(),
            ))?
            .to_string();

        let operator_code = driver_config
            .get("operatorCode")
            .and_then(|v| v.as_str())
            .map(|v| v.to_string());

        Ok(Arc::new(Dl645Device {
            id: device.id,
            channel_id: device.channel_id,
            device_name: device.device_name,
            device_type: device.device_type,
            status: device.status,
            address,
            password,
            operator_code,
        }))
    }

    fn convert_runtime_point(&self, point: PointModel) -> DriverResult<Arc<dyn RuntimePoint>> {
        let driver_config = point.driver_config;
        let di = parse_di_from_config(&driver_config)?;
        let decimals = driver_config
            .get("decimals")
            .map(|value| serde_json::from_value::<u8>(value.clone()))
            .transpose()
            .map_err(|error| DriverError::ConfigurationError(error.to_string()))?;

        Ok(Arc::new(Dl645Point {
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
            di,
            decimals,
            bcd_bytes: driver_config
                .get("bcdBytes")
                .map(|value| serde_json::from_value(value.clone()))
                .transpose()
                .map_err(|error| DriverError::ConfigurationError(error.to_string()))?,
            bcd_signed: driver_config
                .get("bcdSigned")
                .map(|value| serde_json::from_value(value.clone()))
                .transpose()
                .map_err(|error| DriverError::ConfigurationError(error.to_string()))?
                .unwrap_or(false),
        }))
    }

    fn convert_runtime_action(&self, action: ActionModel) -> DriverResult<Arc<dyn RuntimeAction>> {
        let inputs = action
            .inputs
            .into_iter()
            .map(|input| {
                let driver_config = input.driver_config;
                let di = driver_config
                    .get("di")
                    .and_then(|v| v.as_str())
                    .map(|v| {
                        v.parse::<Di>().map(|di| di.0).map_err(|_| {
                            DriverError::ConfigurationError(format!(
                                "Invalid DI for DL/T 645 parameter: {v}"
                            ))
                        })
                    })
                    .transpose()?;
                let decimals = driver_config
                    .get("decimals")
                    .map(|value| serde_json::from_value::<u8>(value.clone()))
                    .transpose()
                    .map_err(|error| DriverError::ConfigurationError(error.to_string()))?;
                let function_code: Dl645FunctionCode = driver_config
                    .get("functionCode")
                    .ok_or(DriverError::ConfigurationError(
                        "Function code is required".into(),
                    ))?
                    .as_u64()
                    .and_then(|value| u8::try_from(value).ok())
                    .ok_or(DriverError::ConfigurationError(
                        "Function code must be a number".into(),
                    ))?
                    .try_into()?;
                Ok(Dl645Parameter {
                    name: input.name,
                    key: input.key,
                    data_type: input.data_type,
                    required: input.required,
                    default_value: input.default_value,
                    max_value: input.max_value,
                    min_value: input.min_value,
                    transform: input.transform,
                    function_code,
                    di,
                    decimals,
                    bcd_bytes: driver_config
                        .get("bcdBytes")
                        .map(|value| serde_json::from_value(value.clone()))
                        .transpose()
                        .map_err(|error| DriverError::ConfigurationError(error.to_string()))?,
                    bcd_signed: driver_config
                        .get("bcdSigned")
                        .map(|value| serde_json::from_value(value.clone()))
                        .transpose()
                        .map_err(|error| DriverError::ConfigurationError(error.to_string()))?
                        .unwrap_or(false),
                })
            })
            .collect::<DriverResult<Vec<Dl645Parameter>>>()?;

        Ok(Arc::new(Dl645Action {
            id: action.id,
            device_id: action.device_id,
            name: action.name,
            command: action.command,
            input_parameters: inputs
                .into_iter()
                .map(|parameter| {
                    Arc::new(parameter) as Arc<dyn ng_gateway_sdk::southward::RuntimeParameter>
                })
                .collect(),
        }))
    }
}
