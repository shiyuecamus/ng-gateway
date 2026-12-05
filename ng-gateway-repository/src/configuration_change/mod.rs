//! Transactional topology mutations. Runtime activation is deliberately outside this module.

mod snapshot;

use crate::{
    action::ActionRepository,
    channel_configuration::identifiers::{Table, TopologyIds},
    device::DeviceRepository,
    persistence::{
        action::{
            self, ActiveModel as ActionActiveModel, Entity as ActionEntity, Model as ActionModel,
        },
        channel::{ActiveModel, Entity as ChannelEntity, Model},
        device::{
            ActiveModel as DeviceActiveModel, Column, Entity as DeviceEntity, Model as DeviceModel,
        },
        integer_enum::DataType as StoredDataType,
        point::{ActiveModel as PointActiveModel, Entity, Model as PointModel},
        policy_error,
    },
    point::PointRepository,
};
use ng_gateway_domain::{
    domain::{
        channel::encoded_connection_policy, configuration::ConfigurationChange,
        import::ImportedDevicePoints,
    },
    enums::common::Status,
    error::{storage::StorageError, NGError, NGResult, StorageResult},
    ports::topology::{ChannelInput, ChannelTopologyInput},
};
use sea_orm::{
    ActiveModelTrait, ActiveValue::Set, ColumnTrait, ConnectionTrait, DatabaseTransaction, DbErr,
    EntityTrait, IntoActiveValue, QueryFilter,
};
use serde::Serialize;
use std::collections::BTreeSet;

impl ConfigurationMutation {
    /// Resolve both sides of a move before acquiring runtime activation fences.
    pub(crate) async fn affected_channels<C: ConnectionTrait>(
        change: &ConfigurationChange,
        db: &C,
    ) -> StorageResult<BTreeSet<i32>> {
        let mut channels = BTreeSet::new();
        let mut devices = BTreeSet::new();
        match change {
            ConfigurationChange::CreateChannel(_) => {}
            ConfigurationChange::DeleteChannel(id) => {
                channels.insert(*id);
            }
            ConfigurationChange::SetChannelStatus(value) => {
                channels.insert(value.id);
            }
            ConfigurationChange::UpdateChannel(value) => {
                channels.insert(value.id);
            }
            ConfigurationChange::CreateDevices(values) => {
                channels.extend(values.iter().map(|value| value.channel_id));
            }
            ConfigurationChange::ImportDevicePoints(values) => {
                channels.extend(values.iter().map(|value| value.device.channel_id));
            }
            ConfigurationChange::UpdateDevices(values) => {
                channels.extend(values.iter().map(|value| value.channel_id));
                devices.extend(values.iter().map(|value| value.id));
            }
            ConfigurationChange::DeleteDevices(ids) => {
                devices.extend(ids.iter().copied());
            }
            ConfigurationChange::SetDeviceStatus(value) => {
                devices.insert(value.id);
            }
            ConfigurationChange::CreatePoints(values) => {
                devices.extend(values.iter().map(|value| value.device_id));
            }
            ConfigurationChange::UpdatePoints(values) => {
                devices.extend(values.iter().map(|value| value.device_id));
                let ids = unique_ids(values.iter().map(|value| value.id))?;
                for id in ids {
                    let row = Entity::find_by_id(id)
                        .one(db)
                        .await
                        .map_err(StorageError::database)?
                        .ok_or_else(|| StorageError::EntityNotFound(format!("point {id}")))?;
                    devices.insert(row.device_id);
                }
            }
            ConfigurationChange::DeletePoints(ids) => {
                for id in unique_ids(ids.iter().copied())? {
                    let row = Entity::find_by_id(id)
                        .one(db)
                        .await
                        .map_err(StorageError::database)?
                        .ok_or_else(|| StorageError::EntityNotFound(format!("point {id}")))?;
                    devices.insert(row.device_id);
                }
            }
            ConfigurationChange::CreateActions(values) => {
                devices.extend(values.iter().map(|value| value.device_id));
            }
            ConfigurationChange::UpdateActions(values) => {
                devices.extend(values.iter().map(|value| value.device_id));
                for id in unique_ids(values.iter().map(|value| value.id))? {
                    let row = ActionEntity::find_by_id(id)
                        .one(db)
                        .await
                        .map_err(StorageError::database)?
                        .ok_or_else(|| StorageError::EntityNotFound(format!("action {id}")))?;
                    devices.insert(row.device_id);
                }
            }
            ConfigurationChange::DeleteActions(ids) => {
                for id in unique_ids(ids.iter().copied())? {
                    let row = ActionEntity::find_by_id(id)
                        .one(db)
                        .await
                        .map_err(StorageError::database)?
                        .ok_or_else(|| StorageError::EntityNotFound(format!("action {id}")))?;
                    devices.insert(row.device_id);
                }
            }
        }
        for id in devices {
            let row = DeviceEntity::find_by_id(id)
                .one(db)
                .await
                .map_err(StorageError::database)?
                .ok_or_else(|| StorageError::EntityNotFound(format!("device {id}")))?;
            channels.insert(row.channel_id);
        }
        for id in &channels {
            if ChannelEntity::find_by_id(*id)
                .one(db)
                .await
                .map_err(StorageError::database)?
                .is_none()
            {
                return Err(StorageError::EntityNotFound(format!("channel {id}")));
            }
        }
        Ok(channels)
    }

