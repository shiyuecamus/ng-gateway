//! Stage channel restoration in the existing SQLite catalogue.

use super::{ChannelConfigurationRepository, SqliteChannelConfiguration};
use crate::{
    configuration_change::{all_channel_ids, finish_transaction, load_channels, ChannelTopology},
    persistence::begin_writer,
};
use async_trait::async_trait;
use ng_gateway_domain::{
    error::{storage::StorageError, NGError, NGResult},
    ports::{
        channel_restoration::{ChannelRestoration, PendingRevision, ReactivationRuntime},
        topology::ChannelInput,
    },
};
use std::collections::BTreeSet;

#[async_trait]
impl ChannelRestoration for SqliteChannelConfiguration {
    async fn prepare_startup(&self) -> NGResult<Vec<PendingRevision>> {
        let transaction = begin_writer(&self.db).await?;
        let ids = all_channel_ids(&transaction).await?;
        let rows = ChannelConfigurationRepository::list(
            &transaction,
            &ids.iter().copied().collect::<Vec<_>>(),
        )
        .await?;
        if rows.len() != ids.len() {
            return Err(NGError::Error(
                "configuration state is missing for a persisted channel".into(),
            ));
        }
        let mut revisions = Vec::with_capacity(rows.len());
        for row in rows {
            let revision = row
                .desired_revision_value()
                .map_err(StorageError::database)?;
            ChannelConfigurationRepository::mark_pending(&transaction, row.channel_id, revision)
                .await?;
            revisions.push(PendingRevision {
                channel_id: row.channel_id,
                revision,
            });
        }
        transaction.commit().await.map_err(StorageError::database)?;
        Ok(revisions)
    }

    async fn material_input(&self, channel_id: i32) -> NGResult<ChannelInput> {
        load_channels(&self.db, &BTreeSet::from([channel_id]))
            .await?
            .pop()
            .map(ChannelTopology::material_input)
            .ok_or_else(|| NGError::ConfigurationError("recovery channel is absent".into()))
    }

    async fn prepare_reactivation(
        &self,
        channel_id: i32,
        expected: u64,
        runtime: &mut dyn ReactivationRuntime,
    ) -> NGResult<()> {
        let transaction = begin_writer(&self.db).await?;
        let plan = async {
            let state = ChannelConfigurationRepository::get(&transaction, channel_id)
                .await?
                .ok_or_else(|| {
                    NGError::Error(format!(
                        "configuration state missing for channel {channel_id}"
                    ))
                })?;
            if state
                .desired_revision_value()
                .map_err(StorageError::database)?
                != expected
            {
                return Err(NGError::ConfigurationConflict(
                    "desired revision changed before recovery".into(),
                ));
            }
            let topology = load_channels(&transaction, &BTreeSet::from([channel_id]))
                .await?
                .pop()
                .ok_or_else(|| NGError::Error("recovery channel is absent".into()))?;
            runtime.validate(topology.into())?;
            ChannelConfigurationRepository::mark_activating(&transaction, channel_id, expected)
                .await?;
            runtime.check_stopping()
        }
        .await;
        if plan.is_err() {
            runtime.discard_validation();
        }
        finish_transaction(transaction, plan).await
    }
}
