//! Transactional topology mutations. Runtime activation is deliberately outside this module.

use crate::{
    action::ActionRepository, channel::ChannelRepository, device::DeviceRepository,
    point::PointRepository,
};
use ng_gateway_error::{storage::StorageError, StorageResult};
use ng_gateway_models::{
    domain::{
        action::{NewAction, UpdateAction},
        channel::{ChangeChannelStatus, NewChannel, UpdateChannel},
        device::{ChangeDeviceStatus, NewDevice, UpdateDevice},
        point::{NewPoint, UpdatePoint},
    },
    entities::{action, channel, device, point},
};
use sea_orm::{
    ColumnTrait, ConnectionTrait, EntityTrait, IntoActiveModel, QueryFilter, QuerySelect,
};
use serde::Serialize;
use std::collections::BTreeSet;

/// One existing configuration command, applied only inside the caller's transaction.
#[derive(Debug, Serialize)]
pub enum ConfigurationChange {
    CreateChannel(Box<NewChannel>),
    DeleteChannel(i32),
    SetChannelStatus(ChangeChannelStatus),
    UpdateChannel(Box<UpdateChannel>),
    CreateDevices(Vec<NewDevice>),
    UpdateDevices(Vec<UpdateDevice>),
    DeleteDevices(Vec<i32>),
    SetDeviceStatus(ChangeDeviceStatus),
    CreatePoints(Vec<NewPoint>),
    UpdatePoints(Vec<UpdatePoint>),
    DeletePoints(Vec<i32>),
    CreateActions(Vec<NewAction>),
    UpdateActions(Vec<UpdateAction>),
    DeleteActions(Vec<i32>),
}

impl ConfigurationChange {
    /// Resolve both sides of a move before acquiring runtime activation fences.
    pub async fn affected_channels<C: ConnectionTrait>(
        &self,
        db: &C,
    ) -> StorageResult<BTreeSet<i32>> {
        let mut channels = BTreeSet::new();
        let mut devices = BTreeSet::new();
        match self {
            Self::CreateChannel(_) => {}
            Self::DeleteChannel(id) => {
                channels.insert(*id);
            }
            Self::SetChannelStatus(value) => {
                channels.insert(value.id);
            }
            Self::UpdateChannel(value) => {
                channels.insert(value.id);
            }
            Self::CreateDevices(values) => {
                channels.extend(values.iter().map(|value| value.channel_id));
            }
            Self::UpdateDevices(values) => {
                channels.extend(values.iter().map(|value| value.channel_id));
                devices.extend(values.iter().map(|value| value.id));
            }
            Self::DeleteDevices(ids) => {
                devices.extend(ids.iter().copied());
            }
            Self::SetDeviceStatus(value) => {
                devices.insert(value.id);
            }
            Self::CreatePoints(values) => {
                devices.extend(values.iter().map(|value| value.device_id));
            }
            Self::UpdatePoints(values) => {
                devices.extend(values.iter().map(|value| value.device_id));
                let ids = unique_ids(values.iter().map(|value| value.id))?;
                for id in ids {
                    let row = point::Entity::find_by_id(id)
                        .one(db)
                        .await?
                        .ok_or_else(|| StorageError::EntityNotFound(format!("point {id}")))?;
                    devices.insert(row.device_id);
                }
            }
            Self::DeletePoints(ids) => {
                for id in unique_ids(ids.iter().copied())? {
                    let row = point::Entity::find_by_id(id)
                        .one(db)
                        .await?
                        .ok_or_else(|| StorageError::EntityNotFound(format!("point {id}")))?;
                    devices.insert(row.device_id);
                }
            }
            Self::CreateActions(values) => {
                devices.extend(values.iter().map(|value| value.device_id));
            }
            Self::UpdateActions(values) => {
                devices.extend(values.iter().map(|value| value.device_id));
                for id in unique_ids(values.iter().map(|value| value.id))? {
                    let row = action::Entity::find_by_id(id)
                        .one(db)
                        .await?
                        .ok_or_else(|| StorageError::EntityNotFound(format!("action {id}")))?;
                    devices.insert(row.device_id);
                }
            }
            Self::DeleteActions(ids) => {
                for id in unique_ids(ids.iter().copied())? {
                    let row = action::Entity::find_by_id(id)
                        .one(db)
                        .await?
                        .ok_or_else(|| StorageError::EntityNotFound(format!("action {id}")))?;
                    devices.insert(row.device_id);
                }
            }
        }
        for id in devices {
            let row = device::Entity::find_by_id(id)
                .one(db)
                .await?
                .ok_or_else(|| StorageError::EntityNotFound(format!("device {id}")))?;
            channels.insert(row.channel_id);
        }
        for id in &channels {
            if channel::Entity::find_by_id(*id).one(db).await?.is_none() {
                return Err(StorageError::EntityNotFound(format!("channel {id}")));
            }
        }
        Ok(channels)
    }

