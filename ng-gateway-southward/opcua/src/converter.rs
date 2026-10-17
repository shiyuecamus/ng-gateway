//! Model converter for the OPC UA driver.
//!
//! Converts DB models (`ChannelModel`, `DeviceModel`, `PointModel`, `ActionModel`) into typed
//! runtime objects used by the driver implementation.
//!
//! IMPORTANT:
//! - Conversions MUST be deterministic.
//! - Conversions MUST NOT perform any network or blocking I/O.

use super::types::{
    OpcUaAction, OpcUaChannel, OpcUaChannelConfig, OpcUaDevice, OpcUaParameter, OpcUaPoint,
};
use ng_gateway_sdk::{
    error::{DriverError, DriverResult},
    southward::{
        model::{ActionModel, ChannelModel, DeviceModel, PointModel},
        RuntimeAction, RuntimeChannel, RuntimeDevice, RuntimePoint,
    },
    supervision::converter::SouthwardModelConverter,
};
use std::sync::Arc;

/// Default model converter for the OPC UA driver.
#[derive(Debug, Clone, Default)]
pub struct OpcUaConverter;

impl SouthwardModelConverter for OpcUaConverter {
    fn convert_runtime_channel(
        &self,
        channel: ChannelModel,
    ) -> DriverResult<Arc<dyn RuntimeChannel>> {
        let config: OpcUaChannelConfig =
            serde_json::from_value(channel.driver_config).map_err(|error| {
                DriverError::ConfigurationError(format!(
                    "Failed to deserialize OpcUaChannelConfig: {error}",
                ))
            })?;
        config.validate()?;
        Ok(Arc::new(OpcUaChannel {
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
        Ok(Arc::new(OpcUaDevice {
            id: device.id,
            channel_id: device.channel_id,
            device_name: device.device_name,
            device_type: device.device_type,
            status: device.status,
        }))
    }

    fn convert_runtime_point(&self, point: PointModel) -> DriverResult<Arc<dyn RuntimePoint>> {
        let driver_config = point.driver_config;
        let node_id = driver_config
            .get("nodeId")
            .and_then(|v| v.as_str())
            .ok_or(DriverError::ConfigurationError(
                "nodeId is required for OPC UA point".to_string(),
            ))?
            .parse()?;

        Ok(Arc::new(OpcUaPoint {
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
            node_id,
        }))
    }

    fn convert_runtime_action(&self, action: ActionModel) -> DriverResult<Arc<dyn RuntimeAction>> {
        let inputs = action
            .inputs
            .into_iter()
            .map(|input| {
                let driver_config = input.driver_config;
                let node_id = driver_config
                    .get("nodeId")
                    .and_then(|v| v.as_str())
                    .ok_or(DriverError::ConfigurationError(
                        "nodeId is required for OPC UA input".to_string(),
                    ))?
                    .parse()?;
                Ok(OpcUaParameter {
                    name: input.name,
                    key: input.key,
                    data_type: input.data_type,
                    required: input.required,
                    default_value: input.default_value,
                    max_value: input.max_value,
                    min_value: input.min_value,
                    transform: input.transform,
                    node_id,
                })
            })
            .collect::<DriverResult<Vec<OpcUaParameter>>>()?;

        Ok(Arc::new(OpcUaAction {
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
