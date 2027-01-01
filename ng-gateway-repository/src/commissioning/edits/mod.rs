//! Persist short-lived management proposals under the commissioning writer.
//! Both forms and workbook designs retain their original expected heads.
use impact::{Analysis, Enrollment, Prior, Scope};
pub(crate) mod impact;

use super::{
    apply_one, authorize, conflict, digest, find,
    history::Recording,
    now_ms,
    publication::effects::Effects,
    storage::{Activity, HistoryCharge, Storage},
};
use crate::{
    channel_configuration::{identifiers::TopologyIds, ChannelConfigurationRepository},
    commissioning::edits,
    configuration_change::{history::Archive, ChannelTopology, ConfigurationMutation},
    persistence::begin_writer,
    writer::{
        fingerprint::{bounded_json, Encoded, Transcript},
        SqliteWriter, WriteAdmission, WriteClass, WriteCommand, WriteCommit,
    },
};
use async_trait::async_trait;
use ng_gateway_domain::{
    domain::{
        commissioning::{
            limits::{Assessed, EditLimits},
            publication::{DependencyDigest, IntentDigest, ReviewDigest},
            Authority, DraftVersion,
        },
        configuration::{
            edit::{
                Activation, Basis, Channel, Discard, EditDigest, Impact, Intent, Review,
                RuntimeBinding,
            },
            ConfigurationChange,
        },
    },
    error::{
        engineering::EngineeringError,
        storage::{StorageError, WriterError},
        NGError, NGResult,
    },
    json_bound,
    ports::configuration_write::{Approved, ConfigurationRuntime, Pending},
};
use ng_gateway_models::{commissioning::Protocol, identity::ConfigurationRevision};
use ng_gateway_runtime::admission::{ByteBudget, ByteLease};
use sea_orm::{raw_sql, ConnectionTrait, DatabaseConnection, DatabaseTransaction, FromQueryResult};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::Arc,
};
use uuid::Uuid;

#[derive(FromQueryResult)]
struct Saved {
    preview_id: String,
    revision: i64,
    expires_ms: i64,
    digest: Vec<u8>,
    scope_digest: Vec<u8>,
    request_digest: Vec<u8>,
    impact: String,
    policy_revision: i64,
    payload_bytes: i64,
    content_digest: Vec<u8>,
}

#[derive(FromQueryResult)]
struct Payload {
    command: Vec<u8>,
}

