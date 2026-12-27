//! IEC104 model conversion implementation (low-frequency path).
//!
//! This module implements `SouthwardModelConverter` for IEC104, converting database/API
//! models into runtime trait objects used by the gateway core. This MUST be deterministic
//! and MUST NOT perform any network or blocking I/O.

use super::types::{
    CommandTarget, Iec104Action, Iec104Channel, Iec104ChannelConfig, Iec104Device, Iec104Parameter,
    Iec104Point, Monitoring,
};
use ng_gateway_models::commissioning::binding::{ControlMode, Information, StationPoint};
use ng_gateway_sdk::{
    error::{DriverError, DriverResult},
    southward::{
        model::{ActionModel, ChannelModel, DeviceModel, PointModel},
        types::AccessMode,
        RuntimeAction, RuntimeChannel, RuntimeDevice, RuntimeParameter, RuntimePoint,
    },
    supervision::converter::SouthwardModelConverter,
};
use ng_proto_iec104::asdu::{Address, TypeId};
use serde_json::Value;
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
        let signal = StationPoint::try_from(&point.driver_config)
            .map_err(|error| DriverError::ConfigurationError(error.to_string()))?;
        let (read, command) =
            match (point.access_mode, signal) {
                (
                    AccessMode::Read,
                    StationPoint::Monitor {
                        read,
                        command: None,
                    },
                ) => (Some(read), None),
                (
                    AccessMode::ReadWrite,
                    StationPoint::Monitor {
                        read,
                        command: Some(write),
                    },
                ) => (Some(read), Some(write)),
                (AccessMode::Write, StationPoint::Write(write)) => (None, Some(write)),
                _ => return Err(DriverError::ConfigurationError(
                    "IEC104 access requires matching monitoring and explicit command coordinates"
                        .into(),
                )),
            };
        let read = if let Some(address) = read {
            let (ioa, kind) = coordinate(address)?;
            if !Iec104Point::MONITORING_TYPES.contains(&kind) {
                return Err(DriverError::ConfigurationError(
                    "a readable point requires a monitoring TypeID".into(),
                ));
            }
            if command.is_some()
                && matches!(
                    kind,
                    TypeId::M_IT_NA_1 | TypeId::M_IT_TA_1 | TypeId::M_IT_TB_1
                )
            {
                return Err(DriverError::ConfigurationError(
                    "integrated totals cannot be set as process commands".into(),
                ));
            }
            Some(Monitoring {
                ioa,
                type_id: u8::from(kind),
            })
        } else {
            None
        };
        let write = if let Some(target) = command {
            let (address, control_mode) = target.parts();
            let (ioa, kind) = coordinate(address)?;
            if !Iec104Parameter::COMMAND_TYPES.contains(&kind)
                || matches!(kind, TypeId::C_BO_NA_1 | TypeId::C_BO_TA_1)
                    && control_mode == ControlMode::SelectBeforeOperate
            {
                return Err(DriverError::ConfigurationError(
                    "unsupported process command or selection mode".into(),
                ));
            }
            Some(CommandTarget {
                ioa,
                type_id: u8::from(kind),
                control_mode,
            })
        } else {
            None
        };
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
            read,
            write,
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
                        .transpose()
                        .map_err(|e| DriverError::ConfigurationError(e.to_string()))?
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
                .map(|parameter| Arc::new(parameter) as Arc<dyn RuntimeParameter>)
                .collect(),
        }))
    }
}

fn coordinate(address: Information) -> DriverResult<(Address, TypeId)> {
    let (ioa, kind) = address.parts();
    let ioa = Address::try_from(ioa).map_err(|e| DriverError::ConfigurationError(e.to_string()))?;
    let kind =
        TypeId::try_from(kind).map_err(|e| DriverError::ConfigurationError(e.to_string()))?;
    Ok((ioa, kind))
}

/// Preserve the independently bounded common address without truncating input.
fn checked_ca(config: &Value) -> DriverResult<u16> {
    config
        .get("ca")
        .and_then(Value::as_u64)
        .and_then(|value| u16::try_from(value).ok())
        .filter(|value| *value != 0)
        .ok_or_else(|| {
            DriverError::ConfigurationError(
                "IEC104 configured CA must be an unsigned integer in 1..65535".into(),
            )
        })
}

