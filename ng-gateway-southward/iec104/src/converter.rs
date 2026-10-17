//! IEC104 model conversion implementation (low-frequency path).
//!
//! This module implements `SouthwardModelConverter` for IEC104, converting database/API
//! models into runtime trait objects used by the gateway core. This MUST be deterministic
//! and MUST NOT perform any network or blocking I/O.

use super::types::{
    Iec104Action, Iec104Channel, Iec104ChannelConfig, Iec104Device, Iec104Parameter, Iec104Point,
};
use ng_gateway_sdk::{
    error::{DriverError, DriverResult},
    southward::{
        model::{ActionModel, ChannelModel, DeviceModel, PointModel},
        RuntimeAction, RuntimeChannel, RuntimeDevice, RuntimePoint,
    },
    supervision::converter::SouthwardModelConverter,
};
use ng_proto_iec104::asdu::{Address, TypeId};
use std::sync::Arc;

/// IEC104 default model converter.
#[derive(Debug, Clone, Default)]
pub struct Iec104Converter;

impl SouthwardModelConverter for Iec104Converter {
    fn convert_runtime_channel(
        &self,
        channel: ChannelModel,
    ) -> DriverResult<Arc<dyn RuntimeChannel>> {
        let config: Iec104ChannelConfig =
            serde_json::from_value(channel.driver_config).map_err(|error| {
                DriverError::ConfigurationError(format!(
                    "Failed to deserialize Iec104ChannelConfig: {error}"
                ))
            })?;
        config.validate()?;
        Ok(Arc::new(Iec104Channel {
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
        let driver_config = device.driver_config.ok_or(DriverError::ConfigurationError(
            "Driver config is required for IEC104 device".to_string(),
        ))?;
        let ca = checked_ca(&driver_config)?;
        Ok(Arc::new(Iec104Device {
            id: device.id,
            channel_id: device.channel_id,
            device_name: device.device_name,
            device_type: device.device_type,
            status: device.status,
            ca,
        }))
    }

    fn convert_runtime_point(&self, point: PointModel) -> DriverResult<Arc<dyn RuntimePoint>> {
        let driver_config = point.driver_config;
        let ioa = checked_ioa(&driver_config)?;
        let type_id = checked_type_id(&driver_config)?;
        Ok(Arc::new(Iec104Point {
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
            ioa,
            type_id,
        }))
    }

    fn convert_runtime_action(&self, action: ActionModel) -> DriverResult<Arc<dyn RuntimeAction>> {
        let inputs = action
            .inputs
            .into_iter()
            .map(|input| {
                let driver_config = input.driver_config;
                let ioa = checked_ioa(&driver_config)?;
                let type_id = checked_type_id(&driver_config)?;
                Ok(Iec104Parameter {
                    name: input.name,
                    key: input.key,
                    data_type: input.data_type,
                    required: input.required,
                    default_value: input.default_value,
                    max_value: input.max_value,
                    min_value: input.min_value,
                    transform: input.transform,
                    ioa,
                    type_id,
                })
            })
            .collect::<DriverResult<Vec<Iec104Parameter>>>()?;
        Ok(Arc::new(Iec104Action {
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

/// Preserve the independently bounded common address without truncating input.
fn checked_ca(config: &serde_json::Value) -> DriverResult<u16> {
    config
        .get("ca")
        .and_then(serde_json::Value::as_u64)
        .and_then(|value| u16::try_from(value).ok())
        .ok_or_else(|| {
            DriverError::ConfigurationError(
                "IEC104 CA must be an unsigned integer in 0..65535".into(),
            )
        })
}

fn checked_ioa(config: &serde_json::Value) -> DriverResult<Address> {
    let value = config
        .get("ioa")
        .and_then(serde_json::Value::as_u64)
        .and_then(|value| u32::try_from(value).ok())
        .ok_or_else(|| {
            DriverError::ConfigurationError("IEC104 IOA must be an unsigned 24-bit integer".into())
        })?;
    Address::try_from(value).map_err(|error| DriverError::ConfigurationError(error.to_string()))
}

fn checked_type_id(config: &serde_json::Value) -> DriverResult<u8> {
    let value = config
        .get("typeId")
        .and_then(serde_json::Value::as_u64)
        .and_then(|value| u8::try_from(value).ok())
        .ok_or_else(|| {
            DriverError::ConfigurationError("IEC104 typeId must be an unsigned octet".into())
        })?;
    TypeId::try_from(value)
        .map(u8::from)
        .map_err(|error| DriverError::ConfigurationError(error.to_string()))
}

#[cfg(test)]
mod address_tests {
    use super::*;
    #[test]
    fn address_and_type_overflow_never_alias_a_valid_target() -> DriverResult<()> {
        for value in [0, 65_535, 65_536, 16_777_215] {
            assert_eq!(
                u32::from(checked_ioa(&serde_json::json!({"ioa":value}))?),
                value
            );
        }
        for value in [
            serde_json::json!(16_777_216),
            serde_json::json!(-1),
            serde_json::json!(1.5),
            serde_json::json!(u64::MAX),
        ] {
            assert!(matches!(
                checked_ioa(&serde_json::json!({"ioa":value})),
                Err(DriverError::ConfigurationError(_))
            ));
        }
        assert!(matches!(
            checked_ca(&serde_json::json!({"ca":65536})),
            Err(DriverError::ConfigurationError(_))
        ));
        for value in 52..=57 {
            assert!(matches!(
                checked_type_id(&serde_json::json!({"typeId":value})),
                Err(DriverError::ConfigurationError(_))
            ));
        }
        assert!(matches!(
            checked_type_id(&serde_json::json!({"typeId":256})),
            Err(DriverError::ConfigurationError(_))
        ));
        Ok(())
    }
}