/// A discovery draft has a protocol. Management drafts are deliberately ineligible
/// for network jobs, directory mutations and arbitrary selection updates.
pub(super) async fn pending(
    tx: DatabaseTransaction,
    access: Authority,
    version: DraftVersion,
    budget: &ByteBudget,
    limit: usize,
    max_source_bytes: usize,
) -> NGResult<Option<Pending>> {
    let owner = access.session.user_id;
    let draft = version.draft_id.to_string();
    let now = now_ms();
    let row=Saved::find_by_statement(raw_sql!(Sqlite,r#"
        SELECT p.preview_id,p.revision,p.expires_ms,p.digest,p.scope_digest,d.request_digest,p.impact,
               m.policy_revision,length(m.command) AS payload_bytes,m.content_digest
          FROM commissioning_draft d JOIN gateway_boot b ON b.installation_id=d.installation_id
          JOIN commissioning_preview p ON p.draft_id=d.draft_id AND p.revision=d.revision
          JOIN commissioning_edit m ON m.preview_id=p.preview_id
         WHERE d.owner={owner} AND d.draft_id={draft} AND d.protocol IS NULL AND d.state='editing'
           AND d.expires_ms>{now} AND p.expires_ms>{now}
    "#)).one(&tx).await.map_err(StorageError::database)?;
    let Some(row) = row else {
        tx.commit().await.map_err(StorageError::database)?;
        return Ok(None);
    };
    if row.revision != version.revision || row.policy_revision != access.policy_revision {
        return Err(conflict("edit policy or revision changed"));
    }
    let bytes = usize::try_from(row.payload_bytes)?;
    if bytes > limit {
        return Err(EngineeringError::Limit {
            resource: "edit_bytes",
            requested: bytes,
            maximum: limit,
        }
        .into());
    }
    let mut storage = budget
        .reserve(bytes.saturating_mul(2) + row.impact.len() * 16 + 8192)
        .ok_or(EngineeringError::Capacity("saved management draft"))?;
    let id = row.preview_id;
    let data = Payload::find_by_statement(raw_sql!(
        Sqlite,
        "SELECT command FROM commissioning_edit WHERE preview_id={id}"
    ))
    .one(&tx)
    .await
    .map_err(StorageError::database)?
    .ok_or_else(|| conflict("edit was retired"))?;
    tx.commit().await.map_err(StorageError::database)?;
    let proof = CommandProof {
        stored: Sha256::digest(&data.command).into(),
        bytes,
    };
    if data.command.len() != bytes || proof.stored != digest(row.content_digest)? {
        return Err(EngineeringError::Integrity("management command identity").into());
    }
    let peak = json_bound::value_bound_from_slice(&data.command, 0)
        .map_err(|_| EngineeringError::Integrity("invalid saved management command"))?
        .peak;
    if !storage.grow(peak) {
        return Err(EngineeringError::Capacity("management command decoding").into());
    }
    let intent: Intent = serde_json::from_slice(&data.command)
        .map_err(|_| EngineeringError::Integrity("invalid saved management command"))?;
    intent.basis.validate(&intent.change)?;
    let edit_digest = EditDigest(digest(row.request_digest)?);
    if proof.intent() != edit_digest {
        return Err(EngineeringError::Integrity("stored edit intent mismatch").into());
    }
    let review = Review {
        version,
        preview_id: super::uuid(&id)?.try_into()?,
        digest: ReviewDigest(digest(row.digest)?),
        expires_ms: row.expires_ms,
        impact: serde_json::from_str(&row.impact)
            .map_err(|_| EngineeringError::Integrity("invalid edit impact"))?,
    };
    let retained = intent
        .change
        .retained_input(usize::MAX)
        .map_err(|_| WriterError::TooLarge)?
        .bytes;
    drop(data);
    if !storage.shrink_to(retained.saturating_add(row.impact.len() * 16 + 8192)) {
        return Err(EngineeringError::Capacity("retained management command").into());
    }
    Ok(Some(Pending {
        intent,
        review,
        max_source_bytes,
        digest: edit_digest,
        storage,
        dependencies: DependencyDigest(digest(row.scope_digest)?),
    }))
}

/// Every affected application, grant, feedback rule and policy generation is part
/// of the same review. An unchanged row count does not prove unchanged membership.
pub(crate) async fn dependencies(
    tx: &DatabaseTransaction,
    channels: &BTreeSet<i32>,
    max: usize,
    mut storage: Option<&mut ByteLease>,
) -> NGResult<Dependencies> {
    let mut transcript = Transcript::new(max);
    let mut effects = BTreeMap::new();
    for id in channels
        .iter()
        .copied()
        .map(Some)
        .chain(channels.is_empty().then_some(None))
    {
        transcript.row(0, &id)?;
        let data = Effects::read(tx, id, &mut transcript, storage.as_deref_mut()).await?;
        if storage.is_some() {
            effects.insert(id, data);
        }
    }
    let (proof, bytes, work) = transcript.finish();
    Ok(Dependencies {
        proof,
        effects,
        work: work.max(bytes.div_ceil(1024)),
    })
}

pub(crate) struct Dependencies {
    pub proof: [u8; 32],
    pub work: usize,
    effects: BTreeMap<Option<i32>, Effects>,
}

/// Only bounded row fingerprints cross the SQL snapshot boundary.
pub(crate) struct Snapshot {
    channels: BTreeMap<i32, Prior>,
    pub(crate) links: Dependencies,
}

/// The SQLite byte identity and the logical edit belong to separate domains.
/// Canonical field order is defined by IntentRef, including the original basis.
#[derive(Clone, Copy)]
pub(crate) struct CommandProof {
    stored: [u8; 32],
    bytes: usize,
}

impl CommandProof {
    fn intent(self) -> EditDigest {
        let mut hash = Sha256::new();
        hash.update(b"ng-gateway/configuration-edit.1\0");
        hash.update(self.stored);
        EditDigest(hash.finalize().into())
    }

    pub(crate) fn prepare(
        basis: &Basis,
        change: &ConfigurationChange,
        limit: usize,
        save: Option<&ByteBudget>,
    ) -> NGResult<(Self, Option<Encoded>)> {
        let input = IntentRef { basis, change };
        if let Some(budget) = save {
            let command = Encoded::json(&input, limit, budget)?;
            let proof = Self {
                stored: command.digest(),
                bytes: command.bytes.len(),
            };
            Ok((proof, Some(command)))
        } else {
            let (stored, bytes) = bounded_json(&input, limit)?;
            Ok((Self { stored, bytes }, None))
        }
    }
}

pub(crate) struct Projected<'a> {
    pub command: CommandProof,
    pub channels: &'a [ChannelTopology],
    pub tracked: &'a BTreeMap<i32, Protocol>,
    pub ids: TopologyIds,
    pub byte_limit: usize,
    pub work_limit: usize,
    pub credit: &'a mut ByteLease,
}

pub(crate) struct Evaluated {
    pub enrollment: BTreeMap<i32, Enrollment>,
    pub fingerprints: BTreeMap<i32, [u8; 32]>,
    pub work: usize,
    pub impact: Impact,
    pub dependencies: [u8; 32],
    pub content: EditDigest,
    pub digest: ReviewDigest,
}

impl Snapshot {
    pub(crate) async fn read(
        tx: &DatabaseTransaction,
        basis: &Basis,
        installed: &[ChannelTopology],
        maximum: usize,
        credit: &mut ByteLease,
    ) -> NGResult<Self> {
        if basis.channels.len() != installed.len() {
            return Err(conflict("the edit belongs to different channels"));
        }
        let mut channels = BTreeMap::new();
        for source in installed {
            let id = source.channel.id;
            let expected = basis
                .channels
                .get(&id)
                .ok_or_else(|| conflict("missing original channel version"))?;
            let current = ChannelConfigurationRepository::get(tx, id)
                .await?
                .ok_or_else(|| conflict("channel revision no longer exists"))?;
            if current.desired_revision != i64::from(*expected) {
                return Err(conflict(
                    "a newer channel revision is installed; reopen the editor",
                ));
            }
            let applied = current.applied_revision.map(edits::revision).transpose()?;
            channels.insert(id, Prior::capture(source, *expected, applied, credit)?);
        }
        let links = dependencies(
            tx,
            &channels.keys().copied().collect(),
            maximum,
            Some(credit),
        )
        .await?;
        Ok(Self { channels, links })
    }

    pub(crate) fn evaluate(
        self,
        basis: &Basis,
        change: &ConfigurationChange,
        plan: Projected<'_>,
        runtime: &dyn ConfigurationRuntime,
    ) -> NGResult<Evaluated> {
        let Projected {
            command,
            channels: projected,
            tracked,
            ids,
            byte_limit: maximum,
            work_limit,
            credit,
        } = plan;
        let mut work = 0usize;
        let content = command.intent();
        let mut scope = Scope {
            prior: self.channels,
            live: BTreeMap::new(),
        };
        let mut fingerprints = BTreeMap::new();
        for topology in projected {
            let id = topology.channel.id;
            scope
                .live
                .insert(id, runtime.binding(id, topology.channel.driver_id)?);
            runtime.before_commit()?;
            let (digest, bytes, rows) = topology.fingerprint(work_limit.saturating_mul(1024))?;
            work = work
                .checked_add(rows.max(bytes.div_ceil(1024)))
                .filter(|n| *n <= work_limit)
                .ok_or(WriterError::TooLarge)?;
            fingerprints.insert(id, digest);
        }
        for &id in basis.channels.keys() {
            if !scope.live.contains_key(&id) {
                let driver = scope.driver(id)?;
                scope.live.insert(id, runtime.binding(id, driver)?);
            }
        }
        let runtime_proof = bounded_json(&scope.live, maximum)?.0;
        let Analysis { impact, enrollment } =
            scope.analyze(change, projected, &self.links, tracked, credit)?;
        for targets in enrollment.values() {
            work = work
                .checked_add(targets.work())
                .filter(|v| *v <= work_limit)
                .ok_or(WriterError::TooLarge)?;
        }
        let digest = ReviewDigest(
            bounded_json(
                &(
                    "management-edit",
                    content,
                    ids,
                    self.links.proof,
                    runtime_proof,
                    &fingerprints,
                    &impact,
                    &enrollment,
                ),
                maximum,
            )?
            .0,
        );
        Ok(Evaluated {
            work,
            enrollment,
            fingerprints,
            impact,
            dependencies: self.links.proof,
            content,
            digest,
        })
    }
}

fn revision(value: i64) -> NGResult<ConfigurationRevision> {
    value
        .try_into()
        .map_err(|_| EngineeringError::Integrity("invalid published revision").into())
}

fn strategy(activation: Activation) -> &'static str {
    match activation {
        Activation::Disabled => "disabled",
        Activation::Start => "start",
        Activation::InSession => "in_session",
        Activation::Reconnect => "reconnect",
        Activation::Removed => "removed",
    }
}

