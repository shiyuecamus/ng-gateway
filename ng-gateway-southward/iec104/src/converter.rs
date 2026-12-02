//! IEC104 model conversion implementation (low-frequency path).
//!
//! This module implements `SouthwardModelConverter` for IEC104, converting database/API
//! models into runtime trait objects used by the gateway core. This MUST be deterministic
//! and MUST NOT perform any network or blocking I/O.

use super::types::{
    ControlMode, Iec104Action, Iec104Channel, Iec104ChannelConfig, Iec104Device, Iec104Parameter,
    Iec104Point,
};
use ng_gateway_sdk::{
    error::{DriverError, DriverResult},
    southward::{
        model::{ActionModel, ChannelModel, DeviceModel, PointModel},
        types::AccessMode,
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
        let writable_command =
            matches!(point.access_mode, AccessMode::Write | AccessMode::ReadWrite)
                && Iec104Parameter::COMMAND_TYPES.contains(&type_id);
        if !Iec104Point::MONITORING_TYPES.contains(&type_id) && !writable_command {
            return Err(DriverError::ConfigurationError(format!(
                "IEC104 point typeId {} has no monitoring projection or permitted write entry",
                u8::from(type_id)
            )));
        }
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
            type_id: u8::from(type_id),
            control_mode: driver_config
                .get("controlMode")
                .map(ControlMode::try_from)
                .transpose()?
                .unwrap_or_default(),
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
                if !Iec104Parameter::COMMAND_TYPES.contains(&type_id) {
                    return Err(DriverError::ConfigurationError(format!(
                        "IEC104 Action input typeId {} is not a supported process command",
                        u8::from(type_id)
                    )));
                }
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
                    type_id: u8::from(type_id),
                    control_mode: driver_config
                        .get("controlMode")
                        .map(ControlMode::try_from)
                        .transpose()?
                        .unwrap_or_default(),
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
        .filter(|value| *value != 0)
        .ok_or_else(|| {
            DriverError::ConfigurationError(
                "IEC104 configured CA must be an unsigned integer in 1..65535".into(),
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

fn checked_type_id(config: &serde_json::Value) -> DriverResult<TypeId> {
    let value = config
        .get("typeId")
        .and_then(serde_json::Value::as_u64)
        .and_then(|value| u8::try_from(value).ok())
        .ok_or_else(|| {
            DriverError::ConfigurationError("IEC104 typeId must be an unsigned octet".into())
        })?;
    TypeId::try_from(value).map_err(|error| DriverError::ConfigurationError(error.to_string()))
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

    /// Configuration station identity is nonzero, without narrowing native wire CA facts.
    #[test]
    fn configured_device_ca_admission_keeps_the_documented_full_nonzero_domain(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let cases = [
            (serde_json::json!(0), None),
            (serde_json::json!(1), Some(1)),
            (serde_json::json!(65_534), Some(65_534)),
            (serde_json::json!(65_535), Some(65_535)),
            (serde_json::json!(65_536), None),
            (serde_json::json!(-1), None),
            (serde_json::json!(1.0), None),
            (serde_json::json!(1.5), None),
            (serde_json::json!("1"), None),
            (serde_json::json!(true), None),
            (serde_json::Value::Null, None),
        ];
        for (value, expected) in cases {
            let model = DeviceModel {
                id: 1,
                channel_id: 2,
                device_name: "configured-source".into(),
                device_type: "test".into(),
                status: ng_gateway_sdk::southward::types::Status::Enabled,
                driver_config: Some(serde_json::json!({"ca":value})),
            };
            match Iec104Converter.convert_runtime_device(model) {
                Ok(device) => {
                    let device = device
                        .downcast_ref::<Iec104Device>()
                        .ok_or("converted device type changed")?;
                    assert_eq!(Some(device.ca), expected);
                }
                Err(DriverError::ConfigurationError(_)) => assert_eq!(expected, None),
                Err(error) => return Err(error.into()),
            }
        }
        assert!(checked_ca(&serde_json::json!({})).is_err());
        Ok(())
    }
}

#[cfg(test)]
mod runtime_type_admission_tests {
    use super::*;
    use ng_gateway_models::value::data_type::DataType;
    use ng_gateway_sdk::{
        southward::{model::Parameter, types::DataPointType},
        transform::Transform,
        ui_schema::{Node, UiDataType},
    };
    use std::{collections::BTreeSet, error::Error};

    /// Exercise the real converter over the complete octet domain and every access mode.
    #[test]
    fn point_type_admission_preserves_monitoring_and_explicit_writable_commands(
    ) -> Result<(), Box<dyn Error>> {
        let monitoring: BTreeSet<u8> = (1..=16).chain([21]).chain(30..=37).collect();
        let commands: BTreeSet<u8> = (45..=51).chain(58..=64).collect();
        let converter = Iec104Converter;
        for access_mode in [AccessMode::Read, AccessMode::Write, AccessMode::ReadWrite] {
            let mut accepted = 0;
            for type_id in 0..=u8::MAX {
                let model = PointModel {
                    id: 1,
                    device_id: 2,
                    name: "admission".into(),
                    key: "admission".into(),
                    r#type: DataPointType::Telemetry,
                    data_type: DataType::Float64,
                    access_mode,
                    unit: None,
                    min_value: None,
                    max_value: None,
                    transform: Transform::default(),
                    driver_config: serde_json::json!({"ioa":65543,"typeId":type_id}),
                };
                let permitted = monitoring.contains(&type_id)
                    || (access_mode != AccessMode::Read && commands.contains(&type_id));
                match converter.convert_runtime_point(model) {
                    Ok(point) => {
                        assert!(permitted, "unsupported {type_id} with {access_mode:?}");
                        let point = point
                            .downcast_ref::<Iec104Point>()
                            .ok_or("converted point type changed")?;
                        assert_eq!(point.type_id, type_id);
                        assert_eq!(point.ioa, Address::from([7, 0, 1]));
                        accepted += 1;
                    }
                    Err(DriverError::ConfigurationError(_)) => assert!(
                        !permitted,
                        "supported {type_id} with {access_mode:?} rejected"
                    ),
                    Err(error) => return Err(error.into()),
                }
            }
            assert_eq!(
                accepted,
                if access_mode == AccessMode::Read {
                    25
                } else {
                    39
                }
            );
        }
        Ok(())
    }

    /// An assigned native layout never becomes an Action service by appearing in JSON.
    #[test]
    fn action_inputs_admit_only_the_fourteen_process_command_identities(
    ) -> Result<(), Box<dyn Error>> {
        let commands: BTreeSet<u8> = (45..=51).chain(58..=64).collect();
        let converter = Iec104Converter;
        let mut accepted = 0;
        for type_id in 0..=u8::MAX {
            let model = ActionModel {
                id: 1,
                device_id: 2,
                name: "admission".into(),
                command: "process".into(),
                inputs: vec![Parameter {
                    name: "value".into(),
                    key: "value".into(),
                    data_type: DataType::Float64,
                    required: true,
                    default_value: None,
                    min_value: None,
                    max_value: None,
                    transform: Transform::default(),
                    driver_config: serde_json::json!({"ioa":65543,"typeId":type_id}),
                }],
            };
            match converter.convert_runtime_action(model) {
                Ok(action) => {
                    assert!(
                        commands.contains(&type_id),
                        "native-only {type_id} accepted"
                    );
                    let parameter = action.input_parameters()[0]
                        .downcast_ref::<Iec104Parameter>()
                        .ok_or("converted parameter type changed")?;
                    assert_eq!(parameter.type_id, type_id);
                    assert_eq!(parameter.ioa, Address::from([7, 0, 1]));
                    accepted += 1;
                }
                Err(DriverError::ConfigurationError(_)) => {
                    assert!(!commands.contains(&type_id), "process {type_id} rejected")
                }
                Err(error) => return Err(error.into()),
            }
        }
        assert_eq!(accepted, 14);
        Ok(())
    }

    /// Metadata and semantic admission must describe the same finite monitoring/command sets.
    #[test]
    fn metadata_selectors_match_the_actual_runtime_domains() -> Result<(), Box<dyn Error>> {
        fn identities(nodes: &[Node]) -> Result<BTreeSet<u8>, Box<dyn Error>> {
            let field = nodes
                .iter()
                .find_map(|node| match node {
                    Node::Field(field) if field.path == "typeId" => Some(field),
                    _ => None,
                })
                .ok_or("TypeID metadata absent")?;
            let UiDataType::Enum { items } = &field.data_type else {
                return Err("TypeID metadata is not an enum".into());
            };
            items
                .iter()
                .map(|item| {
                    let value = item.key.as_u64().ok_or("TypeID key is not numeric")?;
                    u8::try_from(value).map_err(Into::into)
                })
                .collect()
        }
        let schemas = crate::metadata::build_metadata();
        assert_eq!(
            identities(&schemas.point)?,
            Iec104Point::MONITORING_TYPES
                .into_iter()
                .map(u8::from)
                .collect()
        );
        assert_eq!(
            identities(&schemas.action)?,
            Iec104Parameter::COMMAND_TYPES
                .into_iter()
                .map(u8::from)
                .collect()
        );
        Ok(())
    }
}