    /// Routes must be explicitly detached before deleting a device or moving its channel.
    /// Configuration-only edits retain the declared authority but require fresh verification.
    pub(crate) async fn removed_route_devices<C: ConnectionTrait>(
        change: &ConfigurationChange,
        db: &C,
    ) -> StorageResult<Vec<i32>> {
        match change {
            ConfigurationChange::DeleteChannel(id) => Ok(DeviceEntity::find()
                .filter(Column::ChannelId.eq(*id))
                .all(db)
                .await
                .map_err(StorageError::database)?
                .into_iter()
                .map(|row| row.id)
                .collect()),
            ConfigurationChange::DeleteDevices(ids) => {
                Ok(unique_ids(ids.iter().copied())?.into_iter().collect())
            }
            ConfigurationChange::UpdateDevices(values) => {
                unique_ids(values.iter().map(|value| value.id))?;
                let mut removed = Vec::new();
                for value in values {
                    let previous = DeviceEntity::find_by_id(value.id)
                        .one(db)
                        .await
                        .map_err(StorageError::database)?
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
    pub(crate) async fn stage(
        change: ConfigurationChange,
        db: &DatabaseTransaction,
        mut identifiers: TopologyIds,
    ) -> StorageResult<ConfigurationMutation> {
        let mut mutation = ConfigurationMutation::default();
        match change {
            ConfigurationChange::CreateChannel(value) => {
                let mut channel: ActiveModel =
                    value.channel.try_into().map_err(StorageError::database)?;
                channel.id = Set(identifiers.take(Table::Channel)?);
                mutation
                    .created_channels
                    .insert(channel.insert(db).await.map_err(StorageError::database)?.id);
            }
            ConfigurationChange::DeleteChannel(id) => {
                PointRepository::delete_by_channel_id(id, db).await?;
                ActionRepository::delete_channel_actions(id, db).await?;
                DeviceRepository::delete_by_channel_id(id, db).await?;
                if ChannelEntity::delete_by_id(id)
                    .exec(db)
                    .await
                    .map_err(StorageError::database)?
                    .rows_affected
                    != 1
                {
                    return Err(StorageError::EntityNotFound(format!("channel {id}")));
                }
                mutation.deleted_channels.insert(id);
            }
            ConfigurationChange::SetChannelStatus(value) => {
                ActiveModel::from(value)
                    .update(db)
                    .await
                    .map_err(StorageError::database)?;
            }
            ConfigurationChange::UpdateChannel(value) => {
                let connection_policy = encoded_connection_policy(&value.connection_policy)
                    .map_err(policy_error)
                    .map_err(StorageError::database)?;
                ActiveModel {
                    id: Set(value.id),
                    name: Set(value.name),
                    driver_id: Set(value.driver_id),
                    collection_type: Set(value.collection_type.into()),
                    period: Set(value.period),
                    report_type: Set(value.report_type.into()),
                    connection_policy: Set(connection_policy),
                    driver_config: Set(value.driver_config),
                    ..Default::default()
                }
                .update(db)
                .await
                .map_err(StorageError::database)?;
            }
            ConfigurationChange::CreateDevices(values) => {
                DeviceRepository::create_many(
                    values
                        .into_iter()
                        .map(|value| {
                            let mut row = DeviceActiveModel::from(value);
                            row.id = Set(identifiers.take(Table::Device)?);
                            Ok(row)
                        })
                        .collect::<StorageResult<Vec<_>>>()?,
                    db,
                )
                .await?;
            }
            ConfigurationChange::ImportDevicePoints(values) => {
                for ImportedDevicePoints { device, points } in values {
                    let mut created = DeviceActiveModel::from(device);
                    created.id = Set(identifiers.take(Table::Device)?);
                    let device = created.insert(db).await.map_err(StorageError::database)?;
                    PointRepository::create_many(
                        points
                            .into_iter()
                            .map(|mut point| {
                                point.device_id = device.id;
                                let mut row = PointActiveModel::from(point);
                                row.id = Set(identifiers.take(Table::Point)?);
                                Ok(row)
                            })
                            .collect::<StorageResult<Vec<_>>>()?,
                        db,
                    )
                    .await?;
                }
            }
            ConfigurationChange::UpdateDevices(values) => {
                unique_ids(values.iter().map(|value| value.id))?;
                for value in values {
                    DeviceActiveModel {
                        id: Set(value.id),
                        channel_id: Set(value.channel_id),
                        device_name: Set(value.device_name),
                        device_type: Set(value.device_type),
                        driver_config: value.driver_config.into_active_value(),
                        ..Default::default()
                    }
                    .update(db)
                    .await
                    .map_err(StorageError::database)?;
                }
            }
            ConfigurationChange::DeleteDevices(ids) => {
                let ids: Vec<_> = unique_ids(ids.into_iter())?.into_iter().collect();
                for id in &ids {
                    PointRepository::delete_by_device_id(*id, db).await?;
                    ActionRepository::delete_device_actions(*id, db).await?;
                }
                DeviceRepository::delete_by_ids(ids, db).await?;
            }
            ConfigurationChange::SetDeviceStatus(value) => {
                DeviceActiveModel::from(value)
                    .update(db)
                    .await
                    .map_err(StorageError::database)?;
            }
            ConfigurationChange::CreatePoints(values) => {
                PointRepository::create_many(
                    values
                        .into_iter()
                        .map(|value| {
                            let mut row = PointActiveModel::from(value);
                            row.id = Set(identifiers.take(Table::Point)?);
                            Ok(row)
                        })
                        .collect::<StorageResult<Vec<_>>>()?,
                    db,
                )
                .await?;
            }
            ConfigurationChange::UpdatePoints(values) => {
                for value in values {
                    PointActiveModel {
                        id: Set(value.id),
                        device_id: Set(value.device_id),
                        name: Set(value.name),
                        key: Set(value.key),
                        r#type: Set(value.r#type.into()),
                        data_type: Set(value.data_type.into()),
                        access_mode: Set(value.access_mode.into()),
                        unit: value.unit.into_active_value(),
                        min_value: value.min_value.into_active_value(),
                        max_value: value.max_value.into_active_value(),
                        transform_data_type: value
                            .transform_data_type
                            .map(|kind| kind.map(StoredDataType::from))
                            .into_active_value(),
                        transform_scale: value.transform_scale.into_active_value(),
                        transform_offset: value.transform_offset.into_active_value(),
                        transform_negate: Set(value.transform_negate),
                        driver_config: Set(value.driver_config),
                    }
                    .update(db)
                    .await
                    .map_err(StorageError::database)?;
                }
            }
            ConfigurationChange::DeletePoints(ids) => {
                PointRepository::delete_by_ids(ids, db).await?;
            }
            ConfigurationChange::CreateActions(values) => {
                ActionRepository::create_many(
                    values
                        .into_iter()
                        .map(|value| {
                            Ok(ActionActiveModel {
                                id: Set(identifiers.take(Table::Action)?),
                                device_id: Set(value.device_id),
                                name: Set(value.name),
                                command: Set(value.command),
                                inputs: Set(action::Parameters(value.inputs.0)),
                            })
                        })
                        .collect::<StorageResult<Vec<_>>>()?,
                    db,
                )
                .await?;
            }
            ConfigurationChange::UpdateActions(values) => {
                for value in values {
                    ActionActiveModel {
                        id: Set(value.id),
                        device_id: Set(value.device_id),
                        name: Set(value.name),
                        command: Set(value.command),
                        inputs: Set(action::Parameters(value.inputs.0)),
                    }
                    .update(db)
                    .await
                    .map_err(StorageError::database)?;
                }
            }
            ConfigurationChange::DeleteActions(ids) => {
                ActionRepository::delete_ids(ids, db).await?;
            }
        }
        Ok(mutation)
    }
}

/// Channel identities created/deleted by this exact transaction.
#[derive(Debug, Default)]
pub(crate) struct ConfigurationMutation {
    pub created_channels: BTreeSet<i32>,
    pub deleted_channels: BTreeSet<i32>,
}

fn unique_ids(ids: impl Iterator<Item = i32>) -> StorageResult<BTreeSet<i32>> {
    let mut result = BTreeSet::new();
    for id in ids {
        if !result.insert(id) {
            return Err(StorageError::database(DbErr::Custom(format!(
                "duplicate configuration identifier {id}"
            ))));
        }
    }
    Ok(result)
}

/// Load a complete candidate topology from the caller's exact transaction snapshot.
pub(crate) async fn load_channels<C: ConnectionTrait>(
    db: &C,
    ids: &BTreeSet<i32>,
) -> NGResult<Vec<ChannelTopology>> {
    let mut result = Vec::with_capacity(ids.len());
    for id in ids {
        result.push(ChannelTopology::load(db, *id).await?);
    }
    Ok(result)
}

/// Persisted input to strict channel validation; no runtime objects or network resources.
#[derive(Debug, Serialize)]
pub(crate) struct ChannelTopology {
    pub(crate) channel: Model,
    pub(crate) devices: Vec<(DeviceModel, Vec<PointModel>, Vec<ActionModel>)>,
}

pub(crate) fn channel_input(channel: Model) -> ChannelInput {
    ChannelInput {
        channel_id: channel.id,
        driver_id: channel.driver_id,
        status: Status::from(channel.status).into(),
        model: channel
            .try_into()
            .map_err(StorageError::database)
            .map_err(NGError::from),
    }
}

impl From<ChannelTopology> for ChannelTopologyInput {
    fn from(value: ChannelTopology) -> Self {
        Self {
            channel: channel_input(value.channel),
            devices: value
                .devices
                .into_iter()
                .map(|(device, points, actions)| {
                    (
                        device.into(),
                        points.into_iter().map(Into::into).collect(),
                        actions.into_iter().map(Into::into).collect(),
                    )
                })
                .collect(),
        }
    }
}