/// Non-engineering drivers and removed channels retain a compact receipt in
/// place of an engineering archive. The preview and transaction use these bytes.
fn witness(channel: &Channel, review: ReviewDigest) -> NGResult<Vec<u8>> {
    Ok(serde_json::to_vec(&(
        strategy(channel.activation),
        channel.channel_id,
        i64::from(channel.target),
        review,
    ))?)
}

impl Evaluated {
    pub(crate) fn history_bytes(&self, archives: &BTreeMap<i32, Archive>) -> NGResult<usize> {
        let mut history = HistoryCharge::begin();
        for channel in &self.impact.channels {
            let footprint = match archives.get(&channel.channel_id) {
                Some(archive) => archive.stored_bytes(),
                None => witness(channel, self.digest)?.len(),
            };
            let enrollment = self
                .enrollment
                .get(&channel.channel_id)
                .ok_or_else(|| conflict("missing reviewed enrollment"))?;
            history.channel(footprint, &enrollment.applications()?)?;
            enrollment.charge(&mut history)?;
        }
        Ok(history.bytes())
    }
}

pub(crate) struct Proposal {
    pub history_bytes: usize,
    pub access: Authority,
    pub basis: Basis,
    pub command: Encoded,
    pub proof: CommandProof,
    pub limits: EditLimits,
    pub credit: ByteLease,
    pub result: Evaluated,
    pub work: usize,
}

