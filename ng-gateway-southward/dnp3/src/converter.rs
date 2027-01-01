//! Model converter for the DNP3 driver.
//!
//! Converts DB models (`ChannelModel`, `DeviceModel`, `PointModel`, `ActionModel`) into typed
//! runtime objects used by the driver implementation.
//!
//! IMPORTANT:
//! - Conversions MUST be deterministic.
//! - Conversions MUST NOT perform any network or blocking I/O.

use super::types::{
    Command, CrobTiming, Dnp3Action, Dnp3Channel, Dnp3CommandType, Dnp3ControlMode, Dnp3Device,
    Dnp3Parameter, Dnp3Point, Dnp3PointGroup, Output, OutputCommand,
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
    ui_schema::OutputSelection,
};
use serde::{Deserialize, Deserializer};
use std::{num::NonZeroU8, sync::Arc};

/// Missing fields and explicitly supplied null have different semantics.
fn supplied<'de, D: Deserializer<'de>, T: Deserialize<'de>>(
    value: D,
) -> Result<Option<T>, D::Error> {
    T::deserialize(value).map(Some)
}

/// Point status groups and command groups share the same optional control fields.
#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct ObjectConfig<Group> {
    group: Group,
    index: u16,
    #[serde(default, deserialize_with = "supplied")]
    control_mode: Option<Dnp3ControlMode>,
    #[serde(default, deserialize_with = "supplied")]
    crob_count: Option<NonZeroU8>,
    #[serde(default, deserialize_with = "supplied")]
    crob_on_time_ms: Option<u32>,
    #[serde(default, deserialize_with = "supplied")]
    crob_off_time_ms: Option<u32>,
}

impl<Group> ObjectConfig<Group> {
    fn has_timing(&self) -> bool {
        self.crob_count.is_some()
            || self.crob_on_time_ms.is_some()
            || self.crob_off_time_ms.is_some()
    }
    fn observation(&self) -> DriverResult<()> {
        if self.control_mode.is_some() || self.has_timing() {
            return Err(DriverError::ConfigurationError(
                "DNP3 control fields require an output command".into(),
            ));
        }
        Ok(())
    }
    fn output(&self, relay: bool, ty: DataType) -> DriverResult<OutputCommand> {
        let mode = self.control_mode.ok_or_else(|| {
            DriverError::ConfigurationError(
                "DNP3 output command requires an explicit controlMode".into(),
            )
        })?;
        let output = if relay {
            if !Dnp3PointGroup::BinaryOutput
                .representations(AccessMode::Write)
                .contains(&ty)
            {
                return Err(DriverError::ConfigurationError(
                    "DNP3 CROB command requires UInt8 control-code input".into(),
                ));
            }
            let defaults = CrobTiming::default();
            Output::Relay(CrobTiming {
                count: self.crob_count.unwrap_or(defaults.count),
                on_time_ms: self.crob_on_time_ms.unwrap_or(defaults.on_time_ms),
                off_time_ms: self.crob_off_time_ms.unwrap_or(defaults.off_time_ms),
            })
        } else {
            if self.has_timing()
                || !Dnp3PointGroup::AnalogOutput
                    .representations(AccessMode::Write)
                    .contains(&ty)
            {
                return Err(DriverError::ConfigurationError("DNP3 analog output requires native Int16, Int32, Float32 or Float64 and no CROB fields".into()));
            }
            Output::Analog
        };
        Ok(OutputCommand { mode, output })
    }
}

impl ObjectConfig<Dnp3PointGroup> {
    fn point(&self, access: AccessMode, ty: DataType) -> DriverResult<Option<OutputCommand>> {
        if !self.group.representations(access).contains(&ty) {
            return Err(DriverError::ConfigurationError(format!(
                "DNP3 {:?} does not support {access:?} as {ty:?}",
                self.group
            )));
        }
        if access == AccessMode::Read {
            self.observation()?;
            return Ok(None);
        }
        self.output(self.group == Dnp3PointGroup::BinaryOutput, ty)
            .map(Some)
    }
}

