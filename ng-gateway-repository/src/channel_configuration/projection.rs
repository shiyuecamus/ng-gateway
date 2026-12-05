//! Project the candidate on the exact read snapshot, outside the physical SQL writer.

use super::identifiers::{Table, TopologyIds};
use crate::{
    configuration_change::ChannelTopology,
    persistence::{
        self,
        action::{self, Model as ActionModel},
        channel::{ActiveModel, Model},
        device::Model as DeviceModel,
        integer_enum::Status,
        point::Model as PointModel,
    },
};
use ng_gateway_domain::{
    domain::{
        channel::encoded_connection_policy, configuration::ConfigurationChange, device::NewDevice,
        point::NewPoint,
    },
    error::{storage::StorageError, NGResult},
};
use sea_orm::{ActiveValue::Set, TryIntoModel};
use std::collections::BTreeMap;

/// Index only the channels fenced by the configuration coordinator. Moving rows
/// keeps old/source and new/destination projections consistent within this draft.
pub(super) struct Draft {
    channels: BTreeMap<i32, Model>,
    devices: BTreeMap<i32, DeviceModel>,
    points: BTreeMap<i32, PointModel>,
    actions: BTreeMap<i32, ActionModel>,
}

impl From<Vec<ChannelTopology>> for Draft {
    fn from(topologies: Vec<ChannelTopology>) -> Self {
        let mut draft = Self {
            channels: BTreeMap::new(),
            devices: BTreeMap::new(),
            points: BTreeMap::new(),
            actions: BTreeMap::new(),
        };
        for topology in topologies {
            draft.channels.insert(topology.channel.id, topology.channel);
            for (device, points, actions) in topology.devices {
                draft.devices.insert(device.id, device);
                draft
                    .points
                    .extend(points.into_iter().map(|row| (row.id, row)));
                draft
                    .actions
                    .extend(actions.into_iter().map(|row| (row.id, row)));
            }
        }
        draft
    }
}

fn missing(kind: &str, id: i32) -> StorageError {
    StorageError::EntityNotFound(format!("{kind} {id}"))
}

impl Draft {
    fn new_device(&mut self, value: &NewDevice, ids: &mut TopologyIds) -> NGResult<i32> {
        let id = ids.take(Table::Device)?;
        if !self.channels.contains_key(&value.channel_id) {
            return Err(missing("channel", value.channel_id).into());
        }
        self.devices.insert(
            id,
            DeviceModel {
                id,
                channel_id: value.channel_id,
                device_name: value.device_name.clone(),
                device_type: value.device_type.clone(),
                driver_config: value.driver_config.clone(),
                status: Status::Enabled,
            },
        );
        Ok(id)
    }

    fn new_point(&mut self, device: i32, value: &NewPoint, ids: &mut TopologyIds) -> NGResult<()> {
        if !self.devices.contains_key(&device) {
            return Err(missing("device", device).into());
        }
        let id = ids.take(Table::Point)?;
        self.points.insert(
            id,
            PointModel {
                id,
                device_id: device,
                name: value.name.clone(),
                key: value.key.clone(),
                r#type: value.r#type.into(),
                data_type: value.data_type.into(),
                access_mode: value.access_mode.into(),
                unit: value.unit.clone(),
                min_value: value.min_value,
                max_value: value.max_value,
                transform_data_type: value.transform_data_type.map(Into::into),
                transform_scale: value.transform_scale,
                transform_offset: value.transform_offset,
                transform_negate: value.transform_negate,
                driver_config: value.driver_config.clone(),
            },
        );
        Ok(())
    }

