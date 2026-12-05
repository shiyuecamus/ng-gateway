//! Stage channel restoration in the existing SQLite catalogue.

use super::{ChannelConfigurationRepository, SqliteChannelConfiguration};
use crate::{
    configuration_change::{self, load_channels, ChannelTopology},
    persistence::{
        begin_writer,
        channel::{Column as ChannelColumn, Entity as Channel},
    },
    writer::{WriteAdmission, WriteClass, WriteCommand, WriteCommit},
};
use async_trait::async_trait;
use ng_gateway_domain::{
    error::{
        storage::{StorageError, WriterError},
        NGError, NGResult,
    },
    ports::{
        channel_restoration::{ChannelRestoration, PendingRevision, ReactivationRuntime},
        topology::ChannelInput,
    },
};
use sea_orm::{
    DatabaseConnection, EntityTrait, PaginatorTrait, QueryOrder, QuerySelect, TransactionTrait,
};
use std::collections::BTreeSet;
use tokio_util::sync::CancellationToken;

#[async_trait]
impl ChannelRestoration for SqliteChannelConfiguration {
    async fn prepare_startup(&self) -> NGResult<Vec<PendingRevision>> {
        let count = Channel::find()
            .count(&self.db)
            .await
            .map_err(StorageError::database)?;
        let maximum = usize::try_from(count).map_err(|_| WriterError::TooLarge)?;
        let work = maximum.checked_mul(3).ok_or(WriterError::TooLarge)?.max(1);
        self.writer
            .submit(
                WriteAdmission {
                    class: WriteClass::Control,
                    bytes: 0,
                    work,
                    deadline: None,
                },
                || Ok(Restore { maximum }),
            )
            .await
    }

    async fn material_input(&self, channel_id: i32) -> NGResult<ChannelInput> {
        Ok(configuration_change::channel_input(
            ChannelTopology::channel(&self.db, channel_id).await?,
        ))
    }

    async fn prepare_reactivation(
        &self,
        channel_id: i32,
        expected: u64,
        runtime: &mut dyn ReactivationRuntime,
    ) -> NGResult<()> {
        let read = self.db.begin().await.map_err(StorageError::database)?;
        let state = ChannelConfigurationRepository::get(&read, channel_id)
            .await?
            .ok_or_else(|| NGError::ConfigurationError("recovery channel is absent".into()))?;
        if state
            .desired_revision_value()
            .map_err(StorageError::database)?
            != expected
        {
            return Err(NGError::ConfigurationConflict(
                "desired revision changed before recovery".into(),
            ));
        }
        let topology = load_channels(&read, &BTreeSet::from([channel_id]))
            .await?
            .pop()
            .ok_or_else(|| NGError::Error("recovery channel is absent".into()))?;
        read.commit().await.map_err(StorageError::database)?;
        let bytes = self.writer.application_work_limit().saturating_mul(1024);
        let (fingerprint, retained, work) = topology.fingerprint(bytes)?;
        runtime.check_stopping()?;
        runtime.validate(topology.into())?;
        let stopping = runtime.stop_signal();
        let result = self
            .writer
            .submit(
                WriteAdmission {
                    class: WriteClass::Control,
                    bytes: size_of::<Reactivate>(),
                    work: work.max(retained.div_ceil(1024)),
                    deadline: None,
                },
                || {
                    Ok(Reactivate {
                        channel_id,
                        desired: expected,
                        fingerprint,
                        bytes,
                        stopping,
                    })
                },
            )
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

/// Startup recovery owns its transaction and bounds each restored revision's read/update work.
struct Restore {
    maximum: usize,
}

#[async_trait]
impl WriteCommand for Restore {
    type Output = Vec<PendingRevision>;
    type Error = NGError;

    async fn execute(self, db: &DatabaseConnection, commit: WriteCommit) -> NGResult<Self::Output> {
        let transaction = begin_writer(db).await?;
        let result: NGResult<Vec<PendingRevision>> = async {
            let ids = Channel::find()
                .select_only()
                .column(ChannelColumn::Id)
                .order_by_asc(ChannelColumn::Id)
                .limit(self.maximum.saturating_add(1) as u64)
                .into_tuple::<i32>()
                .all(&transaction)
                .await
                .map_err(StorageError::database)?;
            if ids.len() > self.maximum {
                return Err(NGError::ConfigurationConflict(
                    "channel count changed after startup restoration admission".into(),
                ));
            }
            let rows = ChannelConfigurationRepository::list(&transaction, &ids).await?;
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
                ChannelConfigurationRepository::mark_pending(
                    &transaction,
                    row.channel_id,
                    revision,
                )
                .await?;
                revisions.push(PendingRevision {
                    channel_id: row.channel_id,
                    revision,
                });
            }
            Ok(revisions)
        }
        .await;
        commit.conclude(transaction, result).await
    }
}

struct Reactivate {
    channel_id: i32,
    desired: u64,
    fingerprint: [u8; 32],
    bytes: usize,
    stopping: CancellationToken,
}

#[async_trait]
impl WriteCommand for Reactivate {
    type Output = ();
    type Error = NGError;
    async fn execute(self, db: &DatabaseConnection, commit: WriteCommit) -> NGResult<()> {
        let tx = begin_writer(db).await?;
        let result: NGResult<()> = async {
            let state = ChannelConfigurationRepository::get(&tx, self.channel_id)
                .await?
                .ok_or_else(|| {
                    NGError::ConfigurationConflict("recovery channel is absent".into())
                })?;
            if state
                .desired_revision_value()
                .map_err(StorageError::database)?
                != self.desired
                || ChannelTopology::stored_fingerprint(&tx, self.channel_id, self.bytes).await?
                    != self.fingerprint
            {
                return Err(NGError::ConfigurationConflict(
                    "validation no longer matches the durable topology".into(),
                ));
            }
            ChannelConfigurationRepository::mark_activating(&tx, self.channel_id, self.desired)
                .await?;
            if self.stopping.is_cancelled() {
                return Err(NGError::InvalidStateError(
                    "configuration coordinator is shutting down".into(),
                ));
            }
            Ok(())
        }
        .await;
        commit.conclude(tx, result).await
    }
}
