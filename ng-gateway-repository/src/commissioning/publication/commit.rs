//! One writer transaction. There are no driver calls or file reads inside it.

use super::{
    super::{apply_one, authorize, conflict, history::Recording, read, storage::Activity},
    projection::{restoration::Restoring, Delta, Grant},
    rows::Rows,
    scope::Dependencies,
};
use crate::{
    action::ActionRepository,
    channel_configuration::identifiers::Watermarks,
    channel_configuration::ChannelConfigurationRepository,
    configuration_change::{history::Archive, ChannelTopology},
    control_authority::ControlAuthorityRepository,
    device::DeviceRepository,
    persistence::{begin_writer, channel, point},
    point::PointRepository,
    writer::{
        fingerprint::bounded_json, SqliteWriter, WriteAdmission, WriteClass, WriteCommand,
        WriteCommit,
    },
};
use async_trait::async_trait;
use chrono::Utc;
use ng_gateway_domain::{
    domain::commissioning::{
        iec61850::Project,
        publication::{
            Activation, DependencyDigest, IntentDigest, Preview, Rejection, ReviewContext,
            ReviewDigest,
        },
        Draft,
    },
    domain::engineering_publication::EngineeringPublicationRecord,
    error::{
        engineering::EngineeringError,
        storage::{StorageError, WriterError},
        NGError, NGResult,
    },
    ports::commissioning::{PreparedWrite, Submission},
};
use ng_gateway_runtime::{admission::ByteLease, allocation::Shared};
use sea_orm::{
    raw_sql, ActiveModelTrait, ConnectionTrait, DatabaseConnection, DatabaseTransaction,
    IntoActiveModel,
};
use std::{collections::BTreeSet, sync::Arc};

/// Opaque projection. The last reference to the immutable input owns the charge.
pub(super) struct Plan {
    pub owner: Arc<SqliteWriter>,
    pub context: ReviewContext,
    pub channel: channel::Model,
    pub project: Option<Project>,
    pub watermarks: Watermarks,
    pub next: Watermarks,
    pub dependency_proof: DependencyDigest,
    pub impact: [u8; 32],
    pub row_proof: [u8; 32],
    pub before: Option<[u8; 32]>,
    pub after: [u8; 32],
    pub digest: ReviewDigest,
    pub archive: Archive,
    pub max_source_bytes: usize,
    pub restoration: Option<Restoring>,
    pub delta: Delta,
    pub work: usize,
    pub bytes: usize,
    pub projection_credit: Shared<ByteLease>,
}

#[async_trait]
impl PreparedWrite for Plan {
    async fn commit(self: Box<Self>, input: Submission) -> NGResult<u64> {
        let owner = Arc::clone(&self.owner);
        let admission = WriteAdmission {
            class: WriteClass::Application,
            bytes: self.bytes,
            work: self.work,
            deadline: self.context.authority.deadline,
        };
        let budget = owner.budget()?;
        let bytes = self.bytes;
        let work = self.work;
        // Keep the original charge through commit/rollback even when the HTTP waiter retires.
        let credit = self.projection_credit.clone();
        owner
            .submit(admission, || {
                Ok(Commit {
                    plan: self,
                    input,
                    _credit: credit,
                })
            })
            .await
            .map_err(|cause| match cause {
                NGError::StorageError(StorageError::Writer(WriterError::Capacity)) => {
                    tracing::warn!(
                        bytes,
                        work,
                        used = budget.used_bytes(),
                        limit = budget.limit(),
                        "commissioning writer queue capacity"
                    );
                    EngineeringError::Capacity("publication writer queue").into()
                }
                other => other,
            })
    }
}

struct Commit {
    plan: Box<Plan>,
    input: Submission,
    _credit: Shared<ByteLease>,
}

#[async_trait]
impl WriteCommand for Commit {
    type Output = u64;
    type Error = NGError;
    async fn execute(self, db: &DatabaseConnection, commit: WriteCommit) -> NGResult<u64> {
        self.input.authority.check()?;
        let tx = begin_writer(db).await?;
        let result = self.plan.install(&tx, self.input).await;
        commit.conclude(tx, result).await
    }
}

/// Only this transaction-local result can supply the facts used for installation.
struct Admitted {
    draft: Draft,
    preview: Preview,
    dependencies: Dependencies,
    installed: BTreeSet<i32>,
    limit: usize,
}