impl ObjectConfig<Dnp3CommandType> {
    fn command(&self, ty: DataType) -> DriverResult<Command> {
        match self.group {
            Dnp3CommandType::CROB => self.output(true, ty).map(Command::Output),
            Dnp3CommandType::AnalogOutputCommand => self.output(false, ty).map(Command::Output),
            Dnp3CommandType::WarmRestart | Dnp3CommandType::ColdRestart => {
                self.observation()?;
                if !self.group.representations().contains(&ty) || self.index != 0 {
                    return Err(DriverError::ConfigurationError(
                        "DNP3 restart requires Boolean confirmation and the station index 0".into(),
                    ));
                }
                Ok(if self.group == Dnp3CommandType::WarmRestart {
                    Command::WarmRestart
                } else {
                    Command::ColdRestart
                })
            }
        }
    }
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
        let config: ObjectConfig<Dnp3PointGroup> = serde_json::from_value(point.driver_config)
            .map_err(|error| DriverError::ConfigurationError(format!("DNP3 point: {error}")))?;
        let command = config.point(point.access_mode, point.data_type)?;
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
            group: config.group,
            index: config.index,
            command,
        }))
    }

    fn convert_runtime_action(&self, action: ActionModel) -> DriverResult<Arc<dyn RuntimeAction>> {
        let inputs = action
            .inputs
            .into_iter()
            .map(|input| {
                let config: ObjectConfig<Dnp3CommandType> =
                    serde_json::from_value(input.driver_config).map_err(|error| {
                        DriverError::ConfigurationError(format!("DNP3 parameter: {error}"))
                    })?;
                let command = config.command(input.data_type)?;
                Ok(Dnp3Parameter {
                    name: input.name,
                    key: input.key,
                    data_type: input.data_type,
                    required: input.required,
                    default_value: input.default_value,
                    max_value: input.max_value,
                    min_value: input.min_value,
                    transform: input.transform,
                    index: config.index,
                    command,
                })
            })
            .collect::<DriverResult<Vec<Dnp3Parameter>>>()?;

        let mut selected = OutputSelection::default();
        for item in &inputs {
            match item.command {
                Command::Output(output) => {
                    let family = match output.output {
                        Output::Relay(_) => Dnp3CommandType::CROB,
                        Output::Analog => Dnp3CommandType::AnalogOutputCommand,
                    };
                    if !selected.output(family as u8, item.index, output.mode) {
                        return Err(DriverError::ConfigurationError(
                            "DNP3 mixed procedures or duplicate output address".into(),
                        ));
                    }
                }
                _ if !selected.confirmation(
                    item.index,
                    item.required,
                    item.default_value.is_some(),
                ) =>
                {
                    return Err(DriverError::ConfigurationError(
                        "a restart requires one explicit confirmation".into(),
                    ))
                }
                _ => {}
            }
        }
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
    use ng_gateway_models::{control::method::ActionTarget, sample::FeedbackBasis};
    use ng_gateway_sdk::{
        southward::{model::Parameter, types::DataPointType},
        transform::Transform,
    };
    use serde_json::{json, Value};
    use std::error::Error as StdError;

    fn action(data_type: DataType, driver_config: Value) -> ActionModel {
        ActionModel {
            target: ActionTarget::Parameters,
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
    #[test]
    fn relay_status_and_action_use_the_same_checked_wire_fields() -> Result<(), Box<dyn StdError>> {
        let converter = Dnp3Converter;
        let point = |access_mode, data_type, driver_config| PointModel {
            id: 1,
            device_id: 1,
            name: "Relay".into(),
            key: "relay".into(),
            r#type: DataPointType::Telemetry,
            data_type,
            access_mode,
            unit: None,
            min_value: None,
            max_value: None,
            transform: Transform::default(),
            driver_config,
        };
        for (group, kind, basis) in [
            (110, DataType::String, None),
            (110, DataType::Binary, None),
            (1, DataType::Boolean, Some(FeedbackBasis::SourceGood)),
            (3, DataType::UInt8, Some(FeedbackBasis::SourceGood)),
            (20, DataType::UInt32, Some(FeedbackBasis::SourceGood)),
            (21, DataType::UInt32, Some(FeedbackBasis::SourceGood)),
            (30, DataType::Float64, Some(FeedbackBasis::SourceGood)),
            (40, DataType::Int32, Some(FeedbackBasis::SourceGood)),
        ] {
            let read = converter.convert_runtime_point(point(
                AccessMode::Read,
                kind,
                json!({"group":group,"index":2}),
            ))?;
            assert_eq!(
                read.feedback_basis(),
                basis,
                "quality capability for group {group}"
            );
        }
        for (group, kind) in [
            (110, DataType::UInt16),
            (1, DataType::Binary),
            (3, DataType::Boolean),
            (20, DataType::Boolean),
            (21, DataType::String),
            (30, DataType::Binary),
            (40, DataType::String),
        ] {
            assert!(
                converter
                    .convert_runtime_point(point(
                        AccessMode::Read,
                        kind,
                        json!({"group":group,"index":2})
                    ))
                    .is_err(),
                "invalid type {kind:?} for group {group} reached collection"
            );
        }
        let basic = json!({"group":10,"index":1});
        assert!(converter
            .convert_runtime_point(point(AccessMode::Read, DataType::Boolean, basic.clone()))
            .is_ok());
        assert!(converter
            .convert_runtime_point(point(AccessMode::Write, DataType::UInt8, basic.clone()))
            .is_err());
        assert!(converter
            .convert_runtime_point(point(AccessMode::Read, DataType::UInt8, basic.clone()))
            .is_err());
        for (extra, count, on, off) in [
            (json!({}), 1u8, 0u32, 0u32),
            (json!({"crobCount":255}), 255, 0, 0),
            (json!({"crobOnTimeMs":u32::MAX}), 1, u32::MAX, 0),
            (json!({"crobOffTimeMs":u32::MAX}), 1, 0, u32::MAX),
            (
                json!({"crobCount":3,"crobOnTimeMs":1357,"crobOffTimeMs":2468}),
                3,
                1357,
                2468,
            ),
        ] {
            let mut config = json!({"group":10,"index":1,"controlMode":"directOperate"});
            config
                .as_object_mut()
                .ok_or("config")?
                .extend(extra.as_object().ok_or("extra")?.clone());
            let runtime = converter.convert_runtime_point(point(
                AccessMode::Write,
                DataType::UInt8,
                config.clone(),
            ))?;
            let relay = runtime.downcast_ref::<Dnp3Point>().ok_or("point")?;
            let expected = OutputCommand {
                mode: Dnp3ControlMode::DirectOperate,
                output: Output::Relay(CrobTiming {
                    count: count.try_into()?,
                    on_time_ms: on,
                    off_time_ms: off,
                }),
            };
            assert_eq!(relay.output()?, expected);
            assert!(converter
                .convert_runtime_point(point(AccessMode::Read, DataType::Boolean, config.clone()))
                .is_err());
            assert!(converter
                .convert_runtime_point(point(
                    AccessMode::ReadWrite,
                    DataType::UInt8,
                    config.clone()
                ))
                .is_err());
            config["group"] = json!(12);
            let active = converter.convert_runtime_action(action(DataType::UInt8, config))?;
            let parameter = active.input_parameters()[0]
                .downcast_ref::<Dnp3Parameter>()
                .ok_or("parameter")?;
            assert_eq!(parameter.command, Command::Output(expected));
        }
        for (key, bad) in [
            ("crobCount", json!(0)),
            ("crobCount", json!(256)),
            ("crobCount", Value::Null),
            ("crobOnTimeMs", json!(-1)),
            ("crobOffTimeMs", json!(4294967296_u64)),
        ] {
            let mut config = json!({"group":10,"index":1,"controlMode":"directOperate"});
            config[key] = bad;
            assert!(converter
                .convert_runtime_point(point(AccessMode::Write, DataType::UInt8, config))
                .is_err());
        }
        Ok(())
    }
}
