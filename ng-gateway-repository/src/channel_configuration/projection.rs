//! Project the candidate on the exact read snapshot, outside the physical SQL writer.

use super::identifiers::{Table, TopologyIds};
use crate::{
    configuration_change::{ChannelTopology, ConfigurationMutation},
    persistence::{
        action::{self, Model as ActionModel},
        channel::{ActiveModel, Entity as ChannelEntity, Model},
        device::Model as DeviceModel,
        integer_enum::Status,
        point::Model as PointModel,
        topology::{self, Batch, Edit, Members},
    },
};
use ng_gateway_domain::{
    domain::{configuration::ConfigurationChange, device::NewDevice, point::NewPoint},
    error::{storage::StorageError, NGResult},
};
use sea_orm::{ActiveValue::Set, EntityTrait, IntoActiveModel, TryIntoModel};
use std::{collections::BTreeMap, mem};

/// Index only the channels fenced by the configuration coordinator. Moving rows
/// keeps old/source and new/destination projections consistent within this draft.
pub(crate) struct Draft {
    changes: Changes,
    channels: BTreeMap<i32, Model>,
    devices: BTreeMap<i32, DeviceModel>,
    points: BTreeMap<i32, PointModel>,
    actions: BTreeMap<i32, ActionModel>,
}

impl From<Vec<ChannelTopology>> for Draft {
    fn from(topologies: Vec<ChannelTopology>) -> Self {
        let mut draft = Self {
            changes: Changes::default(),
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
        let device = DeviceModel {
            id,
            channel_id: value.channel_id,
            device_name: value.device_name.clone(),
            device_type: value.device_type.clone(),
            driver_config: value.driver_config.clone(),
            status: Status::Enabled,
        };
        self.changes.members.devices.push(device.clone());
        self.devices.insert(id, device);
        Ok(id)
    }

    fn new_point(&mut self, device: i32, value: &NewPoint, ids: &mut TopologyIds) -> NGResult<()> {
        if !self.devices.contains_key(&device) {
            return Err(missing("device", device).into());
        }
        let id = ids.take(Table::Point)?;
        let point = PointModel {
            id,
            device_id: device,
            name: value.name.clone(),
            key: value.key.clone(),
            r#type: value.r#type.into(),
            data_type: value.data_type.into(),
            access_mode: value.access_mode.into(),
            unit: value.unit.clone(),
            min_value: value.min_value.map(Into::into),
            max_value: value.max_value.map(Into::into),
            transform_data_type: value.transform_data_type.map(Into::into),
            transform_scale: value.transform_scale,
            transform_offset: value.transform_offset,
            transform_negate: value.transform_negate,
            driver_config: value.driver_config.clone(),
        };
        self.changes.members.added.push(point.clone());
        self.points.insert(id, point);
        Ok(())
    }

    pub(crate) fn apply(
        mut self,
        change: &ConfigurationChange,
        mut ids: TopologyIds,
    ) -> NGResult<(Vec<ChannelTopology>, Changes)> {
        match change {
            ConfigurationChange::CreateChannel(input) => {
                let mut row =
                    ActiveModel::try_from((**input).clone()).map_err(StorageError::database)?;
                let id = ids.take(Table::Channel)?;
                row.id = Set(id);
                let row = row.try_into_model().map_err(StorageError::database)?;
                self.changes.channel = Some(ChannelWrite::Create(row.clone()));
                self.channels.insert(id, row);
            }
            ConfigurationChange::UpdateChannel(value) => {
                let row = self
                    .channels
                    .get_mut(&value.id)
                    .ok_or_else(|| missing("channel", value.id))?;
                let mut next = row.clone();
                next.project_update(value)?;
                let prior = mem::replace(row, next);
                self.changes.channel = Some(ChannelWrite::Edit(row.clone().edit(&prior)));
            }
            ConfigurationChange::DeleteChannel(id) => {
                self.changes.channel = Some(ChannelWrite::Delete(*id));
                self.channels
                    .remove(id)
                    .ok_or_else(|| missing("channel", *id))?;
            }
            ConfigurationChange::SetChannelStatus(value) => {
                let row = self
                    .channels
                    .get_mut(&value.id)
                    .ok_or_else(|| missing("channel", value.id))?;
                let prior = row.clone();
                row.status = value.status.into();
                self.changes.channel = Some(ChannelWrite::Edit(row.clone().edit(&prior)));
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
                    let prior = row.clone();
                    row.channel_id = value.channel_id;
                    row.device_name.clone_from(&value.device_name);
                    row.device_type.clone_from(&value.device_type);
                    if let Some(config) = &value.driver_config {
                        row.driver_config.clone_from(config);
                    }
                    self.changes
                        .members
                        .edited_devices
                        .push(row.clone().edit(&prior));
                }
            }
            ConfigurationChange::DeleteDevices(values) => {
                for id in values {
                    self.changes.members.removed_devices.push(*id);
                    self.devices
                        .remove(id)
                        .ok_or_else(|| missing("device", *id))?;
                }
            }
            ConfigurationChange::SetDeviceStatus(value) => {
                let row = self
                    .devices
                    .get_mut(&value.id)
                    .ok_or_else(|| missing("device", value.id))?;
                let prior = row.clone();
                row.status = value.status.into();
                self.changes
                    .members
                    .edited_devices
                    .push(row.clone().edit(&prior));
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
                    let prior = row.clone();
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
                        row.min_value = min.map(Into::into);
                    }
                    if let Some(max) = value.max_value {
                        row.max_value = max.map(Into::into);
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
                    self.changes.members.edited.push(row.clone().edit(&prior));
                }
            }
            ConfigurationChange::DeletePoints(values) => {
                for id in values {
                    self.changes.members.removed.push(*id);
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
                    let action = ActionModel {
                        id,
                        device_id: value.device_id,
                        name: value.name.clone(),
                        command: value.command.clone(),
                        inputs: action::Parameters(value.inputs.0.clone()),
                        target: action::Target(value.target.clone()),
                    };
                    self.changes.members.actions.push(action.clone());
                    self.actions.insert(id, action);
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
                    let prior = row.clone();
                    row.device_id = value.device_id;
                    row.name.clone_from(&value.name);
                    row.command.clone_from(&value.command);
                    row.inputs = action::Parameters(value.inputs.0.clone());
                    row.target = action::Target(value.target.clone());
                    self.changes
                        .members
                        .edited_actions
                        .push(row.clone().edit(&prior));
                }
            }
            ConfigurationChange::DeleteActions(values) => {
                for id in values {
                    self.changes.members.removed_actions.push(*id);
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
        Ok((channels.into_values().collect(), self.changes))
    }
}

enum ChannelWrite {
    Create(Model),
    Edit(Edit<Model>),
    Delete(i32),
}

/// Only this immutable projection, never a second interpretation of input
/// defaults or patches, can supply values to the committing transaction.
#[derive(Default)]
pub(crate) struct Changes {
    channel: Option<ChannelWrite>,
    members: Members,
}

impl Changes {
    pub(crate) async fn write(self, batch: &Batch<'_>) -> NGResult<ConfigurationMutation> {
        let mut mutation = ConfigurationMutation::default();
        match self.channel {
            Some(ChannelWrite::Create(row)) => {
                let id = row.id;
                ChannelEntity::insert(row.into_active_model())
                    .exec_without_returning(batch.db)
                    .await
                    .map_err(StorageError::database)
                    .and_then(|affected| topology::footprint("channel", 1, affected))?;
                mutation.created_channels.insert(id);
            }
            Some(ChannelWrite::Edit(row)) => {
                batch
                    .update("channel", vec![row], Edit::<Model>::active)
                    .await?;
            }
            Some(ChannelWrite::Delete(id)) => {
                batch.remove_channel_children(id).await?;
                let result = ChannelEntity::delete_by_id(id)
                    .exec(batch.db)
                    .await
                    .map_err(StorageError::database)?;
                if result.rows_affected != 1 {
                    return Err(missing("channel", id).into());
                }
                mutation.deleted_channels.insert(id);
            }
            None => {}
        }
        self.members.write(batch).await?;
        Ok(mutation)
    }
}
