//! Model converter for the CJ/T 188 driver.
//!
//! This module converts DB models (`ChannelModel`, `DeviceModel`, `PointModel`, `ActionModel`)
//! into typed runtime objects used by the driver implementation.
//!
//! IMPORTANT:
//! - Conversions MUST be deterministic.
//! - Conversions MUST NOT perform any network or blocking I/O.

use super::{
    types::{Cjt188Channel, Cjt188ChannelConfig, Cjt188Device, Cjt188Point},
    value_codec,
};
use ng_gateway_sdk::{
    admission::ByteBudget,
    error::{DriverError, DriverResult},
    southward::{
        model::{ActionModel, ChannelModel, DeviceModel, PointModel},
        types::AccessMode,
        RuntimeAction, RuntimeChannel, RuntimeDevice, RuntimePoint,
    },
    supervision::converter::{CheckBindings, Converted, SouthwardModelConverter},
};
use ng_proto_cjt188::{
    identity::{Address, Di, MeterType},
    request::Read,
};
use serde::Deserialize;
use std::sync::Arc;

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Station {
    address: String,
    meter_type: u8,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct FieldConfig {
    di: String,
    field_key: String,
}

/// Default model converter for the CJ/T 188 driver.
#[derive(Debug, Clone, Default)]
pub struct Cjt188Converter;

impl Cjt188Channel {
    pub(crate) fn meter<'a>(
        &self,
        runtime: &'a dyn RuntimeDevice,
    ) -> DriverResult<&'a Cjt188Device> {
        runtime
            .downcast_ref::<Cjt188Device>()
            .filter(|device| device.channel_id == self.id)
            .ok_or_else(|| {
                DriverError::ConfigurationError("CJ/T188 device belongs to another channel".into())
            })
    }

    /// Publication and collection must agree on the complete record selected by the meter.
    pub(crate) fn bind_read(
        &self,
        device: &Cjt188Device,
        runtime: &dyn RuntimePoint,
    ) -> DriverResult<Read> {
        let point = runtime
            .downcast_ref::<Cjt188Point>()
            .filter(|point| point.device_id == device.id && point.access_mode == AccessMode::Read)
            .ok_or_else(|| {
                DriverError::ConfigurationError(
                    "Expected a read-only CJ/T188 point on this meter".into(),
                )
            })?;
        let read = Read::new(
            self.config.profile.into(),
            device.meter_type,
            device.address,
            Di(point.di),
        )
        .map_err(|error| DriverError::ConfigurationError(error.to_string()))?;
        let field = read
            .schema()
            .fields()
            .iter()
            .find(|field| field.key == point.field_key)
            .ok_or_else(|| {
                DriverError::ConfigurationError(
                    "CJ/T188 field_key is not in the qualified complete record".into(),
                )
            })?;
        value_codec::validate(point, *field, self.config.source_utc_offset_minutes)?;
        Ok(read)
    }
}

/// The factory supplies each device followed by its models, including disabled devices.
/// Retain only the current borrowed meter and perform no transport operations.
fn check_bindings(models: &[Converted<'_>], _: &ByteBudget) -> DriverResult<()> {
    let invalid =
        || DriverError::ConfigurationError("CJ/T188 read binding has no matching owner".into());
    let Some((Converted::Channel(channel), members)) = models.split_first() else {
        return Err(invalid());
    };
    let channel = channel
        .downcast_ref::<Cjt188Channel>()
        .ok_or_else(invalid)?;
    let mut active = None;
    for member in members {
        match member {
            Converted::Device(device) => active = Some(channel.meter(*device)?),
            Converted::Point(point) => {
                channel.bind_read(active.ok_or_else(invalid)?, *point)?;
            }
            Converted::Channel(_) | Converted::Action(_) => return Err(invalid()),
        }
    }
    Ok(())
}

impl SouthwardModelConverter for Cjt188Converter {
    const CHECK_BINDINGS: Option<CheckBindings> = Some(check_bindings);

    fn convert_runtime_channel(
        &self,
        channel: ChannelModel,
    ) -> DriverResult<Arc<dyn RuntimeChannel>> {
        let config: Cjt188ChannelConfig = serde_json::from_value(channel.driver_config)
            .map_err(|error| DriverError::ConfigurationError(error.to_string()))?;
        config.validate()?;

        Ok(Arc::new(Cjt188Channel {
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
        let Station {
            address,
            meter_type,
        } = serde_json::from_value(device.driver_config.ok_or_else(|| {
            DriverError::ConfigurationError("missing CJ/T188 meter address".into())
        })?)
        .map_err(|error| DriverError::ConfigurationError(format!("CJ/T188 device: {error}")))?;
        let meter_type = MeterType::try_from(meter_type)
            .map_err(|error| DriverError::ConfigurationError(error.to_string()))?;
        let address = address
            .parse::<Address>()
            .map_err(|error| DriverError::ConfigurationError(error.to_string()))?;
        let device = Cjt188Device {
            id: device.id,
            channel_id: device.channel_id,
            device_name: device.device_name,
            device_type: device.device_type,
            status: device.status,
            meter_type,
            address,
        };
        Ok(Arc::new(device))
    }

    fn convert_runtime_point(&self, point: PointModel) -> DriverResult<Arc<dyn RuntimePoint>> {
        if point.access_mode != AccessMode::Read {
            return Err(DriverError::ConfigurationError(
                "CJ/T188 points support read-only access".into(),
            ));
        }
        let FieldConfig { di, field_key } = serde_json::from_value(point.driver_config)
            .map_err(|error| DriverError::ConfigurationError(format!("CJ/T188 point: {error}")))?;
        let di = di
            .parse::<Di>()
            .map_err(|error| DriverError::ConfigurationError(error.to_string()))?
            .0;
        if field_key.trim().is_empty() || field_key.trim() != field_key {
            return Err(DriverError::ConfigurationError(
                "CJ/T188 fieldKey must be nonempty and canonical".into(),
            ));
        }
        Ok(Arc::new(Cjt188Point {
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
            field_key,
        }))
    }

    fn convert_runtime_action(&self, _action: ActionModel) -> DriverResult<Arc<dyn RuntimeAction>> {
        Err(DriverError::ConfigurationError(
            "CJ/T 188 driver does not support actions (downlink is not implemented)".to_string(),
        ))
    }
}
