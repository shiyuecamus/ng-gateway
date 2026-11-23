//! Model converter for the Modbus driver.
//!
//! Converts DB models (`ChannelModel`, `DeviceModel`, `PointModel`, `ActionModel`) into typed
//! runtime objects used by the driver implementation.
//!
//! IMPORTANT:
//! - Conversions MUST be deterministic.
//! - Conversions MUST NOT perform any network or blocking I/O.

use super::types::{
    ModbusAction, ModbusChannel, ModbusDevice, ModbusFunctionCode, ModbusParameter, ModbusPoint,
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

/// Default model converter for the Modbus driver.
#[derive(Debug, Clone, Default)]
pub struct ModbusConverter;

/// Exact address-space configuration; invalid JSON numbers never default to another quantity.
#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct MemoryConfig {
    function_code: ModbusFunctionCode,
    address: u16,
    quantity: u16,
}

impl TryFrom<serde_json::Value> for MemoryConfig {
    type Error = DriverError;
    fn try_from(value: serde_json::Value) -> DriverResult<Self> {
        serde_json::from_value(value)
            .map_err(|error| DriverError::ConfigurationError(error.to_string()))
    }
}

impl SouthwardModelConverter for ModbusConverter {
    fn convert_runtime_channel(
        &self,
        channel: ChannelModel,
    ) -> DriverResult<Arc<dyn RuntimeChannel>> {
        let config: crate::types::ModbusChannelConfig =
            serde_json::from_value(channel.driver_config)
                .map_err(|error| DriverError::ConfigurationError(error.to_string()))?;
        config.validate()?;
        Ok(Arc::new(ModbusChannel {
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
            "Driver config is required for Modbus device".to_string(),
        ))?;
        let slave_id = driver_config
            .get("slaveId")
            .and_then(|v| v.as_u64())
            .and_then(|v| u8::try_from(v).ok())
            .ok_or(DriverError::ConfigurationError(
                "Slave ID is required for Modbus device".to_string(),
            ))?;

        if slave_id == 0 {
            return Err(DriverError::ConfigurationError(
                "Modbus device requires a nonbroadcast unit".into(),
            ));
        }
        Ok(Arc::new(ModbusDevice {
            id: device.id,
            channel_id: device.channel_id,
            device_name: device.device_name,
            device_type: device.device_type,
            status: device.status,
            slave_id,
        }))
    }

    fn convert_runtime_point(&self, point: PointModel) -> DriverResult<Arc<dyn RuntimePoint>> {
        let MemoryConfig {
            function_code,
            address,
            quantity,
        } = MemoryConfig::try_from(point.driver_config)?;
        let point = ModbusPoint {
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
            function_code,
            address,
            quantity,
        };
        point.validate()?;
        Ok(Arc::new(point))
    }

    fn convert_runtime_action(&self, action: ActionModel) -> DriverResult<Arc<dyn RuntimeAction>> {
        let input_parameters = action
            .inputs
            .into_iter()
            .map(|p| {
                let MemoryConfig {
                    function_code,
                    address,
                    quantity,
                } = MemoryConfig::try_from(p.driver_config)?;
                let parameter = ModbusParameter {
                    name: p.name,
                    key: p.key,
                    data_type: p.data_type,
                    required: p.required,
                    default_value: p.default_value,
                    max_value: p.max_value,
                    min_value: p.min_value,
                    transform: p.transform,
                    function_code,
                    address,
                    quantity,
                };
                parameter.validate()?;
                Ok(parameter)
            })
            .collect::<DriverResult<Vec<_>>>()?;

        Ok(Arc::new(ModbusAction {
            id: action.id,
            device_id: action.device_id,
            name: action.name,
            command: action.command,
            input_parameters: input_parameters
                .into_iter()
                .map(|parameter| {
                    Arc::new(parameter) as Arc<dyn ng_gateway_sdk::southward::RuntimeParameter>
                })
                .collect(),
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn malformed_native_configuration_cannot_panic_truncate_or_repair_quantity() {
        for invalid in [
            serde_json::json!(-1),
            serde_json::json!(1.5),
            serde_json::json!(259),
            serde_json::json!("3"),
            serde_json::json!(null),
        ] {
            assert!(MemoryConfig::try_from(
                serde_json::json!({"functionCode":invalid,"address":1,"quantity":1})
            )
            .is_err());
        }
        for invalid in [
            serde_json::json!(-1),
            serde_json::json!(1.5),
            serde_json::json!(65536),
            serde_json::json!("1"),
            serde_json::json!(null),
        ] {
            assert!(MemoryConfig::try_from(
                serde_json::json!({"functionCode":3,"address":1,"quantity":invalid})
            )
            .is_err());
        }
        assert!(MemoryConfig::try_from(serde_json::json!({"functionCode":3,"address":1})).is_err());
        assert!(MemoryConfig::try_from(
            serde_json::json!({"functionCode":3,"address":1,"quantity":1,"retiredAlias":1})
        )
        .is_err());
        // Deserialization preserves the declared zero. Semantic admission must reject it,
        // so it can never silently become a quantity of one.
        let zero =
            MemoryConfig::try_from(serde_json::json!({"functionCode":3,"address":1,"quantity":0}))
                .expect("zero is representable JSON");
        assert_eq!(zero.quantity, 0);
    }

    #[test]
    fn original_serial_character_and_retired_configuration_are_admitted_explicitly(
    ) -> DriverResult<()> {
        for (parity, stop, valid) in [
            (0, 1, false),
            (0, 2, true),
            (1, 1, true),
            (2, 1, true),
            (2, 2, false),
        ] {
            let config: crate::types::ModbusChannelConfig = serde_json::from_value(serde_json::json!({
                "connection":{"kind":"rtu","port":"/test","baudRate":9600,"dataBits":8,"stopBits":stop,"parity":parity},
                "byteOrder":0,"wordOrder":0,
            })).map_err(|error| DriverError::ConfigurationError(error.to_string()))?;
            assert_eq!(config.validate().is_ok(), valid);
        }
        for retired in ["tcpPoolSize", "maxTimeouts"] {
            let mut config = serde_json::json!({"connection":{"kind":"tcp","host":"localhost","port":502},"byteOrder":0,"wordOrder":0});
            config[retired] = serde_json::json!(1);
            assert!(serde_json::from_value::<crate::types::ModbusChannelConfig>(config).is_err());
        }
        Ok(())
    }

    #[test]
    fn rtu_port_identity_is_rejected_before_runtime_channel_construction() -> DriverResult<()> {
        for (port, valid) in [
            ("", false),
            ("\0", false),
            ("/dev/tty\0suffix", false),
            ("/dev/pts/7", true),
            ("COM12", true),
            ("/dev/serial/by-id/owned port", true),
        ] {
            let model = ChannelModel {
                id: 1,
                name: "native RTU port admission".into(),
                driver_id: 1,
                collection_type: ng_gateway_sdk::southward::types::CollectionType::Report,
                report_type: ng_gateway_sdk::southward::types::ReportType::Change,
                period: None,
                status: ng_gateway_sdk::southward::types::Status::Enabled,
                connection_policy: Default::default(),
                driver_config: serde_json::json!({
                    "connection":{"kind":"rtu","port":port,"baudRate":9600,"dataBits":8,"stopBits":2,"parity":0},
                    "byteOrder":0,"wordOrder":0,
                }),
            };
            let result = ModbusConverter.convert_runtime_channel(model);
            if valid {
                let runtime = result?;
                let channel = runtime.downcast_arc::<ModbusChannel>().map_err(|_| {
                    DriverError::ConfigurationError("wrong test channel type".into())
                })?;
                assert!(
                    matches!(&channel.config.connection, crate::types::ModbusConnection::Rtu { port: actual, .. } if actual == port)
                );
            } else {
                assert!(
                    matches!(result, Err(DriverError::ConfigurationError(message)) if message.contains("RTU port"))
                );
            }
        }
        Ok(())
    }
}