fn checked_ioa(config: &Value) -> DriverResult<Address> {
    let value = config
        .get("ioa")
        .and_then(Value::as_u64)
        .and_then(|value| u32::try_from(value).ok())
        .ok_or_else(|| {
            DriverError::ConfigurationError("IEC104 IOA must be an unsigned 24-bit integer".into())
        })?;
    Address::try_from(value).map_err(|error| DriverError::ConfigurationError(error.to_string()))
}

fn checked_type_id(config: &Value) -> DriverResult<TypeId> {
    let value = config
        .get("typeId")
        .and_then(Value::as_u64)
        .and_then(|value| u8::try_from(value).ok())
        .ok_or_else(|| {
            DriverError::ConfigurationError("IEC104 typeId must be an unsigned octet".into())
        })?;
    TypeId::try_from(value).map_err(|error| DriverError::ConfigurationError(error.to_string()))
}

#[cfg(test)]
mod address_tests {
    use super::*;
    use ng_gateway_sdk::southward::types::Status;
    use serde_json::Value;
    use std::error::Error as StdError;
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
    ) -> Result<(), Box<dyn StdError>> {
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
            (Value::Null, None),
        ];
        for (value, expected) in cases {
            let model = DeviceModel {
                id: 1,
                channel_id: 2,
                device_name: "configured-source".into(),
                device_type: "test".into(),
                status: Status::Enabled,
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
    use crate::metadata;
    use ng_gateway_models::value::data_type::DataType;
    use ng_gateway_sdk::{
        southward::{model::Parameter, types::DataPointType},
        transform::Transform,
        ui_schema::{Node, UiDataType},
    };
    use std::{collections::BTreeSet, error::Error};

    /// Check both independent octet domains. No monitoring TypeID or IOA supplies a command.
    #[test]
    fn point_type_admission_preserves_monitoring_and_explicit_writable_commands(
    ) -> Result<(), Box<dyn Error>> {
        let monitoring: BTreeSet<u8> = (1..=16).chain([21]).chain(30..=37).collect();
        let commands: BTreeSet<u8> = (45..=51).chain(58..=64).collect();
        let converter = Iec104Converter;
        for access_mode in [AccessMode::Read, AccessMode::Write, AccessMode::ReadWrite] {
            let mut accepted = BTreeSet::new();
            for type_id in 0..=u8::MAX {
                let control = serde_json::json!({"ioa":131081,"typeId":if access_mode==AccessMode::Write{type_id}else{48},"controlMode":"direct"});
                let driver_config = match access_mode {
                    AccessMode::Read => serde_json::json!({"ioa":65543,"typeId":type_id}),
                    AccessMode::ReadWrite => {
                        serde_json::json!({"ioa":65543,"typeId":type_id,"write":control})
                    }
                    AccessMode::Write => serde_json::json!({"write":control}),
                };
                let point = PointModel {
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
                    driver_config,
                };
                if access_mode != AccessMode::Read {
                    let mut implicit = point.clone();
                    implicit.driver_config = serde_json::json!({"ioa":65543,"typeId":type_id});
                    assert!(matches!(
                        converter.convert_runtime_point(implicit),
                        Err(DriverError::ConfigurationError(_))
                    ));
                }
                match converter.convert_runtime_point(point) {
                    Ok(projected) => {
                        let item = projected
                            .downcast_ref::<Iec104Point>()
                            .ok_or("invalid point projection")?;
                        assert_eq!(item.read.is_some(), access_mode != AccessMode::Write);
                        assert_eq!(item.write.is_some(), access_mode != AccessMode::Read);
                        if let Some(read) = item.read {
                            assert_eq!(read.type_id, type_id);
                            assert_eq!(read.ioa, Address::from([7, 0, 1]));
                        }
                        if let Some(write) = item.write {
                            assert_eq!(
                                write.type_id,
                                if access_mode == AccessMode::Write {
                                    type_id
                                } else {
                                    48
                                }
                            );
                            assert_eq!(write.ioa, Address::from([9, 0, 2]));
                        }
                        accepted.insert(type_id);
                    }
                    Err(DriverError::ConfigurationError(_)) => {}
                    Err(error) => return Err(error.into()),
                }
            }
            let expected = match access_mode {
                AccessMode::Read => monitoring.clone(),
                AccessMode::Write => commands.clone(),
                AccessMode::ReadWrite => monitoring
                    .difference(&BTreeSet::from([15, 16, 37]))
                    .copied()
                    .collect(),
            };
            assert_eq!(accepted, expected);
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
                target: ng_gateway_models::control::method::ActionTarget::Parameters,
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
        let schemas = metadata::build_metadata();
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