pub(super) struct DiscardReview {
    access: Authority,
    review: Discard,
    _claim: Arc<()>,
}

impl DiscardReview {
    pub(super) async fn submit(
        writer: &SqliteWriter,
        access: Authority,
        review: Discard,
        claim: Arc<()>,
    ) -> NGResult<()> {
        writer
            .submit(
                WriteAdmission {
                    class: WriteClass::Maintenance,
                    bytes: size_of::<Self>(),
                    work: 4,
                    deadline: access.deadline,
                },
                || {
                    Ok(Self {
                        access,
                        review,
                        _claim: claim,
                    })
                },
            )
            .await
    }

    async fn remove(&self, tx: &DatabaseTransaction) -> NGResult<()> {
        authorize(tx, self.access).await?;
        let owner = self.access.session.user_id;
        let policy = self.access.policy_revision;
        let id = self.review.draft_id.get().to_string();
        let request = self.review.request_id.get().to_string();
        let preview = self.review.preview_id.to_string();
        let result = tx
            .execute_raw(raw_sql!(
                Sqlite,
                r#"
            DELETE FROM commissioning_draft
             WHERE draft_id={id} AND owner={owner} AND request_id={request}
               AND protocol IS NULL AND revision=1 AND state='editing'
               AND installation_id=(SELECT installation_id FROM gateway_boot WHERE name='boot')
               AND NOT EXISTS(SELECT 1 FROM configuration_change WHERE draft_id={id})
               AND EXISTS(
                    SELECT 1 FROM commissioning_preview AS p
                    JOIN commissioning_edit AS e ON e.preview_id=p.preview_id
                     WHERE p.preview_id={preview} AND p.draft_id={id} AND p.quick=1
                       AND p.revision=1 AND e.policy_revision={policy}
               )
        "#
            ))
            .await
            .map_err(StorageError::database)?;
        if result.rows_affected() != 1 {
            return Err(EngineeringError::NotFound("unsubmitted management preview").into());
        }
        authorize(tx, self.access).await
    }
}

