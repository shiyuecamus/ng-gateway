//! Commit ordinary topology changes and their physical control fences together.

use super::{ChannelConfigurationRepository, SqliteChannelConfiguration};
use crate::{
    configuration_change::{
        finish_transaction, load_channels, ChannelTopology, ConfigurationMutation,
    },
    control_authority::ControlAuthorityRepository,
    persistence::{begin_writer, channel, integer_enum::Status},
};
use async_trait::async_trait;
use ng_gateway_domain::{
    domain::configuration::ConfigurationChange,
    error::{storage::StorageError, NGError, NGResult},
    ports::{
        channel_restoration::PendingRevision,
        configuration_write::{
            CommittedConfiguration, ConfigurationRuntime, ConfigurationWrite, ConfigurationWriter,
        },
        topology::ChannelInput,
    },
};
use sea_orm::DatabaseTransaction;
use std::collections::{BTreeMap, BTreeSet};

#[async_trait]
impl ConfigurationWriter for SqliteChannelConfiguration {
    async fn affected_channels(&self, change: &ConfigurationChange) -> NGResult<BTreeSet<i32>> {
        ConfigurationMutation::affected_channels(change, &self.db)
            .await
            .map_err(NGError::from)
    }

    async fn material_inputs(
        &self,
        change: &ConfigurationChange,
        related: &BTreeSet<i32>,
    ) -> NGResult<BTreeMap<i32, ChannelInput>> {
        let mut channels = load_channels(&self.db, related)
            .await?
            .into_iter()
            .map(|topology| (topology.channel.id, topology.channel))
            .collect::<BTreeMap<_, _>>();
        match change {
            ConfigurationChange::CreateChannel(value) => {
                channels.insert(
                    0,
                    channel::Model {
                        id: 1,
                        driver_id: value.driver_id,
                        name: value.name.clone(),
                        collection_type: value.collection_type.into(),
                        period: value.period,
                        report_type: value.report_type.into(),
                        status: Status::Disabled,
                        connection_policy: serde_json::to_value(&value.connection_policy)?,
                        driver_config: value.driver_config.clone(),
                    },
                );
            }
            ConfigurationChange::UpdateChannel(value) => {
                let row = channels.get_mut(&value.id).ok_or_else(|| {
                    NGError::ConfigurationError("update channel is absent".into())
                })?;
                row.driver_id = value.driver_id;
                row.name.clone_from(&value.name);
                row.collection_type = value.collection_type.into();
                row.period = value.period;
                row.report_type = value.report_type.into();
                row.connection_policy = serde_json::to_value(&value.connection_policy)?;
                row.driver_config.clone_from(&value.driver_config);
            }
            ConfigurationChange::DeleteChannel(id) => {
                channels.remove(id);
            }
            _ => {}
        }
        Ok(channels
            .into_iter()
            .map(|(id, channel)| {
                let topology = ChannelTopology {
                    channel,
                    devices: Vec::new(),
                };
                (id, topology.material_input())
            })
            .collect())
    }

    async fn commit(
        &self,
        input: ConfigurationWrite<'_>,
        runtime: &mut dyn ConfigurationRuntime,
    ) -> NGResult<CommittedConfiguration> {
        let transaction = begin_writer(&self.db).await?;
        let staged = Self::stage_change(&transaction, input, runtime).await;
        if staged.is_err() {
            runtime.discard_validation();
        }
        finish_transaction(transaction, staged).await
    }
}

impl SqliteChannelConfiguration {
    async fn stage_change(
        transaction: &DatabaseTransaction,
        input: ConfigurationWrite<'_>,
        runtime: &mut dyn ConfigurationRuntime,
    ) -> NGResult<CommittedConfiguration> {
        let ConfigurationWrite {
            change,
            original_channels,
            control_capacity,
            receiving,
        } = input;
        // The SQLite fence also covers other aliases of the same physical routes.
        let routes = ControlAuthorityRepository::guard_configuration_channels(
            transaction,
            original_channels,
            receiving,
        )
        .await
        .map_err(|error| error.into_received_configuration_error(receiving))?;
        if ConfigurationMutation::affected_channels(&change, transaction).await?
            != *original_channels
        {
            return Err(NGError::ConfigurationConflict(
                "ownership changed before the transaction snapshot".into(),
            ));
        }
        let removed_routes =
            ConfigurationMutation::removed_route_devices(&change, transaction).await?;
        ControlAuthorityRepository::remove_routes(
            transaction,
            &removed_routes,
            "system:configuration-coordinator",
            "Device route removed by a committed topology change",
            control_capacity,
            receiving,
        )
        .await
        .map_err(|error| error.into_received_configuration_error(receiving))?;
        let mutation = ConfigurationMutation::stage(change, transaction).await?;
        ControlAuthorityRepository::invalidate_changed_configuration_routes(
            transaction,
            &routes,
            "system:configuration-coordinator",
            control_capacity,
            receiving,
        )
        .await
        .map_err(|error| error.into_received_configuration_error(receiving))?;
        let mut affected = original_channels.clone();
        for id in &mutation.created_channels {
            runtime.claim_channel(*id)?;
            affected.insert(*id);
            ChannelConfigurationRepository::insert_initial(transaction, *id).await?;
        }
        let remaining = affected
            .difference(&mutation.deleted_channels)
            .copied()
            .collect::<BTreeSet<_>>();
        // Every staged channel must validate before any desired revision advances.
        for topology in load_channels(transaction, &remaining).await? {
            let created = mutation.created_channels.contains(&topology.channel.id);
            runtime.validate(topology.into(), created)?;
        }
        let mut revisions = Vec::with_capacity(remaining.len());
        for channel_id in remaining {
            let previous = ChannelConfigurationRepository::get(transaction, channel_id)
                .await?
                .ok_or_else(|| {
                    NGError::Error(format!(
                        "configuration state missing for channel {channel_id}"
                    ))
                })?;
            let previous = previous
                .desired_revision_value()
                .map_err(StorageError::database)?;
            let revision = if mutation.created_channels.contains(&channel_id) {
                previous
            } else {
                ChannelConfigurationRepository::advance(transaction, channel_id, previous)
                    .await?
                    .desired_revision_value()
                    .map_err(StorageError::database)?
            };
            revisions.push(PendingRevision {
                channel_id,
                revision,
            });
        }
        runtime.before_commit()?;
        Ok(CommittedConfiguration {
            revisions,
            deleted: mutation.deleted_channels.into_iter().collect(),
            affected: affected.into_iter().collect(),
        })
    }
}
