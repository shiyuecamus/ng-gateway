//! Model converter for the Ethernet/IP driver.
//!
//! Converts DB models (`ChannelModel`, `DeviceModel`, `PointModel`, `ActionModel`) into typed
//! runtime objects used by the driver implementation.
//!
//! IMPORTANT:
//! - Conversions MUST be deterministic.
//! - Conversions MUST NOT perform any network or blocking I/O.
//! - No legacy fallback behavior is allowed (strict config requirements).

use super::types::{
    EthernetIpAction, EthernetIpChannel, EthernetIpChannelConfig, EthernetIpDevice, EthernetIpPoint,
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

/// Default model converter for the Ethernet/IP driver.
#[derive(Debug, Clone, Copy, Default)]
pub struct EthernetIpConverter;

impl SouthwardModelConverter for EthernetIpConverter {
    fn convert_runtime_channel(
        &self,
        channel: ChannelModel,
    ) -> DriverResult<Arc<dyn RuntimeChannel>> {
        let config: EthernetIpChannelConfig = serde_json::from_value(channel.driver_config)
            .map_err(|error| {
                DriverError::ConfigurationError(format!(
                    "Invalid EtherNet/IP configuration: {error}"
                ))
            })?;
        let runtime = EthernetIpChannel {
            id: channel.id,
            name: channel.name,
            status: channel.status,
            driver_id: channel.driver_id,
            collection_type: channel.collection_type,
            report_type: channel.report_type,
            period: channel.period,
            connection_policy: channel.connection_policy,
            config,
        };
        runtime.validate()?;
        Ok(Arc::new(runtime))
    }

    fn convert_runtime_device(&self, device: DeviceModel) -> DriverResult<Arc<dyn RuntimeDevice>> {
        Ok(Arc::new(EthernetIpDevice {
            id: device.id,
            channel_id: device.channel_id,
            device_name: device.device_name,
            device_type: device.device_type,
            status: device.status,
        }))
    }

    fn convert_runtime_point(&self, point: PointModel) -> DriverResult<Arc<dyn RuntimePoint>> {
        Ok(Arc::new(EthernetIpPoint::try_from(point)?))
    }

    fn convert_runtime_action(&self, action: ActionModel) -> DriverResult<Arc<dyn RuntimeAction>> {
        Ok(Arc::new(EthernetIpAction::try_from(action)?))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ng_gateway_models::value::data_type::DataType;
    use ng_gateway_sdk::{
        southward::{
            model::{ConnectionPolicy, Parameter},
            types::{AccessMode, CollectionType, DataPointType, ReportType, Status},
        },
        transform::Transform,
    };
    use serde_json::{json, Value};

    fn point(driver_config: Value, data_type: DataType) -> PointModel {
        PointModel {
            id: 1,
            device_id: 1,
            name: "typed input".into(),
            key: "typed-input".into(),
            r#type: DataPointType::Telemetry,
            data_type,
            access_mode: AccessMode::ReadWrite,
            unit: None,
            min_value: None,
            max_value: None,
            transform: Transform::default(),
            driver_config,
        }
    }

    #[test]
    fn valid_tag_grammar_cannot_publish_an_unreadable_request_profile() -> DriverResult<()> {
        let former_msp_only_limit = format!("{}.{}", "A".repeat(254), "B".repeat(233));
        let model = point(json!({"tagName":former_msp_only_limit}), DataType::Int32);
        assert!(EthernetIpConverter
            .convert_runtime_point(model.clone())?
            .readable());
        let oversized = format!("{}.{}", "A".repeat(254), "B".repeat(243));
        assert!(matches!(
            EthernetIpConverter
                .convert_runtime_point(point(json!({"tagName":oversized}), DataType::Int32)),
            Err(DriverError::ConfigurationError(_))
        ));
        // The same admitted target also remains valid as a write-only point.
        let mut write_only = model;
        write_only.access_mode = AccessMode::Write;
        let published = EthernetIpConverter.convert_runtime_point(write_only)?;
        assert!(!published.readable());
        assert!(published.writable());
        Ok(())
    }

    #[test]
    fn boolean_array_layout_is_explicit_and_never_inferred_from_scalar_type() -> DriverResult<()> {
        assert!(EthernetIpConverter
            .convert_runtime_point(point(json!({"tagName":"Flags[32]"}), DataType::Boolean))
            .is_err());
        for kind in ["scalar", "packedBooleanElement"] {
            let result = EthernetIpConverter.convert_runtime_point(point(
                json!({"tagName":"Flags[32]","addressKind":kind}),
                DataType::Boolean,
            ))?;
            let result = result
                .downcast_ref::<EthernetIpPoint>()
                .ok_or_else(|| DriverError::InvalidEntity("converted packed point".into()))?;
            assert_eq!(
                result.target.address.name(),
                if kind == "scalar" {
                    "Flags[32]"
                } else {
                    "Flags[1]"
                }
            );
            assert_eq!(
                result.target.address.bit(),
                if kind == "scalar" { None } else { Some(0) }
            );
        }
        for tag in ["Flags[1,2]", "Word.2", "Word"] {
            assert!(EthernetIpConverter
                .convert_runtime_point(point(
                    json!({"tagName":tag,"addressKind":"packedBooleanElement"}),
                    DataType::Boolean
                ))
                .is_err());
        }
        assert!(EthernetIpConverter
            .convert_runtime_point(point(
                json!({"tagName":"Flags[1]","addressKind":"packedBooleanElement"}),
                DataType::UInt32
            ))
            .is_err());
        Ok(())
    }

    #[test]
    fn malformed_or_unmapped_scalar_fields_are_rejected_by_the_actual_converter() -> DriverResult<()>
    {
        for config in [
            json!({}),
            json!({"tagName":12}),
            json!({"tagName":"Word!"}),
            json!({"tagName":"Word", "typoField":true}),
            json!({"tagName":"Word.64"}),
            json!({"tagName":"Word.1.Member"}),
        ] {
            assert!(EthernetIpConverter
                .convert_runtime_point(point(config, DataType::Int32))
                .is_err());
        }
        for data_type in [DataType::Binary, DataType::Int128, DataType::Int32] {
            assert!(EthernetIpConverter
                .convert_runtime_point(point(json!({"tagName":"Word.2"}), data_type))
                .is_err());
        }
        for (tag, data_type, physical, bit) in [
            ("Word.63", DataType::Boolean, "Word", Some(63)),
            (
                "Program:Main.Rows[2].Value",
                DataType::Int64,
                "Program:Main.Rows[2].Value",
                None,
            ),
        ] {
            let converted = EthernetIpConverter
                .convert_runtime_point(point(json!({"tagName":format!(" {tag} ")}), data_type))?;
            let target = &converted
                .downcast_ref::<EthernetIpPoint>()
                .ok_or_else(|| DriverError::InvalidEntity("converted point".into()))?
                .target
                .address;
            assert_eq!(target.name(), physical);
            assert_eq!(target.bit(), bit);
        }
        Ok(())
    }

    #[test]
    fn every_action_input_is_admitted_before_an_action_can_be_published() {
        let inputs = [
            json!({"tagName":"First"}),
            json!({"tagName":"Second", "unrecognized":1}),
        ]
        .into_iter()
        .enumerate()
        .map(|(index, driver_config)| Parameter {
            name: format!("value-{index}"),
            key: format!("value-{index}"),
            data_type: DataType::Int32,
            required: true,
            default_value: None,
            min_value: None,
            max_value: None,
            transform: Transform::default(),
            driver_config,
        })
        .collect();
        assert!(EthernetIpConverter
            .convert_runtime_action(ActionModel {
                target: ng_gateway_models::control::method::ActionTarget::Parameters,
                id: 1,
                device_id: 1,
                name: "write setpoints".into(),
                command: "write".into(),
                inputs,
            })
            .is_err());
    }

    #[test]
    fn polling_mode_and_explicit_slot_zero_are_admitted_without_legacy_fields() -> DriverResult<()>
    {
        let model = ChannelModel {
            id: 1,
            driver_id: 1,
            name: "typed channel".into(),
            collection_type: CollectionType::Collection,
            period: Some(1000),
            report_type: ReportType::Always,
            status: Status::Enabled,
            connection_policy: ConnectionPolicy::default(),
            driver_config: json!({"host":"127.0.0.1", "backplaneSlot":0,"controllerProfile":"logix5000","controllerIdentity":{"vendorId":1,"deviceType":14,"productCode":4660,"revisionMajor":32,"revisionMinor":2,"serialNumber":1985229328}}),
        };
        let converted = EthernetIpConverter.convert_runtime_channel(model.clone())?;
        assert_eq!(
            converted
                .downcast_ref::<EthernetIpChannel>()
                .ok_or_else(|| DriverError::InvalidEntity("converted channel".into()))?
                .config
                .backplane_slot,
            Some(0)
        );
        let mut reporting = model.clone();
        reporting.collection_type = CollectionType::Report;
        assert!(EthernetIpConverter
            .convert_runtime_channel(reporting)
            .is_err());
        for config in [
            json!({"host":"127.0.0.1", "slot":0}),
            json!({"host":"127.0.0.1", "maxTimeouts":3}),
            json!({"host":"127.0.0.1", "maxMetadataBytes":0}),
            json!({"host":"127.0.0.1", "maxMetadataEntries":0}),
            json!({"host":"127.0.0.1", "maxMetadataExchanges":0}),
            json!({"host":"127.0.0.1", "controlMessageMode":"directCip"}),
            json!({"host":"127.0.0.1", "messageMode":"directCip", "backplaneSlot":0}),
        ] {
            let mut invalid = model.clone();
            let mut config = config;
            config["controllerProfile"] = json!("logix5000");
            config["controllerIdentity"] = model.driver_config["controllerIdentity"].clone();
            invalid.driver_config = config;
            assert!(EthernetIpConverter
                .convert_runtime_channel(invalid)
                .is_err());
        }
        Ok(())
    }
}
