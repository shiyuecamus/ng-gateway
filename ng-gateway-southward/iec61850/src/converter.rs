//! Pure conversion rejects unsupported capabilities before runtime activation.
use crate::{
    config::{
        config_error, ChannelConfig, DeviceConfig, ParameterWritePointConfig, PointConfig,
        ReadPointConfig,
    },
    model::{ControlPoint, Device, GooseChannel, GoosePoint, MmsChannel, ParameterPoint, Point},
};
use ng_gateway_models::value::data_type::DataType;
use ng_gateway_sdk::{
    error::DriverResult,
    southward::{
        model::{ActionModel, ChannelModel, DeviceModel, PointModel},
        types::{AccessMode, CollectionType},
        RuntimeAction, RuntimeChannel, RuntimeDevice, RuntimePoint,
    },
    supervision::converter::SouthwardModelConverter,
};
use std::sync::Arc;
#[derive(Default)]
/// Pure protocol-discriminated channel, device and point conversion for the native factory.
pub struct Iec61850Converter;
impl SouthwardModelConverter for Iec61850Converter {
    fn convert_runtime_channel(
        &self,
        channel: ChannelModel,
    ) -> DriverResult<Arc<dyn RuntimeChannel>> {
        if channel.connection_policy.connect_timeout_ms == 0
            || channel.connection_policy.read_timeout_ms == 0
        {
            return Err(config_error("Connect/read deadlines must be positive"));
        }
        let config: ChannelConfig = serde_json::from_value(channel.driver_config)
            .map_err(|error| config_error(format!("Invalid IEC 61850 configuration: {error}")))?;
        if match channel.collection_type {
            CollectionType::Collection => channel.period.is_none_or(|period| period == 0),
            CollectionType::Report => channel.period.is_some(),
        } {
            return Err(config_error("IEC active collection requires a positive period; reports require no polling period"));
        }
        match config {
            ChannelConfig::Mms(config) => {
                config.validate(channel.collection_type)?;
                Ok(Arc::new(MmsChannel {
                    id: channel.id,
                    name: channel.name,
                    driver_id: channel.driver_id,
                    collection_type: channel.collection_type,
                    report_type: channel.report_type,
                    period: channel.period,
                    status: channel.status,
                    connection_policy: channel.connection_policy,
                    config: *config,
                }))
            }
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            ChannelConfig::Goose(config) => {
                config.validate(channel.collection_type)?;
                Ok(Arc::new(GooseChannel {
                    id: channel.id,
                    name: channel.name,
                    driver_id: channel.driver_id,
                    collection_type: channel.collection_type,
                    report_type: channel.report_type,
                    period: channel.period,
                    status: channel.status,
                    connection_policy: channel.connection_policy,
                    config: *config,
                }))
            }
        }
    }
    fn convert_runtime_device(&self, device: DeviceModel) -> DriverResult<Arc<dyn RuntimeDevice>> {
        let config: DeviceConfig =
            serde_json::from_value(device.driver_config.ok_or_else(|| {
                config_error("IEC 61850 Device requires logicalDevice: the actual MMS domain")
            })?)
            .map_err(|cause| {
                config_error(format!("Invalid IEC 61850 logical-device binding: {cause}"))
            })?;
        config.validate()?;
        Ok(Arc::new(Device {
            logical_device: Arc::from(config.logical_device),
            id: device.id,
            channel_id: device.channel_id,
            name: device.device_name,
            kind: device.device_type,
            status: device.status,
        }))
    }
    fn convert_runtime_point(&self, mut point: PointModel) -> DriverResult<Arc<dyn RuntimePoint>> {
        if matches!(
            point.data_type,
            DataType::Int64 | DataType::UInt64 | DataType::Int128
        ) && (!point.transform.is_identity_numeric()
            || point.min_value.is_some()
            || point.max_value.is_some())
        {
            return Err(config_error(
                "Wide integer points cannot use floating bounds or transforms",
            ));
        }
        let configured: PointConfig = serde_json::from_value(point.driver_config.take())
            .map_err(|error| config_error(format!("Invalid IEC 61850 point: {error}")))?;
        match configured {
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            PointConfig::GooseRead(config) if point.access_mode == AccessMode::Read => {
                config.validate()?;
                Ok(Arc::new(GoosePoint {
                    id: point.id,
                    device_id: point.device_id,
                    name: point.name,
                    key: Arc::from(point.key),
                    kind: point.r#type,
                    data_type: point.data_type,
                    unit: point.unit,
                    min_value: point.min_value,
                    max_value: point.max_value,
                    transform: point.transform,
                    config,
                }))
            }
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            PointConfig::GooseRead(_) => Err(config_error(
                "GOOSE subscription points require accessMode=Read",
            )),
            PointConfig::Read(read) if point.access_mode == AccessMode::Read => {
                Ok(Point::from_binding(point, read, None)?)
            }
            PointConfig::ReadWrite { read, write }
                if point.access_mode == AccessMode::ReadWrite =>
            {
                let writer = ParameterPoint::from_binding(&point, write)?;
                Ok(Point::from_binding(point, read, Some(writer))?)
            }
            PointConfig::ParameterWrite(write) if point.access_mode == AccessMode::Write => {
                Ok(ParameterPoint::from_binding(&point, write)?)
            }
            PointConfig::Read(_)
            | PointConfig::ReadWrite { .. }
            | PointConfig::ParameterWrite(_) => Err(config_error(
                "IEC access mode differs from its selected read and write bindings",
            )),
            PointConfig::Control(config) if point.access_mode == AccessMode::Write => {
                if !point.transform.is_identity_numeric()
                    || point.transform.resolve_logical_datatype(point.data_type) != point.data_type
                {
                    return Err(config_error(
                        "IEC CO control requires its exact wire value type and identity transform",
                    ));
                }
                let object = config.validate()?;
                Ok(Arc::new(ControlPoint {
                    id: point.id,
                    device_id: point.device_id,
                    name: point.name,
                    key: Arc::from(point.key),
                    kind: point.r#type,
                    data_type: point.data_type,
                    unit: point.unit,
                    min_value: point.min_value,
                    max_value: point.max_value,
                    transform: point.transform,
                    config,
                    object,
                }))
            }
            PointConfig::Control(_) => {
                Err(config_error("control IEC point requires accessMode=Write"))
            }
        }
    }
    fn convert_runtime_action(&self, _: ActionModel) -> DriverResult<Arc<dyn RuntimeAction>> {
        Err(config_error(
            "IEC 61850 actions are not implemented; use an engineered CO point",
        ))
    }
}

