//! Model converter for the DL/T 645 driver.
//!
//! This module converts DB models (`ChannelModel`, `DeviceModel`, `PointModel`, `ActionModel`)
//! into typed runtime objects used by the driver implementation.
//!
//! IMPORTANT:
//! - Conversions MUST be deterministic.
//! - Conversions MUST NOT perform any network or blocking I/O.

use super::types::{
    BcdFormat, Dl645Action, Dl645Channel, Dl645Device, Dl645FunctionCode, Dl645Parameter,
    Dl645Point,
};
use crate::bindings;
use ng_gateway_models::value::data_type::DataType;
use ng_gateway_sdk::{
    error::{DriverError, DriverResult},
    southward::{
        model::{ActionModel, ChannelModel, DeviceModel, PointModel},
        RuntimeAction, RuntimeChannel, RuntimeDevice, RuntimeParameter, RuntimePoint,
    },
    supervision::converter::{CheckBindings, SouthwardModelConverter},
};
use ng_proto_dlt645::{address::Address, di::Di, request::Security};
use serde::Deserialize;
use std::{str, sync::Arc};

/// The flat physical fields have the same meaning for writable points and parameters.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct FieldConfig {
    di: Option<String>,
    function_code: Option<Dl645FunctionCode>,
    bcd_bytes: Option<u8>,
    decimals: Option<u8>,
    bcd_signed: Option<bool>,
    bcd_unit: Option<String>,
}

impl FieldConfig {
    fn resolve(
        self,
        kind: DataType,
        function: Dl645FunctionCode,
    ) -> DriverResult<(Option<u32>, Option<BcdFormat>)> {
        let write_data = function == Dl645FunctionCode::WriteData;
        let di = match (write_data, self.di) {
            (true, Some(text)) => Some(
                text.parse::<Di>()
                    .map_err(|e| DriverError::ConfigurationError(e.to_string()))?
                    .0,
            ),
            (false, None) => None,
            _ => {
                return Err(DriverError::ConfigurationError(
                    "Only data fields require a DL/T 645 DI".into(),
                ))
            }
        };
        let bcd = match (write_data && kind.is_numeric(), self.bcd_bytes, self.decimals, self.bcd_signed, self.bcd_unit) {
            (true,Some(width),Some(decimals),Some(signed),Some(unit)) => Some(BcdFormat::new(width,decimals,signed,unit)?),
            (false,None,None,None,None) => None,
            _ => return Err(DriverError::ConfigurationError(
                "Numeric DL/T 645 data requires explicit bcdBytes, decimals, bcdSigned and bcdUnit; other fields must omit them".into()
            )),
        };
        Ok((di, bcd))
    }
}

/// Default model converter for the DL/T 645 driver.
#[derive(Debug, Clone, Default)]
pub struct Dl645Converter;

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Station {
    address: String,
    password: String,
    operator_code: Option<String>,
}

impl Station {
    fn octets(text: &str) -> DriverResult<[u8; 4]> {
        let invalid = || {
            DriverError::ConfigurationError(
                "DL/T645 credential requires eight hexadecimal digits in native transmission order"
                    .into(),
            )
        };
        if text.len() != 8 || !text.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err(invalid());
        }
        let mut result = [0; 4];
        for (slot, raw) in result.iter_mut().zip(text.as_bytes().as_chunks::<2>().0) {
            *slot = u8::from_str_radix(str::from_utf8(raw).map_err(|_| invalid())?, 16)
                .map_err(|_| invalid())?;
        }
        Ok(result)
    }

    fn security(&self) -> DriverResult<Security> {
        let security = Security {
            password: Self::octets(&self.password)?,
            operator: self
                .operator_code
                .as_deref()
                .map(Self::octets)
                .transpose()?
                .unwrap_or([0; 4]),
        };
        security.validate_plaintext().map_err(|_| {
            DriverError::ConfigurationError("unsupported DL/T645 credential profile".into())
        })?;
        Ok(security)
    }
}