impl Plan {
    async fn admit(&self, tx: &DatabaseTransaction, input: &Submission) -> NGResult<Admitted> {
        let access = self.context.authority;
        authorize(tx, access).await?;
        let confirmation = &input.confirmation;
        let v = self.context.version;
        if confirmation.version != v {
            return Err(Rejection::Revision.into());
        }
        if IntentDigest(bounded_json(confirmation, 65536)?.0) != input.intent_digest {
            return Err(Rejection::Intent.into());
        }
        let change_key = confirmation.change_id.to_string();
        let draft_key = v.draft_id.to_string();
        let version = v.revision;
        let used = raw_sql!(
            Sqlite,
            r#"
            SELECT 1 FROM configuration_change
             WHERE change_id={change_key} OR (draft_id={draft_key} AND draft_revision={version})
             LIMIT 1
        "#
        );
        if tx
            .query_one_raw(used)
            .await
            .map_err(StorageError::database)?
            .is_some()
        {
            return Err(Rejection::AlreadySubmitted.into());
        }
        let draft = read::one(tx, access.session.user_id, v.draft_id).await?;
        let preview = read::preview(tx, v).await?;
        if draft.version != v {
            return Err(Rejection::Revision.into());
        }
        if draft.change_id.is_some() {
            return Err(Rejection::AlreadySubmitted.into());
        }
        preview.check(confirmation, crate::commissioning::now_ms())?;
        if preview.digest != self.digest {
            return Err(Rejection::Review.into());
        }
        if preview.scope_digest != self.dependency_proof {
            return Err(Rejection::Dependencies.into());
        }
        if self.impact != bounded_json(&preview.impact, self.owner.application_byte_limit())?.0 {
            return Err(Rejection::Impact.into());
        }
        super::super::comparison::verify(
            tx,
            preview.id,
            &preview.impact,
            self.owner.application_byte_limit(),
        )
        .await?;
        let maximum = self.owner.application_work_limit();
        let limit = maximum.saturating_mul(1024);
        let dependencies = Dependencies::read(
            tx,
            &self.context,
            &draft,
            self.channel.driver_id,
            maximum,
            None,
        )
        .await?;
        let proof = Rows::read(
            tx,
            &draft,
            access.deadline,
            self.owner.application_byte_limit(),
            None,
        )
        .await?;
        if proof.proof != self.row_proof {
            return Err(Rejection::Selection.into());
        }
        if dependencies.digest != self.dependency_proof {
            return Err(Rejection::Dependencies.into());
        }
        if !self
            .watermarks
            .unchanged(self.next, Watermarks::read(tx).await?)
        {
            return Err(Rejection::Allocation.into());
        }
        let id = self.channel.id;
        let mut installed = BTreeSet::new();
        if let Some(before) = self.before {
            if draft.channel_id != Some(id)
                || ChannelTopology::stored_fingerprint(tx, id, limit).await? != before
            {
                return Err(Rejection::Topology.into());
            }
            installed.insert(id);
        }
        Ok(Admitted {
            draft,
            preview,
            dependencies,
            installed,
            limit,
        })
    }