#[async_trait]
impl WriteCommand for DiscardReview {
    type Output = ();
    type Error = NGError;
    async fn execute(self, db: &DatabaseConnection, commit: WriteCommit) -> NGResult<()> {
        let tx = begin_writer(db).await?;
        let result = self.remove(&tx).await;
        commit.conclude(tx, result).await
    }
}

struct Save {
    history_bytes: usize,
    actor: Authority,
    basis: Basis,
    review: Review,
    limits: EditLimits,
    content: EditDigest,
    command: Vec<u8>,
    identity: [u8; 32],
    dependencies: [u8; 32],
    impact: String,
    _credit: ByteLease,
}

impl Proposal {
    pub(crate) async fn submit(mut self, writer: &SqliteWriter) -> NGResult<Assessed<Review>> {
        let Encoded {
            bytes: command,
            mut credit,
        } = self.command;
        let CommandProof {
            stored: identity,
            bytes,
        } = self.proof;
        if !self.credit.merge(&mut credit) || !self.credit.grow(bytes.saturating_add(262144)) {
            return Err(EngineeringError::Capacity("management draft encoding").into());
        }
        let impact = serde_json::to_string(&self.result.impact)?;
        if impact.len() > 262144 {
            return Err(EngineeringError::Limit {
                resource: "preview_bytes",
                requested: impact.len(),
                maximum: 262144,
            }
            .into());
        }
        let admission = WriteAdmission {
            class: WriteClass::Application,
            deadline: self.access.deadline,
            bytes: bytes + impact.len() + 4096,
            work: self.work,
        };
        let review = Review {
            version: DraftVersion {
                draft_id: Uuid::new_v4(),
                revision: 1,
            },
            preview_id: Uuid::new_v4().try_into()?,
            expires_ms: now_ms() + i64::from(self.limits.preview_ttl_secs) * 1000,
            digest: self.result.digest,
            impact: self.result.impact,
        };
        writer
            .submit(admission, || {
                Ok(Save {
                    history_bytes: self.history_bytes,
                    actor: self.access,
                    basis: self.basis,
                    limits: self.limits,
                    review,
                    content: self.result.content,
                    command,
                    identity,
                    dependencies: self.result.dependencies,
                    impact,
                    _credit: self.credit,
                })
            })
            .await
    }
}

#[derive(serde::Serialize)]
struct IntentRef<'a> {
    basis: &'a Basis,
    change: &'a ConfigurationChange,
}

#[async_trait]
impl WriteCommand for Save {
    type Output = Assessed<Review>;
    type Error = NGError;
    async fn execute(
        self,
        db: &DatabaseConnection,
        commit: WriteCommit,
    ) -> NGResult<Assessed<Review>> {
        let tx = begin_writer(db).await?;
        let result = self.store(&tx).await;
        commit.conclude(tx, result).await
    }
}

