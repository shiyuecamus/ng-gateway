//! Stage channel restoration in the existing SQLite catalogue.

use super::{ChannelConfigurationRepository, SqliteChannelConfiguration};
use crate::{
    configuration_change::{self, ChannelTopology},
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
    lifecycle::StartupContext,
    ports::{
        channel_restoration::{ChannelRestoration, PendingRevision, ReactivationRuntime},
        topology::ChannelInput,
    },
};
use ng_gateway_runtime::allocation::Buffer;
use sea_orm::{
    ColumnTrait, DatabaseConnection, EntityTrait, QueryFilter, QueryOrder, QuerySelect,
    TransactionTrait,
};
use tokio_util::sync::CancellationToken;

// One indexed key, one revision row, and one conditional update per channel.
// Keep each transaction short and its revision query below SQLite's parameter limit.
const RESTORE_WORK_PER_CHANNEL: usize = 3;
const MAX_RESTORE_CHANNELS: usize = 256;

#[async_trait]
impl ChannelRestoration for SqliteChannelConfiguration {
    async fn prepare_startup(&self, context: &StartupContext) -> NGResult<Buffer<PendingRevision>> {
        self.interrupt_attempts(context).await?;
        let budget = self.writer.budget()?;
        let maximum = (self.writer.application_work_limit() / RESTORE_WORK_PER_CHANNEL)
            .min(
                self.writer
                    .application_byte_limit()
                    .saturating_sub(size_of::<Restore>())
                    / size_of::<PendingRevision>(),
            )
            .min(MAX_RESTORE_CHANNELS);
        let mut revisions = Buffer::<PendingRevision>::default();
        let mut after = None;
        loop {
            context.check()?;
            let page = self
                .writer
                .submit(
                    WriteAdmission {
                        class: WriteClass::Control,
                        bytes: size_of::<Restore>() + maximum * size_of::<PendingRevision>(),
                        work: (maximum * RESTORE_WORK_PER_CHANNEL).max(1),
                        deadline: Some(context.deadline),
                    },
                    || {
                        Ok(Restore {
                            after,
                            maximum,
                            context: context.clone(),
                            revisions: Buffer::try_with_capacity(budget, maximum)
                                .map_err(|_| WriterError::Capacity)?,
                        })
                    },
                )
                .await?;
            context.check()?;
            let length = page.len();
            // The coordinator keeps configuration commits fenced during preparation and
            // only receives revisions for activation after every page has succeeded.
            // If a later page fails, restart re-fences from the beginning; applying
            // Pending again preserves the previous process's applied revision.
            after = page.last().map(|revision| revision.channel_id);
            if revisions.is_empty() {
                revisions = page;
            } else if length > 0 {
                let needed = revisions
                    .len()
                    .checked_add(length)
                    .ok_or(WriterError::TooLarge)?;
                if needed > revisions.capacity() {
                    let capacity = needed
                        .checked_next_power_of_two()
                        .ok_or(WriterError::TooLarge)?;
                    revisions
                        .try_grow_capacity(budget, capacity)
                        .map_err(|_| WriterError::Capacity)?;
                }
                for revision in page {
                    revisions.try_push_with(|| revision)?;
                }
            }
            if length == 0 || length < maximum {
                return Ok(revisions);
            }
        }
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
        let maximum_work = self.writer.application_work_limit();
        let source = &mut *runtime;
        let staged = ChannelTopology::stage_snapshot(
            &read,
            channel_id,
            self.writer.budget()?,
            maximum_work,
            move || source.check_stopping(),
        )
        .await?;
        read.commit().await.map_err(StorageError::database)?;
        runtime.check_stopping()?;
        runtime.validate(staged.topology.into())?;
        drop(staged.storage);
        let bytes = maximum_work.saturating_mul(1024);
        let stopping = runtime.stop_signal();
        let result = self
            .writer
            .submit(
                WriteAdmission {
                    class: WriteClass::Control,
                    bytes: size_of::<Reactivate>(),
                    work: staged.work,
                    deadline: None,
                },
                || {
                    Ok(Reactivate {
                        channel_id,
                        desired: expected,
                        fingerprint: staged.fingerprint,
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

/// Stage one ascending primary-key page in its own writer transaction.
struct Restore {
    after: Option<i32>,
    maximum: usize,
    context: StartupContext,
    revisions: Buffer<PendingRevision>,
}

#[async_trait]
impl WriteCommand for Restore {
    type Output = Buffer<PendingRevision>;
    type Error = NGError;

    async fn execute(
        mut self,
        db: &DatabaseConnection,
        commit: WriteCommit,
    ) -> NGResult<Self::Output> {
        self.context.check()?;
        let transaction = begin_writer(db).await?;
        let result: NGResult<Buffer<PendingRevision>> = async {
            let mut query = Channel::find()
                .select_only()
                .column(ChannelColumn::Id)
                .order_by_asc(ChannelColumn::Id)
                .limit(self.maximum.max(1) as u64);
            if let Some(after) = self.after {
                query = query.filter(ChannelColumn::Id.gt(after));
            }
            let ids = query
                .into_tuple::<i32>()
                .all(&transaction)
                .await
                .map_err(StorageError::database)?;
            // Very small writer quotas can still prove an empty catalogue.
            // When even one complete revision does not fit, mutate nothing.
            if ids.len() > self.maximum {
                return Err(WriterError::TooLarge.into());
            }
            let rows = ChannelConfigurationRepository::list(&transaction, &ids).await?;
            if rows.len() != ids.len() {
                return Err(NGError::Error(
                    "configuration state is missing for a persisted channel".into(),
                ));
            }
            for row in rows {
                self.context.check()?;
                let revision = row
                    .desired_revision_value()
                    .map_err(StorageError::database)?;
                ChannelConfigurationRepository::mark_pending(
                    &transaction,
                    row.channel_id,
                    revision,
                )
                .await?;
                self.revisions.try_push_with(|| PendingRevision {
                    channel_id: row.channel_id,
                    revision,
                })?;
            }
            self.context.check()?;
            Ok(self.revisions)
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
