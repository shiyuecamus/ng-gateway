//! Model converter for the MC driver.
//!
//! This module converts DB models (`ChannelModel`, `DeviceModel`, `PointModel`, `ActionModel`)
//! into typed runtime objects used by the driver implementation.
//!
//! IMPORTANT:
//! - Conversions MUST be deterministic.
//! - Conversions MUST NOT perform any network or blocking I/O.

use super::types::{McAction, McChannel, McChannelConfig, McDevice, McParameter, McPoint};
use crate::value_codec::McCodec;
use ng_gateway_models::value::data_type::DataType;
use ng_gateway_sdk::{
    error::{DriverError, DriverResult},
    southward::{
        model::{ActionModel, ChannelModel, DeviceModel, PointModel},
        RuntimeAction, RuntimeChannel, RuntimeDevice, RuntimeParameter, RuntimePoint,
    },
    supervision::converter::SouthwardModelConverter,
};
use ng_proto_mc::device::Address;
use serde_json::Value;
use std::{num::NonZeroU16, sync::Arc};

/// Default model converter for the MC driver.
#[derive(Debug, Clone, Default)]
pub struct McConverter;

#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct FieldSpec {
    address: String,
    string_len_bytes: Option<NonZeroU16>,
}

impl FieldSpec {
    /// Resolve the actual address and width once, before a model can be installed.
    fn bind(config: Value, ty: DataType) -> DriverResult<(Address, Option<u16>)> {
        let field: Self = serde_json::from_value(config)
            .map_err(|e| DriverError::ConfigurationError(format!("invalid MC field: {e}")))?;
        let address = field
            .address
            .parse::<Address>()
            .map_err(|e| DriverError::ConfigurationError(e.to_string()))?;
        let width = field.string_len_bytes.map(NonZeroU16::get);
        if (ty == DataType::String) != width.is_some() {
            return Err(DriverError::ConfigurationError(
                "MC stringLenBytes belongs only to String and must be positive".into(),
            ));
        }
        McCodec::value_bytes(address, ty, width)?;
        Ok((address, width))
    }
}

impl SouthwardModelConverter for McConverter {
    fn convert_runtime_channel(
        &self,
        channel: ChannelModel,
    ) -> DriverResult<Arc<dyn RuntimeChannel>> {
        let config: McChannelConfig =
            serde_json::from_value(channel.driver_config).map_err(|e| {
                DriverError::ConfigurationError(format!(
                    "Failed to deserialize McChannelConfig: {e}"
                ))
            })?;

        config.limits()?;

        Ok(Arc::new(McChannel {
            id: channel.id,
            name: channel.name,
            driver_id: channel.driver_id,
            collection_type: channel.collection_type,
            report_type: channel.report_type,
            period: channel.period,
            status: channel.status,
            connection_policy: channel.connection_policy,
            config,
        }))
    }

    fn convert_runtime_device(&self, device: DeviceModel) -> DriverResult<Arc<dyn RuntimeDevice>> {
        Ok(Arc::new(McDevice {
            id: device.id,
            channel_id: device.channel_id,
            device_name: device.device_name,
            device_type: device.device_type,
            status: device.status,
        }))
    }

    fn convert_runtime_point(&self, point: PointModel) -> DriverResult<Arc<dyn RuntimePoint>> {
        let (address, string_len_bytes) = FieldSpec::bind(point.driver_config, point.data_type)?;
        Ok(Arc::new(McPoint {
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
            address,
            string_len_bytes,
        }))
    }

    fn convert_runtime_action(&self, action: ActionModel) -> DriverResult<Arc<dyn RuntimeAction>> {
        let inputs = action
            .inputs
            .into_iter()
            .map(|input| {
                let (address, string_len_bytes) =
                    FieldSpec::bind(input.driver_config, input.data_type)?;
                Ok(McParameter {
                    name: input.name,
                    key: input.key,
                    data_type: input.data_type,
                    required: input.required,
                    default_value: input.default_value,
                    max_value: input.max_value,
                    min_value: input.min_value,
                    transform: input.transform,
                    address,
                    string_len_bytes,
                })
            })
            .collect::<DriverResult<Vec<McParameter>>>()?;

        Ok(Arc::new(McAction {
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