    async fn install(
        self: Box<Self>,
        tx: &DatabaseTransaction,
        input: Submission,
    ) -> NGResult<u64> {
        let Admitted {
            draft,
            preview,
            dependencies,
            installed,
            limit,
        } = self.admit(tx, &input).await?;
        let access = self.context.authority;
        let v = self.context.version;
        let id = self.channel.id;
        let confirmation = &input.confirmation;
        let routes = ControlAuthorityRepository::guard_configuration_channels(
            tx,
            &installed,
            &input.receiving,
        )
        .await
        .map_err(|err| err.into_received_configuration_error(&input.receiving))?;
        if let Some(history) = self.restoration {
            // A rollback is a new commissioning boundary. Never revive a grant,
            // verified physical route or positive feedback from an earlier revision.
            let devices = routes.iter().map(|r| r.device_id).collect::<Vec<_>>();
            ControlAuthorityRepository::remove_routes(
                tx,
                &devices,
                "system:configuration-coordinator",
                "Historical configuration restored. Verify the physical binding before control.",
                &input.control_capacity,
                &input.receiving,
            )
            .await
            .map_err(|e| e.into_received_configuration_error(&input.receiving))?;
            tx.execute_raw(raw_sql!(
                Sqlite,
                r#"
                DELETE FROM control_exposure WHERE device_id IN (
                    SELECT id FROM device WHERE channel_id={id}
                )
            "#
            ))
            .await
            .map_err(StorageError::database)?;
            tx.execute_raw(raw_sql!(
                Sqlite,
                r#"
                UPDATE feedback_definition SET stale=1 WHERE device_id IN (
                    SELECT id FROM device WHERE channel_id={id}
                )
            "#
            ))
            .await
            .map_err(StorageError::database)?;
            history.install(tx, v).await?;
        }
        if self.before.is_none() {
            let model: channel::ActiveModel = self.channel.into_active_model();
            model.insert(tx).await.map_err(StorageError::database)?;
        } else if preview.impact.channel_changed {
            self.channel
                .into_active_model()
                .reset_all()
                .update(tx)
                .await
                .map_err(StorageError::database)?;
        }
        let origins = self.delta.origins;
        let grants = Delta {
            origins: Vec::new(),
            ..self.delta
        }
        .write(tx)
        .await?;
        ControlAuthorityRepository::invalidate_changed_configuration_routes(
            tx,
            &routes,
            "system:configuration-coordinator",
            &input.control_capacity,
            &input.receiving,
        )
        .await
        .map_err(|err| err.into_received_configuration_error(&input.receiving))?;
        if ChannelTopology::stored_fingerprint(tx, id, limit).await? != self.after {
            return Err(conflict(
                "stored configuration differs from the validated topology",
            ));
        }
        let head = if let Some(previous) = dependencies.desired {
            ChannelConfigurationRepository::advance(tx, id, u64::try_from(previous)?).await?
        } else {
            ChannelConfigurationRepository::insert_initial(tx, id).await?
        };
        let revision = head.desired_revision;
        if let Some(project) = self.project {
            let evidence = EngineeringPublicationRecord {
                channel_id: id,
                desired_revision: revision.to_string(),
                base_revision: dependencies.desired.map(|v| v.to_string()),
                source_digest: project.mapping.page.digest,
                preview_digest: self.digest,
                published_by: format!("user:{}", access.session.user_id),
                created_at: Utc::now(),
            };
            crate::engineering_publication::configuration::record(
                tx,
                &project,
                &evidence,
                &input.publications,
            )
            .await?;
        }
        if let Some(origin) = draft
            .target
            .restoration
            .filter(|_| dependencies.history_original)
        {
            crate::engineering_publication::configuration::restore(
                tx,
                crate::engineering_publication::configuration::RestorePublication {
                    channel: id,
                    previous: origin.target.head,
                    selected: origin.target.revision,
                    revision,
                    digest: self.digest,
                    owner: access.session.user_id,
                },
                &input.publications,
            )
            .await?;
        }
        for grant in grants {
            grant
                .install(tx, &dependencies, revision, &self.after)
                .await?;
        }
        let change = confirmation.change_id.to_string();
        let strategy = match preview.impact.activation {
            Activation::Disabled => "disabled",
            Activation::Start => "start",
            Activation::Metadata => "metadata",
            Activation::InSession => "in_session",
            Activation::Reconnect => "reconnect",
        };
        self.archive
            .seal(
                tx,
                id,
                revision,
                self.after,
                draft.target.restoration.map(|v| v.target.revision),
            )
            .await?;
        let recording = Recording::begin(
            tx,
            access,
            Activity::Onboarding,
            confirmation,
            input.intent_digest,
        )
        .await?;
        let destinations = dependencies.effects.applications()?;
        let prior = dependencies.desired;
        let applied = dependencies.applied;
        apply_one(
            tx,
            raw_sql!(
                Sqlite,
                r#"
            INSERT INTO configuration_change_channel(
                change_id,channel_id,desired,applications,prior_desired,prior_applied,strategy)
            VALUES ({change},{id},{revision},{destinations},{prior},{applied},{strategy})
        "#
            ),
        )
        .await?;
        for page in origins.chunks(256) {
            let batch = serde_json::to_string(page)?;
            let inserted=tx.execute_raw(raw_sql!(Sqlite,r#"
                INSERT INTO configuration_member(
                    change_id,channel_id,revision,device_id,kind,target_id,source_id,ordinal,business_key,rebind,collect)
                SELECT {change},{id},{revision},json_extract(value,'$.device'),json_extract(value,'$.kind'),
                       json_extract(value,'$.id'),json_extract(value,'$.source'),json_extract(value,'$.ordinal'),
                       json_extract(value,'$.business_key'),json_extract(value,'$.rebind'),json_extract(value,'$.collect')
                  FROM json_each({batch})
            "#)).await.map_err(StorageError::database)?.rows_affected();
            if inserted != u64::try_from(page.len())? {
                return Err(conflict("incomplete source binding history"));
            }
        }
        recording.seal(self.max_source_bytes).await?;
        input.authority.check()?;
        Ok(u64::try_from(revision)?)
    }
}

impl Grant {
    /// A confirmed declaration replaces the entire grant and feedback set for
    /// exactly one physical binding, including an explicitly empty set.
    async fn install(
        self,
        tx: &DatabaseTransaction,
        dependencies: &Dependencies,
        revision: i64,
        fingerprint: &[u8; 32],
    ) -> NGResult<()> {
        let device = self.device;
        let kind = self.kind.as_str();
        let target = self.id;
        for deletion in [
            raw_sql!(
                Sqlite,
                r#"
                DELETE FROM control_exposure
                 WHERE device_id={device} AND target_kind={kind} AND target_id={target}
            "#
            ),
            raw_sql!(
                Sqlite,
                r#"
                DELETE FROM feedback_definition
                 WHERE device_id={device} AND target_kind={kind} AND target_id={target}
            "#
            ),
        ] {
            tx.execute_raw(deletion)
                .await
                .map_err(StorageError::database)?;
        }
        for binding in self.feedback {
            let point = binding.point_id;
            let condition = serde_json::to_string(&binding)?;
            apply_one(
                tx,
                raw_sql!(
                    Sqlite,
                    r#"
                INSERT INTO feedback_definition(device_id,target_kind,target_id,point_id,condition)
                VALUES({device},{kind},{target},{point},{condition})
            "#
                ),
            )
            .await?;
        }
        for application in self.applications {
            let recipient = dependencies
                .effects
                .recipients
                .get(&application)
                .ok_or_else(|| {
                    conflict("control application is outside the selected subscription scope")
                })?;
            let expected = recipient.revision;
            let binding = fingerprint.to_vec();
            apply_one(tx,raw_sql!(Sqlite,r#"
                INSERT INTO control_exposure(
                    device_id,target_kind,target_id,application_id,app_revision,revision,binding_digest
                )
                SELECT {device},{kind},{target},a.id,a.desired_revision,{revision},{binding}
                  FROM app AS a
                 WHERE a.id={application} AND a.desired_revision={expected}
                   AND EXISTS(
                       SELECT 1 FROM app_sub AS s
                        WHERE s.app_id=a.id AND (
                              s.all_devices=1 OR EXISTS(
                                  SELECT 1 FROM json_each(s.device_ids) AS dev WHERE dev.value={device}
                              )
                        )
                   )
            "#)).await?;
        }
        Ok(())
    }
}

impl Delta {
    async fn write(self, tx: &DatabaseTransaction) -> NGResult<Vec<Grant>> {
        for id in &self.removed {
            let pending = raw_sql!(
                Sqlite,
                r#"
                SELECT 1 FROM operation_feedback
                 WHERE point_id={id} AND verdict IN ('waiting','pending')
                 LIMIT 1
            "#
            );
            if tx
                .query_one_raw(pending)
                .await
                .map_err(StorageError::database)?
                .is_some()
            {
                return Err(conflict("pending feedback still refers to this point"));
            }
            tx.execute_raw(raw_sql!(
                Sqlite,
                r#"
                DELETE FROM control_exposure WHERE target_kind='point' AND target_id={id}
            "#
            ))
            .await
            .map_err(StorageError::database)?;
        }
        PointRepository::delete_by_ids(self.removed, tx).await?;
        ActionRepository::delete_ids(self.removed_actions, tx).await?;
        DeviceRepository::delete_by_ids(self.removed_devices, tx).await?;
        for row in self.edited_devices {
            row.into_active_model()
                .reset_all()
                .update(tx)
                .await
                .map_err(StorageError::database)?;
        }
        DeviceRepository::create_many(
            self.devices
                .into_iter()
                .map(IntoActiveModel::into_active_model)
                .collect(),
            tx,
        )
        .await?;
        for row in self.edited_actions {
            row.into_active_model()
                .reset_all()
                .update(tx)
                .await
                .map_err(StorageError::database)?;
        }
        for row in self.edited {
            let model: point::ActiveModel = row.into_active_model();
            model
                .reset_all()
                .update(tx)
                .await
                .map_err(StorageError::database)?;
        }
        PointRepository::create_many(
            self.added
                .into_iter()
                .map(IntoActiveModel::into_active_model)
                .collect(),
            tx,
        )
        .await?;
        ActionRepository::create_many(
            self.actions
                .into_iter()
                .map(IntoActiveModel::into_active_model)
                .collect(),
            tx,
        )
        .await?;
        Ok(self.grants)
    }
}