    /// Routes must be explicitly detached before deleting a device or moving its channel.
    /// Configuration-only edits retain the declared authority but require fresh verification.
    pub async fn removed_route_devices<C: ConnectionTrait>(
        &self,
        db: &C,
    ) -> StorageResult<Vec<i32>> {
        match self {
            Self::DeleteChannel(id) => Ok(device::Entity::find()
                .filter(device::Column::ChannelId.eq(*id))
                .all(db)
                .await?
                .into_iter()
                .map(|row| row.id)
                .collect()),
            Self::DeleteDevices(ids) => Ok(unique_ids(ids.iter().copied())?.into_iter().collect()),
            Self::UpdateDevices(values) => {
                unique_ids(values.iter().map(|value| value.id))?;
                let mut removed = Vec::new();
                for value in values {
                    let previous = device::Entity::find_by_id(value.id)
                        .one(db)
                        .await?
                        .ok_or_else(|| {
                            StorageError::EntityNotFound(format!("device {}", value.id))
                        })?;
                    if previous.channel_id != value.channel_id {
                        removed.push(value.id);
                    }
                }
                Ok(removed)
            }
            _ => Ok(Vec::new()),
        }
    }

    /// Apply all rows; the caller must validate the resulting topology before committing.
    pub async fn apply(
        self,
        db: &sea_orm::DatabaseTransaction,
    ) -> StorageResult<ConfigurationMutation> {
        let mut mutation = ConfigurationMutation::default();
        match self {
            Self::CreateChannel(value) => {
                let channel = ChannelRepository::create((*value).try_into()?, Some(db)).await?;
                mutation.created_channels.insert(channel.id);
            }
            Self::DeleteChannel(id) => {
                PointRepository::delete_by_channel_id(id, Some(db)).await?;
                ActionRepository::delete_by_channel_id(id, Some(db)).await?;
                DeviceRepository::delete_by_channel_id(id, Some(db)).await?;
                if channel::Entity::delete_by_id(id)
                    .exec(db)
                    .await?
                    .rows_affected
                    != 1
                {
                    return Err(StorageError::EntityNotFound(format!("channel {id}")));
                }
                mutation.deleted_channels.insert(id);
            }
            Self::SetChannelStatus(value) => {
                ChannelRepository::update(value.into_active_model(), Some(db)).await?;
            }
            Self::UpdateChannel(value) => {
                ChannelRepository::update((*value).try_into()?, Some(db)).await?;
            }
            Self::CreateDevices(values) => {
                DeviceRepository::create_many(
                    values
                        .into_iter()
                        .map(|value| value.into_active_model())
                        .collect(),
                    db,
                )
                .await?;
            }
            Self::UpdateDevices(values) => {
                unique_ids(values.iter().map(|value| value.id))?;
                for value in values {
                    DeviceRepository::update(value.into_active_model(), Some(db)).await?;
                }
            }
            Self::DeleteDevices(ids) => {
                let ids: Vec<_> = unique_ids(ids.into_iter())?.into_iter().collect();
                for id in &ids {
                    PointRepository::delete_by_device_id(*id, Some(db)).await?;
                    ActionRepository::delete_by_device_id(*id, Some(db)).await?;
                }
                DeviceRepository::delete_by_ids(ids, Some(db)).await?;
            }
            Self::SetDeviceStatus(value) => {
                DeviceRepository::update(value.into_active_model(), Some(db)).await?;
            }
            Self::CreatePoints(values) => {
                PointRepository::create_many(
                    values
                        .into_iter()
                        .map(|value| value.into_active_model())
                        .collect(),
                    db,
                )
                .await?;
            }
            Self::UpdatePoints(values) => {
                for value in values {
                    PointRepository::update(value.into_active_model(), Some(db)).await?;
                }
            }
            Self::DeletePoints(ids) => {
                PointRepository::delete_by_ids(ids, Some(db)).await?;
            }
            Self::CreateActions(values) => {
                ActionRepository::create_many(
                    values
                        .into_iter()
                        .map(|value| value.into_active_model())
                        .collect(),
                    db,
                )
                .await?;
            }
            Self::UpdateActions(values) => {
                for value in values {
                    ActionRepository::update(value.into_active_model(), Some(db)).await?;
                }
            }
            Self::DeleteActions(ids) => {
                ActionRepository::delete_by_ids(ids, Some(db)).await?;
            }
        }
        Ok(mutation)
    }
}