impl Save {
    async fn store(mut self, tx: &DatabaseTransaction) -> NGResult<Assessed<Review>> {
        authorize(tx, self.actor).await?;
        let owner = self.actor.session.user_id;
        let now = now_ms();
        if now >= self.review.expires_ms {
            return Err(conflict("edit review expired while queued"));
        }
        let request = self.basis.request_id.to_string();
        if let Some(row) = find(
            tx,
            "
            SELECT d.draft_id,d.request_digest,p.preview_id,p.digest,p.expires_ms
              FROM commissioning_draft d LEFT JOIN commissioning_preview p ON p.draft_id=d.draft_id
             WHERE d.owner=? AND d.request_id=?",
            [owner.into(), request.as_str().into()],
        )
        .await?
        {
            if row.digest("request_digest")? != self.content.0
                || row
                    .field::<Option<i64>>("expires_ms")?
                    .is_none_or(|v| v <= now)
                || row.digest("digest")? != self.review.digest.0
            {
                return Err(conflict(
                    "request identifier already has a different or stale review",
                ));
            }
            self.review.version.draft_id = row.id("draft_id")?;
            self.review.preview_id = row.id("preview_id")?.try_into()?;
            self.review.expires_ms = row.field("expires_ms")?;
            let storage = Storage::forecast(
                tx,
                self.review.preview_id,
                self.history_bytes,
                self.limits.max_source_bytes,
            )
            .await?;
            authorize(tx, self.actor).await?;
            return Ok(Assessed {
                review: self.review,
                storage,
            });
        }
        verify_heads(tx, &self.basis).await?;
        Activity::Editing
            .admit(tx, self.limits.max_drafts, owner, now)
            .await?;
        let draft = self.review.version.draft_id.to_string();
        let preview = self.review.preview_id.to_string();
        let expires = self.review.expires_ms;
        let description = serde_json::to_string(&self.review.impact.action)?;
        let fingerprint = self.content.0.to_vec();
        apply_one(
            tx,
            raw_sql!(
                Sqlite,
                r#"
            INSERT INTO commissioning_draft(
                draft_id,installation_id,owner,request_id,request_digest,protocol,
                revision,state,target,created_ms,expires_ms
            )
            SELECT {draft},installation_id,{owner},{request},{fingerprint},NULL,
                   1,'editing',{description},{now},{expires}
              FROM gateway_boot WHERE name='boot'
        "#
            ),
        )
        .await?;
        let scope = self.dependencies.to_vec();
        let hash = self.review.digest.0.to_vec();
        let impact = self.impact;
        apply_one(
            tx,
            raw_sql!(
                Sqlite,
                r#"
            INSERT INTO commissioning_preview(
                preview_id,draft_id,revision,quick,scope_digest,digest,impact,expires_ms
            ) VALUES({preview},{draft},1,1,{scope},{hash},{impact},{expires})
        "#
            ),
        )
        .await?;
        let policy = self.actor.policy_revision;
        // The original command can be a complete file import. Transfer it once.
        apply_one(
            tx,
            super::statement(
                r#"
            INSERT INTO commissioning_edit(preview_id,policy_revision,command,content_digest)
            VALUES(?1,?2,?3,?4)
        "#,
                [
                    preview.into(),
                    policy.into(),
                    self.command.into(),
                    self.identity.to_vec().into(),
                ],
            ),
        )
        .await?;
        Storage::finish(tx, Activity::Editing, self.limits.max_source_bytes).await?;
        let storage = Storage::forecast(
            tx,
            self.review.preview_id,
            self.history_bytes,
            self.limits.max_source_bytes,
        )
        .await?;
        if now_ms() >= expires {
            return Err(conflict("edit expired during staging"));
        }
        authorize(tx, self.actor).await?;
        Ok(Assessed {
            review: self.review,
            storage,
        })
    }
}

