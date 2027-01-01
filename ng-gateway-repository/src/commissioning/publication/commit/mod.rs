//! One writer transaction. There are no driver calls or file reads inside it.

use super::{
    super::{
        access::{GrantRows, GrantTarget},
        apply_one, authorize, comparison, conflict,
        history::Recording,
        read,
        storage::Activity,
    },
    effects::Effects,
    projection::{restoration::Restoring, Grant, Origin},
    rows::Rows,
    scope::Dependencies,
};
use crate::{
    channel_configuration::{identifiers::Watermarks, ChannelConfigurationRepository},
    commissioning,
    configuration_change::{history::Archive, ChannelTopology},
    control_authority::ControlAuthorityRepository,
    engineering_publication::configuration::{self, RestorePublication},
    persistence::{
        begin_writer,
        channel::{
            ActiveModel as ChannelActiveModel, Entity as ChannelEntity, Model as ChannelModel,
        },
        topology::{Batch, Edit, Members, ValuesPage},
    },
    writer::{
        fingerprint::{bounded_json, Encoded},
        SqliteWriter, WriteAdmission, WriteClass, WriteCommand, WriteCommit,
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
use ng_gateway_models::identity::PointId;
use ng_gateway_runtime::{admission::ByteLease, allocation::Shared};
use sea_orm::{
    raw_sql, ActiveModelTrait, ConnectionTrait, DatabaseConnection, DatabaseTransaction,
    EntityTrait, IntoActiveModel, Value,
};
use std::{collections::BTreeSet, sync::Arc};

/// Opaque projection. The last reference to the immutable input owns the charge.
pub(super) struct Plan {
    pub owner: Arc<SqliteWriter>,
    pub context: ReviewContext,
    pub channel: Edit<ChannelModel>,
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
    pub members: Members,
    pub origins: Vec<Origin>,
    pub grants: GrantPlan,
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
        preview.check(confirmation, commissioning::now_ms())?;
        if preview.digest != self.digest {
            return Err(Rejection::Review.into());
        }
        if preview.scope_digest != self.dependency_proof {
            return Err(Rejection::Dependencies.into());
        }
        if self.impact != bounded_json(&preview.impact, self.owner.application_byte_limit())?.0 {
            return Err(Rejection::Impact.into());
        }
        comparison::verify(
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
            self.channel.row.driver_id,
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
        let id = self.channel.row.id;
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
        let id = self.channel.row.id;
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
            let model: ChannelActiveModel = self.channel.row.into_active_model();
            model.insert(tx).await.map_err(StorageError::database)?;
        } else if preview.impact.channel_changed {
            ChannelEntity::update(self.channel.active())
                .exec_without_returning(tx)
                .await
                .map_err(StorageError::database)?;
        }
        let batch = Batch::new(tx, self.bytes, self.work).await?;
        self.members.write(&batch).await?;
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
            configuration::record(tx, &project, &evidence, &input.publications).await?;
        }
        if let Some(origin) = draft
            .target
            .restoration
            .filter(|_| dependencies.history_original)
        {
            configuration::restore(
                tx,
                RestorePublication {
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
        self.grants.install(&batch, revision, &self.after).await?;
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
        let mut members = ValuesPage::new(&batch, 11, 0)?;
        let insert_member = "INSERT INTO configuration_member(
            change_id,channel_id,revision,device_id,kind,target_id,source_id,ordinal,business_key,rebind,collect) VALUES ";
        let mut row = Vec::with_capacity(11);
        for origin in self.origins {
            row.extend([
                Value::from(change.clone()),
                id.into(),
                revision.into(),
                origin.device.into(),
                origin.kind.as_str().into(),
                origin.id.into(),
                origin.source.to_string().into(),
                i64::from(origin.ordinal).into(),
                origin.business_key.into(),
                origin.rebind.into(),
                origin.collect.into(),
            ]);
            if !members.can_append(&row)? {
                members
                    .execute("configuration_member", insert_member, "")
                    .await?;
            }
            members.append(&mut row);
        }
        members
            .execute("configuration_member", insert_member, "")
            .await?;
        recording.seal(self.max_source_bytes).await?;
        input.authority.check()?;
        Ok(u64::try_from(revision)?)
    }
}

/// The SQL projection retains no rule AST or duplicated application lists.
/// Eligibility is checked while compiling and fenced by the in-transaction
/// dependency proof, including every subscription and application revision.
pub(super) struct GrantPlan {
    replacements: Vec<GrantTarget>,
    inserts: GrantRows,
}

impl GrantPlan {
    pub(super) fn prepare(
        grants: Vec<Grant>,
        effects: &Effects,
        owner: &mut ByteLease,
    ) -> NGResult<Self> {
        let replacements = grants.iter().filter(|g| g.replace).count();
        let feedback = grants
            .iter()
            .try_fold(0usize, |count, g| count.checked_add(g.feedback.len()))
            .ok_or(WriterError::TooLarge)?;
        let applications = grants
            .iter()
            .try_fold(0usize, |count, g| count.checked_add(g.applications.len()))
            .ok_or(WriterError::TooLarge)?;
        if !owner.grow(
            replacements
                .saturating_mul(size_of::<GrantTarget>())
                .saturating_add(
                    feedback.saturating_mul(size_of::<(GrantTarget, PointId, String)>()),
                )
                .saturating_add(applications.saturating_mul(size_of::<(GrantTarget, i32, i64)>())),
        ) {
            return Err(WriterError::Capacity.into());
        }
        let mut plan = Self {
            replacements: Vec::new(),
            inserts: GrantRows::default(),
        };
        plan.replacements
            .try_reserve_exact(replacements)
            .map_err(|_| WriterError::Capacity)?;
        plan.inserts
            .feedback
            .try_reserve_exact(feedback)
            .map_err(|_| WriterError::Capacity)?;
        plan.inserts
            .applications
            .try_reserve_exact(applications)
            .map_err(|_| WriterError::Capacity)?;
        for grant in grants {
            let target = GrantTarget {
                device: grant.device,
                role: grant.kind.as_str(),
                id: grant.id,
            };
            if grant.replace {
                plan.replacements.push(target);
            }
            for rule in grant.feedback {
                let Encoded { bytes, mut credit } = Encoded::json(&rule, 4096, owner.budget())?;
                if !owner.merge(&mut credit) {
                    return Err(WriterError::Capacity.into());
                }
                let condition = String::from_utf8(bytes)
                    .map_err(|_| conflict("invalid feedback condition encoding"))?;
                plan.inserts
                    .feedback
                    .push((target, rule.point_id, condition));
            }
            for app in grant.applications {
                let recipient = effects
                    .recipients
                    .get(&app)
                    .filter(|a| a.all_devices || effects.membership.contains(&(app, target.device)))
                    .ok_or_else(|| {
                        conflict("control application is outside the selected subscription scope")
                    })?;
                plan.inserts
                    .applications
                    .push((target, app, recipient.revision));
            }
        }
        Ok(plan)
    }

    async fn install(self, batch: &Batch<'_>, revision: i64, digest: &[u8; 32]) -> NGResult<()> {
        if !self.replacements.is_empty() {
            let mut page = ValuesPage::new(batch, 3, 0)?;
            let mut row = Vec::with_capacity(3);
            for target in self.replacements {
                row.extend([
                    Value::from(target.device),
                    target.role.into(),
                    target.id.into(),
                ]);
                if !page.can_append(&row)? {
                    page.remove_access().await?;
                }
                page.append(&mut row);
            }
            page.remove_access().await?;
        }
        self.inserts.install(batch, revision, digest).await
    }
}

#[cfg(test)]
#[path = "../../../../tests/unit/commissioning_grants.rs"]
mod tests;