impl SouthwardModelConverter for Dl645Converter {
    const CHECK_BINDINGS: Option<CheckBindings> = Some(bindings::validate);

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
        let station: Station = serde_json::from_value(device.driver_config.ok_or_else(|| {
            DriverError::ConfigurationError("missing DL/T645 device configuration".into())
        })?)
        .map_err(|_| DriverError::ConfigurationError("invalid DL/T645 device fields".into()))?;
        let address = station
            .address
            .parse::<Address>()
            .map_err(|_| DriverError::ConfigurationError("invalid DL/T645 meter address".into()))?;
        let security = station.security()?;
        Ok(Arc::new(Dl645Device {
            id: device.id,
            channel_id: device.channel_id,
            device_name: device.device_name,
            device_type: device.device_type,
            status: device.status,
            address,
            security,
        }))
    }

    fn convert_runtime_point(&self, point: PointModel) -> DriverResult<Arc<dyn RuntimePoint>> {
        let field: FieldConfig = serde_json::from_value(point.driver_config)
            .map_err(|e| DriverError::ConfigurationError(format!("DL/T 645 point: {e}")))?;
        if field.function_code.is_some() {
            return Err(DriverError::ConfigurationError(
                "A point cannot select an action function".into(),
            ));
        }
        let (di, bcd) = field.resolve(point.data_type, Dl645FunctionCode::WriteData)?;
        let di = di.ok_or_else(|| {
            DriverError::ConfigurationError("DL/T 645 point requires a DI".into())
        })?;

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
            bcd,
        }))
    }

    fn convert_runtime_action(&self, action: ActionModel) -> DriverResult<Arc<dyn RuntimeAction>> {
        let inputs = action
            .inputs
            .into_iter()
            .map(|input| {
                let field: FieldConfig =
                    serde_json::from_value(input.driver_config).map_err(|e| {
                        DriverError::ConfigurationError(format!("DL/T 645 action: {e}"))
                    })?;
                let function_code = field.function_code.ok_or_else(|| {
                    DriverError::ConfigurationError("DL/T 645 action requires functionCode".into())
                })?;
                if !function_code.accepts(input.data_type)
                    || (function_code != Dl645FunctionCode::WriteData
                        && !input.transform.is_identity_numeric())
                {
                    return Err(DriverError::ConfigurationError(
                        "Unsupported DL/T 645 action function or argument type".into(),
                    ));
                }
                let (di, bcd) = field.resolve(input.data_type, function_code)?;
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
                    bcd,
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
                .map(|parameter| Arc::new(parameter) as Arc<dyn RuntimeParameter>)
                .collect(),
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::metadata::build_metadata;
    use ng_gateway_models::control::method::ActionTarget;
    use ng_gateway_sdk::{
        admission::ByteBudget,
        southward::{
            model::Parameter,
            types::{AccessMode, CollectionType, DataPointType, ReportType, Status},
        },
        supervision::converter::Converted,
        ui_schema::Node,
    };
    use serde_json::{json, Value};
    use std::error::Error as StdError;

    fn action(driver_config: Value) -> ActionModel {
        ActionModel {
            id: 1,
            device_id: 1,
            name: "BCD test".into(),
            command: "energy".into(),
            inputs: vec![Parameter {
                name: "value".into(),
                key: "value".into(),
                data_type: DataType::UInt16,
                required: true,
                default_value: None,
                min_value: None,
                max_value: None,
                transform: Default::default(),
                driver_config,
            }],
            target: ActionTarget::Parameters,
        }
    }

    #[test]
    fn numeric_commands_reject_missing_or_contradictory_native_fields() -> DriverResult<()> {
        let declared = json!({"functionCode":20,"di":"04000D01","decimals":0,"bcdBytes":4,"bcdSigned":false,"bcdUnit":"kWh"});
        let converter = Dl645Converter;
        let valid = converter.convert_runtime_action(action(declared.clone()))?;
        let field = valid.input_parameters()[0]
            .downcast_ref::<Dl645Parameter>()
            .expect("typed DL/T field");
        assert_eq!(field.bcd, Some(BcdFormat::new(4, 0, false, "kWh".into())?));
        for key in [
            "functionCode",
            "di",
            "decimals",
            "bcdBytes",
            "bcdSigned",
            "bcdUnit",
        ] {
            let mut missing = declared.clone();
            missing.as_object_mut().expect("object fixture").remove(key);
            assert!(
                converter.convert_runtime_action(action(missing)).is_err(),
                "accepted missing {key}"
            );
        }
        for (key, bad) in [
            ("decimals", json!(9)),
            ("bcdUnit", json!("")),
            ("bcdSigned", json!(0)),
            ("bcdBytes", json!(0)),
            ("extra", json!(true)),
        ] {
            let mut input = declared.clone();
            input[key] = bad;
            assert!(converter.convert_runtime_action(action(input)).is_err());
        }
        for nodes in [build_metadata().point, build_metadata().action] {
            for key in ["di", "decimals", "bcdBytes", "bcdSigned", "bcdUnit"] {
                assert!(nodes.iter().any(|item| matches!(item,Node::Field(field) if field.path==key && field.default_value.is_none())));
            }
        }
        Ok(())
    }

    #[test]
    fn meter_layout_is_unique_across_reads_actions_and_alias_devices(
    ) -> Result<(), Box<dyn StdError>> {
        let budget = ByteBudget::try_new(1024 * 1024)?;
        let converter = Dl645Converter;
        let channel = |version| {
            converter.convert_runtime_channel(ChannelModel {
            id:1,driver_id:1,name:"line".into(),collection_type:CollectionType::Collection,
            period:Some(500),report_type:ReportType::Change,status:Status::Enabled,connection_policy:Default::default(),
            driver_config:json!({"version":version,"connection":{"kind":"tcp","host":"127.0.0.1","port":3300}}),
        })
        };
        let device = |id, address| {
            converter.convert_runtime_device(DeviceModel {
                id,
                channel_id: 1,
                device_name: format!("meter-{id}"),
                device_type: "meter".into(),
                status: Status::Enabled,
                driver_config: Some(json!({"address":address,"password":"00000000"})),
            })
        };
        let point=converter.convert_runtime_point(PointModel{
            id:7,device_id:1,name:"total".into(),key:"total".into(),r#type:DataPointType::Telemetry,
            data_type:DataType::UInt32,access_mode:AccessMode::Read,unit:Some("kWh".into()),
            min_value:None,max_value:None,transform:Default::default(),
            driver_config:json!({"di":"04000D01","decimals":0,"bcdBytes":4,"bcdSigned":false,"bcdUnit":"kWh"}),
        })?;
        let channel07 = channel(2007)?;
        let channel97 = channel(1997)?;
        let first = device(1, "123456789012")?;
        let alias = device(2, "123456789012")?;
        let other = device(2, "123456789013")?;
        let validate = Dl645Converter::CHECK_BINDINGS.ok_or("missing aggregate validator")?;
        let base = json!({"functionCode":20,"di":"04000D01","decimals":0,"bcdBytes":4,"bcdSigned":false,"bcdUnit":"kWh"});
        let same = converter.convert_runtime_action(action(base.clone()))?;
        let members = [
            Converted::Channel(channel07.as_ref()),
            Converted::Device(first.as_ref()),
            Converted::Point(point.as_ref()),
            Converted::Action(same.as_ref()),
        ];
        validate(&members, &budget)?;
        let mut legacy = members;
        legacy[0] = Converted::Channel(channel97.as_ref());
        assert!(validate(&legacy, &budget).is_err());
        for (field, value) in [
            ("decimals", json!(3)),
            ("bcdBytes", json!(3)),
            ("bcdSigned", json!(true)),
            ("bcdUnit", json!("Wh")),
        ] {
            let mut changed = base.clone();
            changed[field] = value;
            let write = converter.convert_runtime_action(action(changed.clone()))?;
            let mut proposed = members;
            proposed[3] = Converted::Action(write.as_ref());
            assert!(validate(&proposed, &budget).is_err(), "conflicting {field}");
            let mut second = action(changed);
            second.device_id = 2;
            let second = converter.convert_runtime_action(second)?;
            let mut projected = [
                members[0],
                members[1],
                members[2],
                Converted::Device(alias.as_ref()),
                Converted::Action(second.as_ref()),
            ];
            assert!(
                validate(&projected, &budget).is_err(),
                "alias escaped {field}"
            );
            projected[3] = Converted::Device(other.as_ref());
            validate(&projected, &budget)?;
        }
        Ok(())
    }
}