async fn verify_heads(tx: &DatabaseTransaction, basis: &Basis) -> NGResult<()> {
    if basis.channels.is_empty() {
        return Ok(());
    }
    let list = serde_json::to_string(&basis.channels)?;
    if find(
        tx,
        "
        SELECT 1 AS changed FROM json_each(?) v
          LEFT JOIN channel_configuration c ON c.channel_id=CAST(v.key AS INTEGER)
         WHERE c.desired_revision IS NOT CAST(v.value AS INTEGER) LIMIT 1",
        [list.into()],
    )
    .await?
    .is_some()
    {
        return Err(conflict(
            "the revision originally opened by this editor changed",
        ));
    }
    Ok(())
}

impl Evaluated {
    pub(crate) fn check(&self, approval: &Approved) -> NGResult<()> {
        approval.review.check(&approval.confirmation, now_ms())?;
        if self.content != approval.edit_digest {
            return Err(conflict("the confirmed edit body changed"));
        }
        if self.dependencies != approval.dependencies.0 {
            return Err(conflict("subscriptions, controls or feedback changed"));
        }
        if self.impact != approval.review.impact {
            return Err(conflict("configuration impact changed"));
        }
        if self.digest != approval.review.digest {
            return Err(conflict(
                "driver, topology, or session changed since review",
            ));
        }
        Ok(())
    }
}

/// The writer verifies the original command, installation and account before any mutation.
pub(crate) async fn guard(
    tx: &DatabaseTransaction,
    approval: &Approved,
    proof: CommandProof,
    change: &ConfigurationChange,
    ids: TopologyIds,
    limit: usize,
) -> NGResult<()> {
    let access = approval.authority;
    authorize(tx, access).await?;
    let review = &approval.review;
    let confirmation = &approval.confirmation;
    review.check(confirmation, now_ms())?;
    if IntentDigest(bounded_json(confirmation, 65536)?.0) != approval.intent_digest {
        return Err(conflict("invalid management confirmation"));
    }
    let record=find(tx,"
        SELECT d.request_digest,p.digest,p.scope_digest,p.expires_ms,m.policy_revision,m.content_digest,
               length(m.command) AS payload_bytes
          FROM commissioning_draft d JOIN gateway_boot b ON b.installation_id=d.installation_id
          JOIN commissioning_preview p ON p.draft_id=d.draft_id AND p.revision=d.revision
          JOIN commissioning_edit m ON m.preview_id=p.preview_id
         WHERE d.draft_id=? AND d.owner=? AND d.protocol IS NULL AND d.state='editing'
           AND p.preview_id=? AND d.expires_ms>? AND d.revision=?",
           [review.version.draft_id.to_string().into(),access.session.user_id.into(),
            review.preview_id.to_string().into(),now_ms().into(),review.version.revision.into()]).await?
        .ok_or_else(||conflict("the original management preview has expired or was consumed"))?;
    if record.field::<i64>("policy_revision")? != access.policy_revision {
        return Err(conflict("edit authorization changed"));
    }
    if record.digest("request_digest")? != approval.edit_digest.0
        || record.digest("digest")? != review.digest.0
        || record.field::<i64>("expires_ms")? != review.expires_ms
    {
        return Err(conflict("the stored review changed"));
    }
    let id = review.preview_id.to_string();
    let CommandProof {
        stored: content,
        bytes,
    } = proof;
    if usize::try_from(record.field::<i64>("payload_bytes")?)? != bytes
        || record.digest("content_digest")? != content
    {
        return Err(conflict("the command is not the one approved"));
    }
    // Check the current bytes, even if a replacement kept all lengths and the stored digest.
    let _temporary = approval
        .storage
        .budget()
        .reserve(bytes)
        .ok_or(EngineeringError::Capacity("management command recheck"))?;
    let saved = Payload::find_by_statement(raw_sql!(
        Sqlite,
        "SELECT command FROM commissioning_edit WHERE preview_id={id}"
    ))
    .one(tx)
    .await
    .map_err(StorageError::database)?
    .ok_or_else(|| conflict("command was retired"))?;
    if <[u8; 32]>::from(Sha256::digest(saved.command)) != content {
        return Err(conflict("the stored command changed before publication"));
    }
    let channels = approval.basis.channels.keys().copied().collect();
    if ConfigurationMutation::affected_channels(change, tx).await? != channels {
        return Err(conflict("edit moved between channels"));
    }
    verify_heads(tx, &approval.basis).await?;
    if TopologyIds::projected(tx, change).await? != ids {
        return Err(conflict("the reviewed allocation is no longer available"));
    }
    if dependencies(tx, &channels, limit, None).await?.proof != approval.dependencies.0
        || record.digest("scope_digest")? != approval.dependencies.0
    {
        return Err(conflict("applications or control bindings changed"));
    }
    if find(
        tx,
        "SELECT 1 AS used FROM configuration_change WHERE change_id=? OR draft_id=?",
        [
            confirmation.change_id.to_string().into(),
            review.version.draft_id.to_string().into(),
        ],
    )
    .await?
    .is_some()
    {
        return Err(conflict("the change or edit was already submitted"));
    }
    Ok(())
}

