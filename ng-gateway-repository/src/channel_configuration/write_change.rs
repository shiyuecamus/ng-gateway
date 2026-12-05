//! Commit ordinary topology changes and their physical control fences together.

use super::{
    identifiers::{Table, TopologyIds},
    projection::Draft,
    ChannelConfigurationRepository, SqliteChannelConfiguration,
};
use crate::{
    auth_identity::AuthIdentityRepository,
    configuration_change::{self, load_channels, ChannelTopology, ConfigurationMutation},
    control_authority::ControlAuthorityRepository,
    persistence::{begin_writer, channel::Model},
    writer::{WriteAdmission, WriteClass, WriteCommand, WriteCommit},
};
use async_trait::async_trait;
use ng_gateway_domain::{
    domain::{configuration::ConfigurationChange, control::ControlCapacity},
    error::{
        storage::{StorageError, WriterError},
        NGError, NGResult,
    },
    json_bound,
    ports::{
        channel_restoration::PendingRevision,
        configuration_write::{
            CommittedConfiguration, ConfigurationCommitAuthority, ConfigurationRuntime,
            ConfigurationWrite, ConfigurationWriter,
        },
        topology::ChannelInput,
    },
};
use ng_gateway_runtime::{
    admission::{ByteLease, DataLease},
    allocation::Shared,
};
use sea_orm::{DatabaseConnection, DatabaseTransaction, TransactionTrait};
use serde_json::Value;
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
        let read = self.db.begin().await.map_err(StorageError::database)?;
        if let ConfigurationChange::CreateChannel(creation) = change {
            AuthIdentityRepository::validate_session(
                &read,
                creation.authority.session,
                creation.authority.policy_revision,
            )
            .await?;
        }
        let mut channels = BTreeMap::new();
        for id in related {
            channels.insert(*id, ChannelTopology::channel(&read, *id).await?);
        }
        read.commit().await.map_err(StorageError::database)?;
        match change {
            ConfigurationChange::CreateChannel(value) => {
                let value = &value.channel;
                channels.insert(
                    0,
                    Model {
                        id: 1,
                        driver_id: value.driver_id,
                        name: value.name.clone(),
                        collection_type: value.collection_type.into(),
                        period: value.period,
                        report_type: value.report_type.into(),
                        status: value.status.into(),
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
            .map(|(id, channel)| (id, configuration_change::channel_input(channel)))
            .collect())
    }

    async fn commit(
        &self,
        input: ConfigurationWrite<'_>,
        runtime: &mut dyn ConfigurationRuntime,
    ) -> NGResult<CommittedConfiguration> {
        let ConfigurationWrite {
            change,
            original_channels,
            control_capacity,
            receiving,
        } = input;
        let authority = runtime.commit_authority();
        authority.check()?;
        let maximum_work = self.writer.application_work_limit();
        let payload = change
            .retained_input(maximum_work)
            .map_err(|_| WriterError::TooLarge)?;
        // Each retained node carries smaller key/value slots than the pinned native JSON B-tree.
        const {
            assert!(size_of::<(i32, (u64, [u8; 32]))>() <= size_of::<(String, Value)>());
        }
        let original_nodes = json_bound::map_bound(original_channels.len())
            .map_err(|_| WriterError::TooLarge)?
            .retained;
        let candidate_count = original_channels
            .len()
            .checked_add(usize::from(matches!(
                &change,
                ConfigurationChange::CreateChannel(_)
            )))
            .ok_or(WriterError::TooLarge)?;
        let candidate_nodes = json_bound::map_bound(candidate_count)
            .map_err(|_| WriterError::TooLarge)?
            .retained;
        let proof_bytes = original_nodes
            .checked_mul(2)
            .and_then(|n| n.checked_add(candidate_nodes))
            .ok_or(WriterError::TooLarge)?;
        let bytes = payload
            .bytes
            .checked_add(proof_bytes)
            .ok_or(WriterError::TooLarge)?;
        if bytes > self.writer.application_byte_limit() {
            return Err(WriterError::TooLarge.into());
        }
        let credit = self.writer.retain_input(
            proof_bytes
                .checked_add(payload.bytes.saturating_sub(receiving.bytes()))
                .ok_or(WriterError::TooLarge)?,
        )?;
        let mut work = payload.work.checked_add(1).ok_or(WriterError::TooLarge)?;
        let ids = TopologyIds::reserve(&self.writer, &change, authority.request.deadline()).await?;
        let created = if matches!(change, ConfigurationChange::CreateChannel(_)) {
            let mut reserved = ids;
            let id = reserved.take(Table::Channel)?;
            runtime.claim_channel(id)?;
            Some(id)
        } else {
            None
        };
        let read = self.db.begin().await.map_err(StorageError::database)?;
        let prior = load_channels(&read, original_channels).await?;
        let mut before = BTreeMap::new();
        // The digest streams at most one bounded SQLite page. Its CPU work is metered
        // per row or per KiB, whichever dominates, independently of queue-retained bytes.
        let byte_limit = maximum_work.saturating_mul(1024);
        for topology in &prior {
            let id = topology.channel.id;
            let state = ChannelConfigurationRepository::get(&read, id)
                .await?
                .ok_or_else(|| {
                    NGError::ConfigurationConflict("configuration revision disappeared".into())
                })?;
            let (digest, scanned, rows) = topology.fingerprint(byte_limit)?;
            work = work
                .checked_add(rows.max(scanned.div_ceil(1024)))
                .filter(|n| *n <= maximum_work)
                .ok_or(WriterError::TooLarge)?;
            before.insert(
                id,
                (
                    state
                        .desired_revision_value()
                        .map_err(StorageError::database)?,
                    digest,
                ),
            );
        }
        read.commit().await.map_err(StorageError::database)?;
        let draft = Draft::from(prior).apply(&change, ids)?;
        let mut after = BTreeMap::new();
        let preparation: NGResult<()> = (|| {
            for topology in draft {
                let id = topology.channel.id;
                let (fingerprint, bytes, rows) = topology.fingerprint(byte_limit)?;
                work = work
                    .checked_add(rows.max(bytes.div_ceil(1024)))
                    .filter(|n| *n <= maximum_work)
                    .ok_or(WriterError::TooLarge)?;
                after.insert(id, fingerprint);
                runtime.validate(topology.into(), created == Some(id))?;
            }
            runtime.before_commit()
        })();
        if let Err(error) = preparation {
            runtime.discard_validation();
            return Err(error);
        }
        let admission = WriteAdmission {
            class: WriteClass::Application,
            bytes,
            work,
            deadline: authority.request.deadline(),
        };
        let result = self
            .writer
            .submit(admission, || {
                Ok(CommitChange {
                    change,
                    original_channels: original_channels.clone(),
                    receiving: receiving.clone(),
                    control_capacity: *control_capacity,
                    ids,
                    before,
                    after,
                    byte_limit,
                    authority,
                    _credit: credit,
                })
            })
            .await;
        if result
            .as_ref()
            .is_err_and(|error| error.unconfirmed_write().is_none())
        {
            runtime.discard_validation();
        }
        result
    }
}

/// Commit only the immutable candidate accepted by the original configuration owner.
struct CommitChange {
    change: ConfigurationChange,
    original_channels: BTreeSet<i32>,
    control_capacity: ControlCapacity,
    receiving: Shared<DataLease>,
    ids: TopologyIds,
    before: BTreeMap<i32, (u64, [u8; 32])>,
    after: BTreeMap<i32, [u8; 32]>,
    byte_limit: usize,
    authority: ConfigurationCommitAuthority,
    _credit: ByteLease,
}

#[async_trait]
impl WriteCommand for CommitChange {
    type Output = CommittedConfiguration;
    type Error = NGError;
    async fn execute(
        self,
        db: &DatabaseConnection,
        commit: WriteCommit,
    ) -> NGResult<CommittedConfiguration> {
        self.authority.check()?;
        let tx = begin_writer(db).await?;
        let staged = self.stage(&tx).await;
        commit.conclude(tx, staged).await
    }
}

impl CommitChange {
    async fn stage(self, transaction: &DatabaseTransaction) -> NGResult<CommittedConfiguration> {
        let Self {
            change,
            original_channels,
            control_capacity,
            receiving,
            ids,
            before,
            after,
            byte_limit,
            authority,
            _credit,
        } = self;
        let original_channels = &original_channels;
        let receiving = &receiving;
        let control_capacity = &control_capacity;
        if let ConfigurationChange::CreateChannel(creation) = &change {
            AuthIdentityRepository::validate_session(
                transaction,
                creation.authority.session,
                creation.authority.policy_revision,
            )
            .await?;
        }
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
        for &id in original_channels {
            let state = ChannelConfigurationRepository::get(transaction, id)
                .await?
                .ok_or_else(|| {
                    NGError::ConfigurationConflict("configuration revision disappeared".into())
                })?;
            let revision = state
                .desired_revision_value()
                .map_err(StorageError::database)?;
            if before.get(&id)
                != Some(&(
                    revision,
                    ChannelTopology::stored_fingerprint(transaction, id, byte_limit).await?,
                ))
            {
                return Err(NGError::ConfigurationConflict(
                    "configuration was changed during validation".into(),
                ));
            }
        }
        let mutation = ConfigurationMutation::stage(change, transaction, ids).await?;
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
            affected.insert(*id);
            ChannelConfigurationRepository::insert_initial(transaction, *id).await?;
        }
        let remaining = affected
            .difference(&mutation.deleted_channels)
            .copied()
            .collect::<BTreeSet<_>>();
        if after.keys().copied().ne(remaining.iter().copied()) {
            return Err(NGError::ConfigurationConflict(
                "staged footprint differs from validation".into(),
            ));
        }
        for &id in &remaining {
            if after.get(&id)
                != Some(&ChannelTopology::stored_fingerprint(transaction, id, byte_limit).await?)
            {
                return Err(NGError::ConfigurationConflict(
                    "staged topology differs from validation".into(),
                ));
            }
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
        authority.check()?;
        Ok(CommittedConfiguration {
            revisions,
            deleted: mutation.deleted_channels.into_iter().collect(),
            affected: affected.into_iter().collect(),
        })
    }
}
