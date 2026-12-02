//! Transactional topology mutations. Runtime activation is deliberately outside this module.

use crate::{
    action::ActionRepository,
    device::DeviceRepository,
    persistence::{
        action, channel, device, integer_enum::DataType as StoredDataType, point, policy_error,
    },
    point::PointRepository,
};
use ng_gateway_domain::{
    domain::{
        channel::encoded_connection_policy, configuration::ConfigurationChange,
        import::ImportedDevicePoints,
    },
    enums::common::Status,
    error::{
        storage::{StorageError, TransactionRollbackFailure},
        NGError, NGResult, StorageResult,
    },
    ports::topology::{ChannelInput, ChannelTopologyInput},
};
use sea_orm::{
    ActiveModelTrait, ActiveValue::Set, ColumnTrait, ConnectionTrait, DatabaseTransaction,
    EntityTrait, IntoActiveValue, QueryFilter, QuerySelect,
};
use serde::Serialize;
use std::collections::BTreeSet;

/// Finalize the validated topology transaction while retaining the original operation error.
pub(crate) async fn finish_transaction<T>(
    transaction: DatabaseTransaction,
    outcome: NGResult<T>,
) -> NGResult<T> {
    match outcome {
        Ok(value) => {
            transaction.commit().await.map_err(StorageError::database)?;
            Ok(value)
        }
        Err(primary) => match transaction.rollback().await {
            Ok(()) => Err(primary),
            Err(rollback) => Err(StorageError::TransactionRollback(Box::new(
                TransactionRollbackFailure {
                    primary,
                    rollback: StorageError::database(rollback),
                },
            ))
            .into()),
        },
    }
}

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
                    let row = point::Entity::find_by_id(id)
                        .one(db)
                        .await
                        .map_err(StorageError::database)?
                        .ok_or_else(|| StorageError::EntityNotFound(format!("point {id}")))?;
                    devices.insert(row.device_id);
                }
            }
            ConfigurationChange::DeletePoints(ids) => {
                for id in unique_ids(ids.iter().copied())? {
                    let row = point::Entity::find_by_id(id)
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
                    let row = action::Entity::find_by_id(id)
                        .one(db)
                        .await
                        .map_err(StorageError::database)?
                        .ok_or_else(|| StorageError::EntityNotFound(format!("action {id}")))?;
                    devices.insert(row.device_id);
                }
            }
            ConfigurationChange::DeleteActions(ids) => {
                for id in unique_ids(ids.iter().copied())? {
                    let row = action::Entity::find_by_id(id)
                        .one(db)
                        .await
                        .map_err(StorageError::database)?
                        .ok_or_else(|| StorageError::EntityNotFound(format!("action {id}")))?;
                    devices.insert(row.device_id);
                }
            }
        }
        for id in devices {
            let row = device::Entity::find_by_id(id)
                .one(db)
                .await
                .map_err(StorageError::database)?
                .ok_or_else(|| StorageError::EntityNotFound(format!("device {id}")))?;
            channels.insert(row.channel_id);
        }
        for id in &channels {
            if channel::Entity::find_by_id(*id)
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
            ConfigurationChange::DeleteChannel(id) => Ok(device::Entity::find()
                .filter(device::Column::ChannelId.eq(*id))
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
                    let previous = device::Entity::find_by_id(value.id)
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
        db: &sea_orm::DatabaseTransaction,
    ) -> StorageResult<ConfigurationMutation> {
        let mut mutation = ConfigurationMutation::default();
        match change {
            ConfigurationChange::CreateChannel(value) => {
                let channel: channel::ActiveModel =
                    (*value).try_into().map_err(StorageError::database)?;
                mutation
                    .created_channels
                    .insert(channel.insert(db).await.map_err(StorageError::database)?.id);
            }
            ConfigurationChange::DeleteChannel(id) => {
                PointRepository::delete_by_channel_id(id, db).await?;
                ActionRepository::delete_channel_actions(id, db).await?;
                DeviceRepository::delete_by_channel_id(id, db).await?;
                if channel::Entity::delete_by_id(id)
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
                channel::ActiveModel::from(value)
                    .update(db)
                    .await
                    .map_err(StorageError::database)?;
            }
            ConfigurationChange::UpdateChannel(value) => {
                let connection_policy = encoded_connection_policy(&value.connection_policy)
                    .map_err(policy_error)
                    .map_err(StorageError::database)?;
                channel::ActiveModel {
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
                    values.into_iter().map(device::ActiveModel::from).collect(),
                    db,
                )
                .await?;
            }
            ConfigurationChange::ImportDevicePoints(values) => {
                for ImportedDevicePoints { device, points } in values {
                    let device = device::ActiveModel::from(device)
                        .insert(db)
                        .await
                        .map_err(StorageError::database)?;
                    PointRepository::create_many(
                        points
                            .into_iter()
                            .map(|mut point| {
                                point.device_id = device.id;
                                point::ActiveModel::from(point)
                            })
                            .collect(),
                        db,
                    )
                    .await?;
                }
            }
            ConfigurationChange::UpdateDevices(values) => {
                unique_ids(values.iter().map(|value| value.id))?;
                for value in values {
                    device::ActiveModel {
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
                device::ActiveModel::from(value)
                    .update(db)
                    .await
                    .map_err(StorageError::database)?;
            }
            ConfigurationChange::CreatePoints(values) => {
                PointRepository::create_many(
                    values.into_iter().map(point::ActiveModel::from).collect(),
                    db,
                )
                .await?;
            }
            ConfigurationChange::UpdatePoints(values) => {
                for value in values {
                    point::ActiveModel {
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
                        .map(|value| action::ActiveModel {
                            device_id: Set(value.device_id),
                            name: Set(value.name),
                            command: Set(value.command),
                            inputs: Set(action::Parameters(value.inputs.0)),
                            ..Default::default()
                        })
                        .collect(),
                    db,
                )
                .await?;
            }
            ConfigurationChange::UpdateActions(values) => {
                for value in values {
                    action::ActiveModel {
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
            return Err(StorageError::database(sea_orm::DbErr::Custom(format!(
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
) -> StorageResult<Vec<ChannelTopology>> {
    let mut result = Vec::with_capacity(ids.len());
    for id in ids {
        let channel = channel::Entity::find_by_id(*id)
            .one(db)
            .await
            .map_err(StorageError::database)?
            .ok_or_else(|| StorageError::EntityNotFound(format!("channel {id}")))?;
        let devices = device::Entity::find()
            .filter(device::Column::ChannelId.eq(*id))
            .all(db)
            .await
            .map_err(StorageError::database)?;
        let mut members = Vec::with_capacity(devices.len());
        for device in devices {
            let points = point::Entity::find()
                .filter(point::Column::DeviceId.eq(device.id))
                .all(db)
                .await
                .map_err(StorageError::database)?;
            let actions = action::Entity::find()
                .filter(action::Column::DeviceId.eq(device.id))
                .all(db)
                .await
                .map_err(StorageError::database)?;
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
pub(crate) struct ChannelTopology {
    pub(crate) channel: channel::Model,
    pub(crate) devices: Vec<(device::Model, Vec<point::Model>, Vec<action::Model>)>,
}

impl ChannelTopology {
    /// Consume the channel configuration needed for material compilation.
    pub(crate) fn material_input(self) -> ChannelInput {
        channel_input(self.channel)
    }
}

fn channel_input(channel: channel::Model) -> ChannelInput {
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

/// Enumerate persisted channel identities without loading a global app context.
pub(crate) async fn all_channel_ids<C: ConnectionTrait>(db: &C) -> StorageResult<BTreeSet<i32>> {
    Ok(channel::Entity::find()
        .select_only()
        .column(channel::Column::Id)
        .into_tuple::<i32>()
        .all(db)
        .await
        .map_err(StorageError::database)?
        .into_iter()
        .collect())
}