/// A revision receipt exists for every affected channel including removals.
/// Protocol-neutral drivers keep a digest witness without unreviewed driver-private fields.
pub(crate) async fn finish(
    tx: &DatabaseTransaction,
    approval: &Approved,
    available: &BTreeMap<i32, [u8; 32]>,
    deleted: &BTreeSet<i32>,
    mut enrollment: BTreeMap<i32, Enrollment>,
) -> NGResult<()> {
    let now = now_ms();
    let review = &approval.review;
    review.check(&approval.confirmation, now)?;
    let key = approval.confirmation.change_id.to_string();
    let recording = Recording::begin(
        tx,
        approval.authority,
        Activity::Editing,
        &approval.confirmation,
        approval.intent_digest,
    )
    .await?;
    for channel in &review.impact.channels {
        let id = channel.channel_id;
        let revision = i64::from(channel.target);
        let prior = channel.expected.map(i64::from);
        let applied = channel.applied.map(i64::from);
        let strategy = strategy(channel.activation);
        if deleted.contains(&id) != (channel.activation == Activation::Removed) {
            return Err(conflict("unexpected removal footprint"));
        }
        if find(
            tx,
            "SELECT 1 FROM channel_revision WHERE channel_id=? AND revision=?",
            [id.into(), revision.into()],
        )
        .await?
        .is_none()
        {
            let content = witness(channel, review.digest)?;
            let hash: [u8; 32] = Sha256::digest(&content).into();
            let fingerprint = match available.get(&id) {
                Some(value) => *value,
                None if deleted.contains(&id) => hash,
                _ => return Err(conflict("missing topology revision")),
            };
            let content_bytes = i64::try_from(content.len())?;
            let topology = fingerprint.to_vec();
            let digest = hash.to_vec();
            apply_one(tx,raw_sql!(Sqlite,r#"
                INSERT INTO channel_revision(channel_id,revision,topology_digest,content_digest,content,content_bytes,created_ms)
                VALUES ({id},{revision},{topology},{digest},{content},{content_bytes},{now})
            "#)).await?;
        }
        let members = enrollment
            .remove(&id)
            .ok_or_else(|| conflict("missing reviewed enrollment"))?;
        let destinations = members.applications()?;
        apply_one(
            tx,
            raw_sql!(
                Sqlite,
                r#"
            INSERT INTO configuration_change_channel(
                change_id,channel_id,desired,applications,prior_desired,prior_applied,strategy)
            VALUES ({key},{id},{revision},{destinations},{prior},{applied},{strategy})
        "#
            ),
        )
        .await?;
        members.install(tx, &key, id, revision).await?;
    }
    if !enrollment.is_empty() {
        return Err(conflict("unreviewed verification channels"));
    }
    recording.seal(approval.max_source_bytes).await
}