impl Point {
    fn from_binding(
        point: PointModel,
        config: ReadPointConfig,
        writer: Option<Arc<ParameterPoint>>,
    ) -> DriverResult<Arc<Self>> {
        let root = config.validate()?;
        if writer
            .as_ref()
            .is_some_and(|w| w.root.domain != root.domain)
        {
            return Err(config_error(
                "IEC read and parameter write must belong to the same logical device",
            ));
        }
        let source_id = config.source_id(&root)?;
        let key = writer
            .as_ref()
            .map_or_else(|| Arc::from(point.key), |p| Arc::clone(&p.key));
        Ok(Arc::new(Self {
            id: point.id,
            device_id: point.device_id,
            name: point.name,
            key,
            kind: point.r#type,
            data_type: point.data_type,
            unit: point.unit,
            min_value: point.min_value,
            max_value: point.max_value,
            transform: point.transform,
            config,
            writer,
            root,
            source_id,
        }))
    }
}

impl ParameterPoint {
    fn from_binding(
        point: &PointModel,
        config: ParameterWritePointConfig,
    ) -> DriverResult<Arc<Self>> {
        if !point.transform.is_identity_numeric()
            || point.transform.resolve_logical_datatype(point.data_type) != point.data_type
        {
            return Err(config_error(
                "IEC parameter Write requires one exact wire value type and identity transform",
            ));
        }
        let root = config.validate()?;
        Ok(Arc::new(Self {
            id: point.id,
            device_id: point.device_id,
            name: point.name.clone(),
            key: Arc::from(point.key.as_str()),
            kind: point.r#type,
            data_type: point.data_type,
            unit: point.unit.clone(),
            min_value: point.min_value,
            max_value: point.max_value,
            transform: point.transform,
            config,
            root,
        }))
    }
}