/// Channel identities created/deleted by this exact transaction.
#[derive(Debug, Default)]
pub struct ConfigurationMutation {
    pub created_channels: BTreeSet<i32>,
    pub deleted_channels: BTreeSet<i32>,
}

fn unique_ids(ids: impl Iterator<Item = i32>) -> StorageResult<BTreeSet<i32>> {
    let mut result = BTreeSet::new();
    for id in ids {
        if !result.insert(id) {
            return Err(StorageError::DBError(sea_orm::DbErr::Custom(format!(
                "duplicate configuration identifier {id}"
            ))));
        }
    }
    Ok(result)
}

/// Load a complete candidate topology from the caller's exact transaction snapshot.
pub async fn load_channels<C: ConnectionTrait>(
    db: &C,
    ids: &BTreeSet<i32>,
) -> StorageResult<Vec<ChannelTopology>> {
    let mut result = Vec::with_capacity(ids.len());
    for id in ids {
        let channel = channel::Entity::find_by_id(*id)
            .one(db)
            .await?
            .ok_or_else(|| StorageError::EntityNotFound(format!("channel {id}")))?;
        let devices = device::Entity::find()
            .filter(device::Column::ChannelId.eq(*id))
            .all(db)
            .await?;
        let mut members = Vec::with_capacity(devices.len());
        for device in devices {
            let points = point::Entity::find()
                .filter(point::Column::DeviceId.eq(device.id))
                .all(db)
                .await?;
            let actions = action::Entity::find()
                .filter(action::Column::DeviceId.eq(device.id))
                .all(db)
                .await?;
            members.push((device, points, actions));
        }
        result.push(ChannelTopology {
            channel,
            devices: members,
        });
    }
    Ok(result)
}

/// Persisted input to strict channel validation; no runtime objects or network resources.
#[derive(Debug, Serialize)]
pub struct ChannelTopology {
    pub channel: channel::Model,
    pub devices: Vec<(device::Model, Vec<point::Model>, Vec<action::Model>)>,
}

/// Enumerate persisted channel identities without loading a global app context.
pub async fn all_channel_ids<C: ConnectionTrait>(db: &C) -> StorageResult<BTreeSet<i32>> {
    Ok(channel::Entity::find()
        .select_only()
        .column(channel::Column::Id)
        .into_tuple::<i32>()
        .all(db)
        .await?
        .into_iter()
        .collect())
}
