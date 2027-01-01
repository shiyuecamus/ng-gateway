//! Model converter for the S7 driver.
//!
//! This module converts DB models (`ChannelModel`, `DeviceModel`, `PointModel`, `ActionModel`)
//! into typed runtime objects used by the driver implementation.
//!
//! IMPORTANT:
//! - Conversions MUST be deterministic.
//! - Conversions MUST NOT perform any network or blocking I/O.

use super::{
    connection::{admitted_read_plan, ConnectionConfig},
    error::Error,
    types::{S7Action, S7Channel, S7Device, S7Parameter, S7Point},
};
use ng_gateway_sdk::{
    admission::{ByteBudget, ByteLease},
    allocation::Buffer,
    error::{DriverError, DriverResult},
    southward::{
        model::{ActionModel, ChannelModel, DeviceModel, PointModel},
        types::Status,
        RuntimeAction, RuntimeChannel, RuntimeDevice, RuntimeParameter, RuntimePoint,
    },
    supervision::converter::{CheckBindings, Converted, SouthwardModelConverter},
};
use ng_proto_s7::{address::Address, variable::Variable};
use serde_json::Value;
use std::sync::Arc;

/// Default model converter for the S7 driver.
#[derive(Debug, Clone, Default)]
pub struct S7Converter;

/// One strict destination grammar for point and action configuration.
#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Destination {
    address: String,
}

impl Destination {
    fn bind(value: Value) -> DriverResult<Address> {
        let config: Self = serde_json::from_value(value)
            .map_err(|error| DriverError::ConfigurationError(error.to_string()))?;
        config
            .address
            .parse::<Address>()
            .map_err(|error| DriverError::ConfigurationError(error.to_string()))
    }
}

/// Verify the entire configured channel at the smallest legal negotiated
/// PDU before accepting publication. Negotiation may reduce a preference.
fn check_capacity(models: &[Converted<'_>], budget: &ByteBudget) -> DriverResult<()> {
    let invalid = || DriverError::ConfigurationError("S7 collection owner mismatch".into());
    let Some((Converted::Channel(channel), members)) = models.split_first() else {
        return Err(invalid());
    };
    let channel = channel.downcast_ref::<S7Channel>().ok_or_else(invalid)?;
    let config = ConnectionConfig::try_from(channel)?.planner(240);
    let count = members
        .iter()
        .filter(|model| matches!(model,Converted::Point(p) if p.readable()))
        .count();
    if count > config.maximum_logical_items {
        return Err(DriverError::ConfigurationError(format!(
            "S7 input count {count} exceeds {}",
            config.maximum_logical_items
        )));
    }
    let mut variables =
        Buffer::try_with_capacity(budget, count).map_err(|_| DriverError::DataAdmission)?;
    let mut selected = None;
    for &model in members {
        match model {
            Converted::Channel(_) => return Err(invalid()),
            Converted::Device(device) => {
                if device.channel_id() != channel.id {
                    return Err(invalid());
                }
                selected = Some(device);
            }
            Converted::Point(point) => {
                let device = selected
                    .filter(|d| d.id() == point.device_id())
                    .ok_or_else(invalid)?;
                if device.status() != Status::Enabled || !point.readable() {
                    continue;
                }
                let point = point.downcast_ref::<S7Point>().ok_or_else(invalid)?;
                let variable = Variable::try_from(&point.address)
                    .map_err(|e| DriverError::ConfigurationError(e.to_string()))?;
                variables
                    .try_push_with(|| variable)
                    .map_err(|_| DriverError::DataAdmission)?;
            }
            Converted::Action(action) => {
                if selected.is_none_or(|device| device.id() != action.device_id()) {
                    return Err(invalid());
                }
            }
        }
    }
    let mut scratch = ByteLease::new(budget.clone());
    admitted_read_plan(&config, &variables, &mut scratch).map_err(|error| match error {
        Error::PlanAdmission => DriverError::DataAdmission,
        other => DriverError::ConfigurationError(format!(
            "S7 read plan for {} points at 240-byte PDU: {other}",
            variables.len()
        )),
    })?;
    Ok(())
}

impl SouthwardModelConverter for S7Converter {
    const CHECK_BINDINGS: Option<CheckBindings> = Some(check_capacity);

    fn convert_runtime_channel(
        &self,
        channel: ChannelModel,
    ) -> DriverResult<Arc<dyn RuntimeChannel>> {
        Ok(Arc::new(S7Channel {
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
                    "Failed to deserialize S7ChannelConfig: {e}"
                ))
            })?,
        }))
    }

    fn convert_runtime_device(&self, device: DeviceModel) -> DriverResult<Arc<dyn RuntimeDevice>> {
        Ok(Arc::new(S7Device {
            id: device.id,
            channel_id: device.channel_id,
            device_name: device.device_name,
            device_type: device.device_type,
            status: device.status,
        }))
    }

    fn convert_runtime_point(&self, point: PointModel) -> DriverResult<Arc<dyn RuntimePoint>> {
        Ok(Arc::new(S7Point {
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
            address: Destination::bind(point.driver_config)?,
        }))
    }

    fn convert_runtime_action(&self, action: ActionModel) -> DriverResult<Arc<dyn RuntimeAction>> {
        let inputs = action
            .inputs
            .into_iter()
            .map(|input| {
                Ok(S7Parameter {
                    name: input.name,
                    key: input.key,
                    data_type: input.data_type,
                    required: input.required,
                    default_value: input.default_value,
                    max_value: input.max_value,
                    min_value: input.min_value,
                    transform: input.transform,
                    address: Destination::bind(input.driver_config)?,
                })
            })
            .collect::<DriverResult<Vec<S7Parameter>>>()?;

        Ok(Arc::new(S7Action {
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
