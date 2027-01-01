//! Commit ordinary topology changes and their physical control fences together.

use super::{
    identifiers::{Table, TopologyIds},
    projection::{Changes, Draft},
    ChannelConfigurationRepository, SqliteChannelConfiguration,
};
use crate::{
    commissioning::{
        self,
        edits::{self, impact::Enrollment, CommandProof, Projected, Proposal, Snapshot},
    },
    configuration_change::{
        self,
        history::{self, Archive, Revision},
        ChannelTopology, ConfigurationMutation,
    },
    control_authority::ControlAuthorityRepository,
    persistence::{begin_writer, channel::Model, topology::Batch},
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
            Approved, CommittedConfiguration, ConfigurationCommitAuthority, ConfigurationRuntime,
            ConfigurationWrite, ConfigurationWriter, EditPhase, Evaluation,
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
        let mut channels = BTreeMap::new();
        for id in related {
            channels.insert(*id, ChannelTopology::channel(&read, *id).await?);
        }
        read.commit().await.map_err(StorageError::database)?;
        match change {
            ConfigurationChange::CreateChannel(value) => {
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
                row.project_update(value)?;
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

    async fn evaluate(
        &self,
        input: ConfigurationWrite<'_>,
        runtime: &mut dyn ConfigurationRuntime,
    ) -> NGResult<Evaluation> {
        let ConfigurationWrite {
            change,
            phase,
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
        let mut bytes = payload
            .bytes
            .checked_add(proof_bytes)
            .ok_or(WriterError::TooLarge)?;
        if bytes > self.writer.application_byte_limit() {
            return Err(WriterError::TooLarge.into());
        }
        phase.basis().validate(&change)?;
        if phase.basis().channels.keys().ne(original_channels.iter()) {
            return Err(NGError::ConfigurationConflict(
                "edit scope no longer matches the opened channels".into(),
            ));
        }
        let source = match &phase {
            EditPhase::Propose { budget, .. } => budget,
            EditPhase::Confirm(approved) => approved.storage.budget(),
        };
        let mut credit = source
            .reserve(proof_bytes + 4096)
            .ok_or(WriterError::Capacity)?;
        let mut work = payload.work.checked_add(1).ok_or(WriterError::TooLarge)?;
        let read = self.db.begin().await.map_err(StorageError::database)?;
        commissioning::authorize(&read, phase.authority()).await?;
        let ids = TopologyIds::projected(&read, &change).await?;
        let created = if matches!(change, ConfigurationChange::CreateChannel(_)) {
            let mut reserved = ids;
            let id = reserved.take(Table::Channel)?;
            runtime.claim_channel(id)?;
            Some(id)
        } else {
            None
        };
        // Capture the admitted row graph and its proof in one ordered keyset pass.
        // A stale editor must not force decoding an entire 100k-point configuration.
        let mut before = BTreeMap::new();
        let mut prior = Vec::with_capacity(original_channels.len());
        for (&id, &expected) in &phase.basis().channels {
            authority.check()?;
            let state = ChannelConfigurationRepository::get(&read, id)
                .await?
                .ok_or_else(|| {
                    NGError::ConfigurationConflict("configuration revision disappeared".into())
                })?;
            if state.desired_revision != i64::from(expected) {
                return Err(NGError::ConfigurationConflict(
                    "a newer channel revision is installed; reopen the editor".into(),
                ));
            }
            let remaining = maximum_work
                .checked_sub(work)
                .ok_or(WriterError::TooLarge)?;
            let mut staged =
                ChannelTopology::stage_snapshot(&read, id, source, remaining, || authority.check())
                    .await?;
            if !credit.merge(&mut staged.storage) {
                return Err(WriterError::Capacity.into());
            }
            work = work
                .checked_add(staged.work)
                .filter(|n| *n <= maximum_work)
                .ok_or(WriterError::TooLarge)?;
            before.insert(
                id,
                (
                    state
                        .desired_revision_value()
                        .map_err(StorageError::database)?,
                    staged.fingerprint,
                ),
            );
            prior.push(staged.topology);
        }
        let snapshot = Snapshot::read(
            &read,
            phase.basis(),
            &prior,
            self.writer.application_byte_limit(),
            &mut credit,
        )
        .await?;
        work = work
            .checked_add(snapshot.links.work)
            .filter(|n| *n <= maximum_work)
            .ok_or(WriterError::TooLarge)?;
        let byte_limit = maximum_work.saturating_mul(1024);
        let mut driver_ids = prior
            .iter()
            .map(|c| c.channel.driver_id)
            .collect::<BTreeSet<_>>();
        match &change {
            ConfigurationChange::CreateChannel(new) => {
                driver_ids.insert(new.driver_id);
            }
            ConfigurationChange::UpdateChannel(edited) => {
                driver_ids.insert(edited.driver_id);
            }
            _ => {}
        }
        let tracked = history::drivers(&read, driver_ids).await?;
        read.commit().await.map_err(StorageError::database)?;
        let mut history = BTreeMap::new();
        // Charge the overlap of the immutable writer rows and the validation
        // topology before creating the first editable row.
        let projected_bytes = payload
            .bytes
            .checked_add(size_of::<Changes>())
            .ok_or(WriterError::TooLarge)?;
        bytes = bytes
            .checked_add(projected_bytes)
            .filter(|n| *n <= self.writer.application_byte_limit())
            .ok_or(WriterError::TooLarge)?;
        if !credit.grow(projected_bytes) {
            return Err(WriterError::Capacity.into());
        }
        let (draft, rows) = Draft::from(prior).apply(&change, ids)?;
        let (command_proof, encoded_command) = CommandProof::prepare(
            phase.basis(),
            &change,
            self.writer.application_byte_limit(),
            matches!(phase, EditPhase::Propose { .. }).then_some(credit.budget()),
        )?;
        let evaluated = snapshot.evaluate(
            phase.basis(),
            &change,
            Projected {
                command: command_proof,
                channels: &draft,
                tracked: &tracked,
                ids,
                byte_limit: self.writer.application_byte_limit(),
                work_limit: maximum_work
                    .checked_sub(work)
                    .ok_or(WriterError::TooLarge)?,
                credit: &mut credit,
            },
            runtime,
        )?;
        work = work
            .checked_add(evaluated.work)
            .filter(|v| *v <= maximum_work)
            .ok_or(WriterError::TooLarge)?;
        for targets in evaluated.enrollment.values() {
            bytes = bytes
                .checked_add(targets.retained())
                .filter(|v| *v <= self.writer.application_byte_limit())
                .ok_or(WriterError::TooLarge)?;
        }
        match &change {
            ConfigurationChange::UpdateChannel(edit) if !edit.retained_driver_fields.is_empty() => {
                let [one] = draft.as_slice() else {
                    return Err(NGError::ConfigurationConflict(
                        "channel edit changed scope".into(),
                    ));
                };
                if one.channel.id != edit.id || one.channel.driver_id != edit.driver_id {
                    return Err(NGError::ConfigurationConflict(
                        "channel edit changed driver".into(),
                    ));
                }
                let config = &one.channel.driver_config;
                let (held, visited) =
                    json_bound::owned_value_bound(config, maximum_work.saturating_sub(work))
                        .map_err(|_| WriterError::TooLarge)?;
                bytes = bytes
                    .checked_add(held)
                    .filter(|n| *n <= self.writer.application_byte_limit())
                    .ok_or(WriterError::TooLarge)?;
                work = work
                    .checked_add(visited)
                    .filter(|n| *n <= maximum_work)
                    .ok_or(WriterError::TooLarge)?;
                if !credit.grow(held) {
                    return Err(WriterError::Capacity.into());
                }
            }
            _ => {}
        }
        let preparation: NGResult<()> = (|| {
            for topology in draft {
                let id = topology.channel.id;
                if let Some(&protocol) = tracked.get(&topology.channel.driver_id) {
                    let maximum = self.writer.application_byte_limit();
                    let archived = Revision::<(), ()> {
                        topology: &topology,
                        origins: &[],
                        grants: &[],
                    }
                    .encode(
                        protocol,
                        &mut credit,
                        maximum.saturating_sub(bytes),
                        phase.authority().deadline,
                    )?;
                    work = work
                        .checked_add(archived.bytes().div_ceil(1024) + 1)
                        .filter(|v| *v <= maximum_work)
                        .ok_or(WriterError::TooLarge)?;
                    bytes = bytes
                        .checked_add(archived.bytes() + 128)
                        .filter(|v| *v <= maximum)
                        .ok_or(WriterError::TooLarge)?;
                    if !credit.grow(128) {
                        return Err(WriterError::Capacity.into());
                    }
                    history.insert(id, archived);
                }
                runtime.validate(topology.into(), created == Some(id))?;
            }
            runtime.before_commit()
        })();
        if let Err(error) = preparation {
            runtime.discard_validation();
            return Err(error);
        }
        let approval = match phase {
            EditPhase::Propose {
                authority,
                basis,
                limits,
                ..
            } => {
                runtime.discard_validation();
                let history_bytes = evaluated.history_bytes(&history)?;
                let proposal = Proposal {
                    history_bytes,
                    access: authority,
                    basis,
                    command: encoded_command.ok_or_else(|| {
                        NGError::InvalidStateError("proposal body missing".into())
                    })?,
                    proof: command_proof,
                    limits,
                    credit,
                    result: evaluated,
                    work,
                };
                return proposal
                    .submit(&self.writer)
                    .await
                    .map(Evaluation::Reviewed);
            }
            EditPhase::Confirm(approval) => {
                evaluated.check(&approval)?;
                approval
            }
        };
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
                    command_proof,
                    statement_bytes: bytes,
                    statement_work: work,
                    change,
                    rows,
                    approval,
                    original_channels: original_channels.clone(),
                    receiving: receiving.clone(),
                    control_capacity: *control_capacity,
                    ids,
                    before,
                    after: evaluated.fingerprints,
                    enrollment: evaluated.enrollment,
                    byte_limit,
                    history,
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
        result.map(Evaluation::Committed)
    }
}

/// Commit only the immutable candidate accepted by the original configuration owner.
struct CommitChange {
    command_proof: CommandProof,
    statement_bytes: usize,
    statement_work: usize,
    approval: Box<Approved>,
    change: ConfigurationChange,
    rows: Changes,
    original_channels: BTreeSet<i32>,
    control_capacity: ControlCapacity,
    receiving: Shared<DataLease>,
    ids: TopologyIds,
    before: BTreeMap<i32, (u64, [u8; 32])>,
    after: BTreeMap<i32, [u8; 32]>,
    enrollment: BTreeMap<i32, Enrollment>,
    byte_limit: usize,
    history: BTreeMap<i32, Archive>,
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
            rows,
            statement_bytes,
            statement_work,
            command_proof,
            approval,
            original_channels,
            control_capacity,
            receiving,
            ids,
            before,
            after,
            enrollment,
            byte_limit,
            mut history,
            authority,
            _credit,
        } = self;
        let original_channels = &original_channels;
        let receiving = &receiving;
        let control_capacity = &control_capacity;
        edits::guard(
            transaction,
            &approval,
            command_proof,
            &change,
            ids,
            byte_limit,
        )
        .await?;
        // The SQLite fence also covers other aliases of the same physical routes.
        let routes = ControlAuthorityRepository::guard_configuration_channels(
            transaction,
            original_channels,
            receiving,
        )
        .await
        .map_err(|error| error.into_received_configuration_error(receiving))?;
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
        let batch = Batch::new(transaction, statement_bytes, statement_work).await?;
        let mutation = rows.write(&batch).await?;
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
            if let Some(archive) = history.remove(&channel_id) {
                let fingerprint = *after.get(&channel_id).ok_or_else(|| {
                    NGError::ConfigurationConflict("missing version fingerprint".into())
                })?;
                archive
                    .seal(
                        transaction,
                        channel_id,
                        i64::try_from(revision)?,
                        fingerprint,
                        None,
                    )
                    .await?;
            }
            revisions.push(PendingRevision {
                channel_id,
                revision,
            });
        }
        edits::finish(
            transaction,
            &approval,
            &after,
            &mutation.deleted_channels,
            enrollment,
        )
        .await?;
        authority.check()?;
        Ok(CommittedConfiguration {
            revisions,
            deleted: mutation.deleted_channels.into_iter().collect(),
            affected: affected.into_iter().collect(),
        })
    }
}
