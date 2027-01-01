//! Transactional topology mutations. Runtime activation is deliberately outside this module.

use ng_gateway_models::identity::DeviceId;
pub(crate) mod history;
mod snapshot;

use crate::persistence::{
    action::{Column as ActionColumn, Entity as ActionEntity, Model as ActionModel},
    channel::{Column as ChannelColumn, Entity as ChannelEntity, Model},
    device::{Column, Entity as DeviceEntity, Model as DeviceModel},
    point::{Column as PointColumn, Entity, Model as PointModel},
};
use ng_gateway_domain::{
    domain::configuration::ConfigurationChange,
    enums::common::Status,
    error::{storage::StorageError, NGError, NGResult, StorageResult},
    ports::topology::{ChannelInput, ChannelTopologyInput},
};
use sea_orm::{
    ColumnTrait, ConnectionTrait, DbErr, EntityTrait, QueryFilter, QueryOrder, QuerySelect,
};
use serde::Serialize;
use std::collections::{BTreeMap, BTreeSet};

const ID_PAGE: usize = 256;

/// Resolve only ownership columns. Comparing the sorted primary keys prevents
/// an incomplete batch from silently shrinking the set of publication locks.
async fn owners<E: EntityTrait>(
    db: &impl ConnectionTrait,
    ids: impl Iterator<Item = i32>,
    primary: E::Column,
    parent: E::Column,
    mut accept: impl FnMut(i32, i32) + Send,
) -> StorageResult<()> {
    let mut ids = ids;
    let mut page = Vec::with_capacity(ID_PAGE);
    loop {
        page.clear();
        page.extend(ids.by_ref().take(ID_PAGE));
        if page.is_empty() {
            return Ok(());
        }
        let rows = E::find()
            .select_only()
            .column(primary)
            .column(parent)
            .filter(primary.is_in(page.iter().copied()))
            .order_by_asc(primary)
            .into_tuple::<(i32, i32)>()
            .all(db)
            .await
            .map_err(StorageError::database)?;
        for (offset, key) in page.iter().enumerate() {
            let Some(&(child, owner)) = rows.get(offset).filter(|row| row.0 == *key) else {
                return Err(StorageError::EntityNotFound(format!(
                    "{} {key}",
                    E::default().table_name()
                )));
            };
            accept(child, owner);
        }
        if rows.len() != page.len() {
            return Err(StorageError::database(DbErr::Custom(
                "duplicate configuration owner".into(),
            )));
        }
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
                owners::<Entity>(
                    db,
                    unique_ids(values.iter().map(|v| v.id))?.into_iter(),
                    PointColumn::Id,
                    PointColumn::DeviceId,
                    |_, id| {
                        devices.insert(id);
                    },
                )
                .await?;
            }
            ConfigurationChange::DeletePoints(ids) => {
                owners::<Entity>(
                    db,
                    unique_ids(ids.iter().copied())?.into_iter(),
                    PointColumn::Id,
                    PointColumn::DeviceId,
                    |_, id| {
                        devices.insert(id);
                    },
                )
                .await?;
            }
            ConfigurationChange::CreateActions(values) => {
                devices.extend(values.iter().map(|value| value.device_id));
            }
            ConfigurationChange::UpdateActions(values) => {
                devices.extend(values.iter().map(|value| value.device_id));
                owners::<ActionEntity>(
                    db,
                    unique_ids(values.iter().map(|v| v.id))?.into_iter(),
                    ActionColumn::Id,
                    ActionColumn::DeviceId,
                    |_, id| {
                        devices.insert(id);
                    },
                )
                .await?;
            }
            ConfigurationChange::DeleteActions(ids) => {
                owners::<ActionEntity>(
                    db,
                    unique_ids(ids.iter().copied())?.into_iter(),
                    ActionColumn::Id,
                    ActionColumn::DeviceId,
                    |_, id| {
                        devices.insert(id);
                    },
                )
                .await?;
            }
        }
        owners::<DeviceEntity>(
            db,
            devices.into_iter(),
            Column::Id,
            Column::ChannelId,
            |_, id| {
                channels.insert(id);
            },
        )
        .await?;
        if !channels.is_empty() {
            let keys = channels.iter().copied().collect::<Vec<_>>();
            for page in keys.chunks(ID_PAGE) {
                let rows = ChannelEntity::find()
                    .select_only()
                    .column(ChannelColumn::Id)
                    .filter(ChannelColumn::Id.is_in(page.iter().copied()))
                    .order_by_asc(ChannelColumn::Id)
                    .into_tuple::<i32>()
                    .all(db)
                    .await
                    .map_err(StorageError::database)?;
                if let Some((index, id)) = page
                    .iter()
                    .enumerate()
                    .find(|(i, id)| rows.get(*i) != Some(id))
                {
                    return Err(StorageError::EntityNotFound(format!(
                        "channel {id} at index {index}"
                    )));
                }
            }
        }
        Ok(channels)
    }

    /// Routes must be explicitly detached before deleting a device or moving its channel.
    /// Configuration-only edits retain the declared authority but require fresh verification.
    pub(crate) async fn removed_route_devices<C: ConnectionTrait>(
        change: &ConfigurationChange,
        db: &C,
    ) -> StorageResult<Vec<DeviceId>> {
        let ids = match change {
            ConfigurationChange::DeleteChannel(id) => {
                let mut removed = Vec::new();
                let mut after = 0;
                loop {
                    let page = DeviceEntity::find()
                        .select_only()
                        .column(Column::Id)
                        .filter(Column::ChannelId.eq(*id))
                        .filter(Column::Id.gt(after))
                        .order_by_asc(Column::Id)
                        .limit(ID_PAGE as u64)
                        .into_tuple::<i32>()
                        .all(db)
                        .await
                        .map_err(StorageError::database)?;
                    let Some(last) = page.last() else {
                        break;
                    };
                    after = *last;
                    let done = page.len() < ID_PAGE;
                    removed.extend(page);
                    if done {
                        break;
                    }
                }
                removed
            }
            ConfigurationChange::DeleteDevices(ids) => {
                unique_ids(ids.iter().copied())?.into_iter().collect()
            }
            ConfigurationChange::UpdateDevices(values) => {
                let mut destinations = BTreeMap::new();
                for value in values {
                    if destinations.insert(value.id, value.channel_id).is_some() {
                        return Err(StorageError::database(DbErr::Custom(format!(
                            "duplicate configuration identifier {}",
                            value.id
                        ))));
                    }
                }
                let mut removed = Vec::new();
                owners::<DeviceEntity>(
                    db,
                    destinations.keys().copied(),
                    Column::Id,
                    Column::ChannelId,
                    |id, prior| {
                        if destinations.get(&id) != Some(&prior) {
                            removed.push(id);
                        }
                    },
                )
                .await?;
                removed
            }
            _ => Vec::new(),
        };
        ids.into_iter()
            .map(|id| {
                id.try_into().map_err(|_| {
                    StorageError::database(DbErr::Custom("invalid route device_id".into()))
                })
            })
            .collect()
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