    pub(super) fn apply(
        mut self,
        change: &ConfigurationChange,
        mut ids: TopologyIds,
    ) -> NGResult<Vec<ChannelTopology>> {
        match change {
            ConfigurationChange::CreateChannel(input) => {
                let mut row =
                    ActiveModel::try_from(input.channel.clone()).map_err(StorageError::database)?;
                let id = ids.take(Table::Channel)?;
                row.id = Set(id);
                self.channels
                    .insert(id, row.try_into_model().map_err(StorageError::database)?);
            }
            ConfigurationChange::UpdateChannel(value) => {
                let row = self
                    .channels
                    .get_mut(&value.id)
                    .ok_or_else(|| missing("channel", value.id))?;
                row.name.clone_from(&value.name);
                row.driver_id = value.driver_id;
                row.collection_type = value.collection_type.into();
                row.period = value.period;
                row.report_type = value.report_type.into();
                row.connection_policy = encoded_connection_policy(&value.connection_policy)
                    .map_err(persistence::policy_error)
                    .map_err(StorageError::database)?;
                row.driver_config.clone_from(&value.driver_config);
            }
            ConfigurationChange::DeleteChannel(id) => {
                self.channels
                    .remove(id)
                    .ok_or_else(|| missing("channel", *id))?;
            }
            ConfigurationChange::SetChannelStatus(value) => {
                self.channels
                    .get_mut(&value.id)
                    .ok_or_else(|| missing("channel", value.id))?
                    .status = value.status.into()
            }
            ConfigurationChange::CreateDevices(values) => {
                for value in values {
                    self.new_device(value, &mut ids)?;
                }
            }
            ConfigurationChange::ImportDevicePoints(groups) => {
                for group in groups {
                    let device = self.new_device(&group.device, &mut ids)?;
                    for value in &group.points {
                        self.new_point(device, value, &mut ids)?;
                    }
                }
            }
            ConfigurationChange::UpdateDevices(values) => {
                for value in values {
                    if !self.channels.contains_key(&value.channel_id) {
                        return Err(missing("channel", value.channel_id).into());
                    }
                    let row = self
                        .devices
                        .get_mut(&value.id)
                        .ok_or_else(|| missing("device", value.id))?;
                    row.channel_id = value.channel_id;
                    row.device_name.clone_from(&value.device_name);
                    row.device_type.clone_from(&value.device_type);
                    if let Some(config) = &value.driver_config {
                        row.driver_config.clone_from(config);
                    }
                }
            }
            ConfigurationChange::DeleteDevices(values) => {
                for id in values {
                    self.devices
                        .remove(id)
                        .ok_or_else(|| missing("device", *id))?;
                }
            }
            ConfigurationChange::SetDeviceStatus(value) => {
                self.devices
                    .get_mut(&value.id)
                    .ok_or_else(|| missing("device", value.id))?
                    .status = value.status.into()
            }
            ConfigurationChange::CreatePoints(values) => {
                for value in values {
                    self.new_point(value.device_id, value, &mut ids)?;
                }
            }
            ConfigurationChange::UpdatePoints(values) => {
                for value in values {
                    if !self.devices.contains_key(&value.device_id) {
                        return Err(missing("device", value.device_id).into());
                    }
                    let row = self
                        .points
                        .get_mut(&value.id)
                        .ok_or_else(|| missing("point", value.id))?;
                    row.device_id = value.device_id;
                    row.name.clone_from(&value.name);
                    row.key.clone_from(&value.key);
                    row.r#type = value.r#type.into();
                    row.data_type = value.data_type.into();
                    row.access_mode = value.access_mode.into();
                    if let Some(unit) = &value.unit {
                        row.unit.clone_from(unit);
                    }
                    if let Some(min) = value.min_value {
                        row.min_value = min;
                    }
                    if let Some(max) = value.max_value {
                        row.max_value = max;
                    }
                    if let Some(kind) = value.transform_data_type {
                        row.transform_data_type = kind.map(Into::into);
                    }
                    if let Some(scale) = value.transform_scale {
                        row.transform_scale = scale;
                    }
                    if let Some(offset) = value.transform_offset {
                        row.transform_offset = offset;
                    }
                    row.transform_negate = value.transform_negate;
                    row.driver_config.clone_from(&value.driver_config);
                }
            }
            ConfigurationChange::DeletePoints(values) => {
                for id in values {
                    self.points
                        .remove(id)
                        .ok_or_else(|| missing("point", *id))?;
                }
            }
            ConfigurationChange::CreateActions(values) => {
                for value in values {
                    if !self.devices.contains_key(&value.device_id) {
                        return Err(missing("device", value.device_id).into());
                    }
                    let id = ids.take(Table::Action)?;
                    self.actions.insert(
                        id,
                        ActionModel {
                            id,
                            device_id: value.device_id,
                            name: value.name.clone(),
                            command: value.command.clone(),
                            inputs: action::Parameters(value.inputs.0.clone()),
                        },
                    );
                }
            }
            ConfigurationChange::UpdateActions(values) => {
                for value in values {
                    if !self.devices.contains_key(&value.device_id) {
                        return Err(missing("device", value.device_id).into());
                    }
                    let row = self
                        .actions
                        .get_mut(&value.id)
                        .ok_or_else(|| missing("action", value.id))?;
                    row.device_id = value.device_id;
                    row.name.clone_from(&value.name);
                    row.command.clone_from(&value.command);
                    row.inputs = action::Parameters(value.inputs.0.clone());
                }
            }
            ConfigurationChange::DeleteActions(values) => {
                for id in values {
                    self.actions
                        .remove(id)
                        .ok_or_else(|| missing("action", *id))?;
                }
            }
        }
        // BTreeMap iteration preserves the canonical numeric ordinal for every entity.
        let mut channels: BTreeMap<_, _> = self
            .channels
            .into_iter()
            .map(|(id, channel)| {
                (
                    id,
                    ChannelTopology {
                        channel,
                        devices: Vec::new(),
                    },
                )
            })
            .collect();
        let mut members: BTreeMap<_, _> = self
            .devices
            .into_iter()
            .map(|(id, row)| (id, (row, Vec::new(), Vec::new())))
            .collect();
        for (_, row) in self.points {
            if let Some(device) = members.get_mut(&row.device_id) {
                device.1.push(row);
            }
        }
        for (_, row) in self.actions {
            if let Some(device) = members.get_mut(&row.device_id) {
                device.2.push(row);
            }
        }
        for (_, member) in members {
            if let Some(topology) = channels.get_mut(&member.0.channel_id) {
                topology.devices.push(member);
            }
        }
        Ok(channels.into_values().collect())
    }
}
