//! All draft writes run behind the same SQLite writer and transaction witness as publication.

pub(super) mod review;

use super::{
    apply_one, authorize, change_one, conflict, execute, find, required,
    selection::Choose,
    source::{self, Batch, Opening},
    storage::{Activity, Storage},
    SqliteCommissioning,
};
use crate::{
    persistence::begin_writer,
    writer::{WriteAdmission, WriteClass, WriteCommand, WriteCommit},
};
use async_trait::async_trait;
use ng_gateway_domain::{
    domain::commissioning::{
        invalid, limits::CommissioningSettings, Authority, DraftVersion, Edit, NewDraft, Target,
    },
    error::{
        engineering::EngineeringError,
        storage::{StorageError, WriterError},
        NGError, NGResult,
    },
};
use ng_gateway_models::commissioning::Protocol;
use ng_gateway_runtime::admission::ByteLease;
use ng_gateway_sdk::southward::opcua_client::Authentication;
use sea_orm::{raw_sql, ConnectionTrait, DatabaseConnection, DatabaseTransaction, FromQueryResult};
use serde::Deserialize;
use sha2::{Digest, Sha256};
use std::{collections::BTreeMap, mem::size_of, sync::Arc};
use uuid::Uuid;

/// Only compact validated bytes cross into the durable queue.
pub(super) enum Mutation {
    Create {
        request: Uuid,
        digest: [u8; 32],
        protocol: Protocol,
        channel: Option<i32>,
        device: Option<i32>,
        empty: bool,
        target: String,
    },
    Edit(DraftVersion, Change),
}

/// Draft edits, including invisible staging operations.
pub(super) enum Change {
    Target(String),
    Map {
        reference: ng_gateway_domain::domain::commissioning::iec61850::MappingRef,
        request: String,
        target: String,
    },
    ClearMapping,
    Begin(Opening),
    Append(Batch),
    Seal(Uuid),
    Selection(Choose),
    Close,
}

/// Keep the original data credit until the writer finishes, even on HTTP cancellation.
struct Command {
    access: Authority,
    limits: Arc<CommissioningSettings>,
    mutation: Mutation,
    _owner: ByteLease,
}

/// Bound retained target JSON separately from the input body.
fn encode_target(target: &Target) -> NGResult<String> {
    let body = serde_json::to_string(target)?;
    if body.len() > 262144 {
        return Err(EngineeringError::Capacity("draft device and channel bytes").into());
    }
    Ok(body)
}

impl Mutation {
    /// Resolve idempotency by normalized input, including initial channel and device scope.
    pub(super) fn create(mut draft: NewDraft) -> NGResult<Self> {
        if draft.request_id.is_nil()
            || draft.channel_id.is_some_and(|id| id <= 0)
            || draft
                .device_id
                .is_some_and(|id| id <= 0 || draft.channel_id.is_none())
        {
            return Err(invalid("invalid draft creation scope"));
        }
        if draft.target.restoration.is_some() {
            return Err(invalid(
                "restoration source must be issued by the installation",
            ));
        }
        let digest = Sha256::digest(serde_json::to_vec(&draft)?).into();
        draft.target.restoration = draft.restore.map(|target| {
            ng_gateway_domain::domain::commissioning::history::Reference {
                target,
                source: Uuid::new_v4(),
            }
        });
        draft.target.validate(draft.channel_id, draft.device_id)?;
        let target = encode_target(&draft.target)?;
        Ok(Self::Create {
            empty: draft.target.devices.is_empty()
                && draft.target.channel.is_none()
                && draft.target.restoration.is_none(),
            request: draft.request_id,
            digest,
            protocol: draft.protocol,
            channel: draft.channel_id,
            device: draft.device_id,
            target,
        })
    }

    /// Parsing, page encoding and hashing happen before writer admission.
    pub(super) async fn edit(
        store: &SqliteCommissioning,
        access: Authority,
        version: DraftVersion,
        edit: Edit,
    ) -> NGResult<Self> {
        if version.draft_id.is_nil() || version.revision <= 0 {
            return Err(invalid("invalid draft version"));
        }
        let op = match edit {
            Edit::Target(target) => {
                if target.restoration.is_some() {
                    return Err(invalid("a historical source cannot be edited"));
                }
                Change::Target(encode_target(&target)?)
            }
            Edit::BeginSource(source) => Change::Begin(Opening::prepare(source)?),
            Edit::Append {
                source_id,
                after,
                rows,
            } => Change::Append(Batch::prepare(source_id, after, rows)?),
            Edit::Seal(id) => Change::Seal(id),
            Edit::Map {
                reference,
                request,
                target,
            } => {
                if request.len() > 64 * 1024 * 1024
                    || request.len() > store.writer.application_byte_limit()
                    || request.is_empty()
                {
                    return Err(EngineeringError::Capacity("normalized IEC 61850 proposal").into());
                }
                if reference.source_id.is_nil()
                    || reference.intent != <[u8; 32]>::from(Sha256::digest(request.as_bytes()))
                {
                    return Err(invalid("invalid normalized proposal identity"));
                }
                Change::Map {
                    reference,
                    request,
                    target: encode_target(&target)?,
                }
            }
            Edit::ClearMapping => Change::ClearMapping,
            Edit::Abandon(_) => return Err(invalid("staged sources use bounded retirement")),
            Edit::Resolve(choice) => {
                Change::Selection(Choose::resolve(store, access, version, choice).await?)
            }
            Edit::Select(change) => {
                Change::Selection(Choose::prepare(store, access, version, change).await?)
            }
            Edit::Close => Change::Close,
        };
        Ok(Self::Edit(version, op))
    }

    /// Actual owned capacities plus the maximum SQL row work admitted for this mutation.
    fn footprint(&self) -> (usize, usize) {
        let (bytes, rows) = match self {
            Self::Create { target, .. } | Self::Edit(_, Change::Target(target)) => {
                (target.capacity(), 1024)
            }
            Self::Edit(_, Change::Begin(open)) => {
                (open.coverage.capacity() + open.label.capacity(), 1)
            }
            Self::Edit(_, Change::Append(batch)) => (batch.rows.capacity(), batch.count),
            Self::Edit(_, Change::Selection(change)) => (change.bytes, change.work()),
            Self::Edit(
                _,
                Change::Map {
                    target, request, ..
                },
            ) => (request.capacity() + target.capacity(), 1028),
            Self::Edit(_, Change::Close | Change::Seal(_) | Change::ClearMapping) => (0, 1),
        };
        (
            bytes.saturating_add(size_of::<Command>()),
            rows.saturating_add(bytes.div_ceil(1024)).saturating_add(12),
        )
    }
}

impl SqliteCommissioning {
    /// Do not take completion-class credits for human engineering work.
    pub(super) async fn submit(
        &self,
        access: Authority,
        mutation: Mutation,
    ) -> NGResult<DraftVersion> {
        let (bytes, work) = mutation.footprint();
        let admission = WriteAdmission {
            class: WriteClass::Application,
            bytes,
            work,
            deadline: access.deadline,
        };
        self.writer
            .submit(admission, || {
                Ok(Command {
                    access,
                    limits: Arc::clone(&self.limits),
                    mutation,
                    _owner: self.writer.retain_input(bytes)?,
                })
            })
            .await
    }
}

#[async_trait]
impl WriteCommand for Command {
    type Output = DraftVersion;
    type Error = NGError;

    async fn execute(self, db: &DatabaseConnection, commit: WriteCommit) -> NGResult<DraftVersion> {
        let tx = begin_writer(db).await?;
        let result=async{
            authorize(&tx,self.access).await?;
            let owner=self.access.session.user_id;
            let now=crate::commissioning::now_ms();
            let expires=now.checked_add(i64::from(self.limits.draft_ttl_secs)*1000).ok_or(WriterError::TooLarge)?;
            let version=match self.mutation{
                Mutation::Create{request,digest,protocol,channel,device,empty,target}=>{
                    if let Some(row)=find(&tx,
                        "SELECT draft_id,revision,request_digest,state,expires_ms FROM commissioning_draft WHERE owner=? AND request_id=?",
                        [owner.into(),request.to_string().into()]).await?{
                        if row.digest("request_digest")?!=digest{return Err(conflict("draft request identifier reused for different input"));}
                        match row.field::<String>("state")?.as_str(){
                            "published"=>{},
                            "editing" if row.field::<i64>("expires_ms")?>super::now_ms()=>{},
                            _=>return Err(conflict("the original draft is no longer editable")),
                        }
                        return Ok(DraftVersion{draft_id:row.id("draft_id")?,revision:row.field("revision")?});
                    }
                    Activity::Onboarding.admit(&tx,self.limits.max_drafts,owner,now).await?;
                    let expires=if empty {
                        expires.min(now+i64::from(self.limits.preview_ttl_secs.max(60))*1000)
                    } else {expires};
                    let base=if let Some(id)=channel{
                        let row=required(&tx,"SELECT h.desired_revision FROM channel c
                            JOIN driver d ON d.id=c.driver_id JOIN channel_configuration h ON h.channel_id=c.id
                            WHERE c.id=? AND d.driver_type=? AND (? IS NULL OR EXISTS(
                            SELECT 1 FROM device WHERE id=? AND channel_id=c.id))",
                            [id.into(),protocol.as_str().into(),device.into(),device.into()]).await?;
                        Some(row.field::<i64>("desired_revision")?)
                    }else{None};
                    validate_devices(&tx,&target,channel,device,protocol).await?;
                    let draft_id=Uuid::new_v4();
                    let draft=draft_id.to_string();
                    let request=request.to_string();
                    let digest=digest.to_vec();
                    let kind=protocol.as_str();
                    apply_one(&tx,raw_sql!(Sqlite,r#"
                        INSERT INTO commissioning_draft(
                            draft_id,installation_id,owner,request_id,request_digest,protocol,channel_id,
                            device_id,base_revision,revision,state,target,created_ms,expires_ms
                        )
                        SELECT {draft},installation_id,{owner},{request},{digest},{kind},{channel},
                               {device},{base},1,'editing',{target},{now},{expires}
                          FROM gateway_boot WHERE name='boot'
                    "#)).await?;
                    Storage::finish(&tx,Activity::Onboarding,self.limits.max_source_bytes).await?;
                    DraftVersion{draft_id,revision:1}
                }
                Mutation::Edit(version,op)=>op.apply(&tx,owner,version,expires,&self.limits).await?,
            };
            authorize(&tx,self.access).await?;
            Ok(version)
        }.await;
        commit.conclude(tx, result).await
    }
}

/// Check existing device references as a set, not one query per device.
async fn validate_devices(
    tx: &DatabaseTransaction,
    target: &str,
    channel: Option<i32>,
    device: Option<i32>,
    protocol: Protocol,
) -> NGResult<()> {
    let settings: Target = serde_json::from_str(target)?;
    settings.validate(channel, device)?;
    if let Some(connection) = settings.channel {
        if protocol == Protocol::OpcUa {
            if let Some(auth) = connection.driver_config.get("auth") {
                Authentication::deserialize(auth)
                    .map_err(|_| invalid("expected a local OPC UA credential reference"))?;
            }
        }
        required(
            tx,
            "SELECT id FROM driver WHERE id=? AND driver_type=?",
            [connection.driver_id.into(), protocol.as_str().into()],
        )
        .await?;
    }
    if let Some(channel_id) = channel {
        if let Some(binding) = settings.restoration {
            let restore = binding.target;
            if find(tx,"SELECT 1 FROM channel_configuration h JOIN channel_revision v ON v.channel_id=h.channel_id
                WHERE h.channel_id=? AND h.desired_revision=? AND v.revision=? AND v.content_digest=?",
                [channel_id.into(),restore.head.into(),restore.revision.into(),restore.digest.to_vec().into()]).await?.is_none(){
                return Err(conflict("the historical version or the installed head changed"));
            }
        }
        let mismatch = find(
            tx,
            "SELECT 1 FROM json_each(?,'$.devices') t LEFT JOIN device d
            ON d.id=json_extract(t.value,'$.device_id') AND d.channel_id=?
            WHERE json_extract(t.value,'$.device_id') IS NOT NULL AND d.id IS NULL LIMIT 1",
            [target.into(), channel_id.into()],
        )
        .await?;
        if mismatch.is_some() {
            return Err(conflict("draft references a device outside its channel"));
        }
    }
    Ok(())
}

/// A reference identifies one device within the draft. A rename may keep the
/// selection; reusing the same reference for a different station never can.
async fn preserve_selected_targets(
    tx: &DatabaseTransaction,
    id: &str,
    proposed: &str,
) -> NGResult<()> {
    let Some(current) = find(
        tx,
        "SELECT target FROM commissioning_draft WHERE draft_id=?
        AND EXISTS(SELECT 1 FROM commissioning_intent WHERE draft_id=?)",
        [id.into(), id.into()],
    )
    .await?
    else {
        return Ok(());
    };
    let prior: Target = current.json("target")?;
    let next: Target = serde_json::from_str(proposed)?;
    if let Some(before) = prior.channel {
        if next.channel.as_ref().is_none_or(|after| {
            before.driver_id != after.driver_id || before.driver_config != after.driver_config
        }) {
            return Err(conflict(
                "unselect affected rows before changing the channel or endpoint",
            ));
        }
    }
    let devices = next
        .devices
        .iter()
        .map(|target| (target.local_ref.as_str(), target))
        .collect::<BTreeMap<_, _>>();
    let changed = prior
        .devices
        .iter()
        .filter_map(|before| {
            devices
                .get(before.local_ref.as_str())
                .is_none_or(|after| {
                    before.device_id != after.device_id
                        || before.driver_config != after.driver_config
                })
                .then_some(&before.local_ref)
        })
        .collect::<Vec<_>>();
    if changed.is_empty() {
        return Ok(());
    }
    let affected = serde_json::to_string(&changed)?;
    let proof = raw_sql!(
        Sqlite,
        r#"
        SELECT 1 FROM commissioning_intent AS i
         CROSS JOIN json_each(i.choices) AS choice
         WHERE i.draft_id={id}
           AND json_extract(choice.value,'$.device_ref') IN (SELECT value FROM json_each({affected}))
         LIMIT 1
    "#
    );
    if tx
        .query_one_raw(proof)
        .await
        .map_err(StorageError::database)?
        .is_some()
    {
        return Err(conflict(
            "unselect affected rows before removing or rebinding the selected device",
        ));
    }
    Ok(())
}

#[derive(FromQueryResult)]
struct TargetRecord {
    revision: i64,
    channel_id: Option<i32>,
    device_id: Option<i32>,
    protocol: String,
    expires_ms: i64,
    restoring: bool,
}

impl TargetRecord {
    async fn current(tx: &DatabaseTransaction, owner: i32, v: DraftVersion) -> NGResult<Self> {
        let id = v.draft_id.to_string();
        let now = super::now_ms();
        let row = TargetRecord::find_by_statement(raw_sql!(
            Sqlite,
            r#"
            SELECT d.revision,d.channel_id,d.device_id,d.protocol,d.expires_ms,
                   json_type(d.target,'$.restoration') IS NOT NULL AS restoring
              FROM commissioning_draft AS d
              JOIN gateway_boot AS b ON b.installation_id=d.installation_id
             WHERE d.draft_id={id} AND d.owner={owner} AND d.protocol IS NOT NULL
               AND d.state='editing' AND d.expires_ms>{now}
        "#
        ))
        .one(tx)
        .await
        .map_err(StorageError::database)?
        .ok_or(EngineeringError::NotFound("commissioning record"))?;
        if row.revision != v.revision {
            return Err(conflict("stale commissioning edit"));
        }
        Ok(row)
    }
}

impl Change {
    /// All edits except staging advance the revision exactly once.
    async fn apply(
        self,
        tx: &DatabaseTransaction,
        owner: i32,
        v: DraftVersion,
        expires: i64,
        limits: &CommissioningSettings,
    ) -> NGResult<DraftVersion> {
        let id = v.draft_id.to_string();
        let row = TargetRecord::current(tx, owner, v).await?;
        if row.restoring && !matches!(self, Self::Close) {
            return Err(conflict(
                "a historical proposal cannot be edited or used for discovery",
            ));
        }
        let protocol = row
            .protocol
            .parse::<Protocol>()
            .map_err(|_| EngineeringError::Integrity("invalid draft protocol"))?;
        let deadline = row.expires_ms;
        let retain = |expiry| {
            if super::now_ms() >= expiry {
                Err(conflict("draft expired during staging"))
            } else {
                Ok(v)
            }
        };
        let replacement = match &self {
            Self::Map { .. } | Self::Target(_) | Self::Selection(_) => {
                Some(Storage::read(tx).await?)
            }
            Self::Begin(_) | Self::Append(_) | Self::Seal(_) | Self::ClearMapping | Self::Close => {
                None
            }
        };
        match self {
            Self::Begin(open) => {
                open.begin(tx, v, limits).await?;
                return retain(deadline);
            }
            Self::Append(batch) => {
                batch.append(tx, v, limits).await?;
                return retain(deadline);
            }
            Self::Seal(source_id) => source::seal(tx, v, source_id).await?,
            Self::ClearMapping => {
                change_one(
                    tx,
                    "DELETE FROM commissioning_iec61850 WHERE draft_id=?",
                    [id.clone().into()],
                )
                .await?;
            }
            Self::Map {
                reference,
                request,
                target,
            } => {
                if protocol != Protocol::Iec61850 {
                    return Err(invalid("IEC mapping requires an IEC 61850 draft"));
                }
                preserve_selected_targets(tx, &id, &target).await?;
                validate_devices(
                    tx,
                    &target,
                    row.channel_id,
                    row.device_id,
                    Protocol::Iec61850,
                )
                .await?;
                source::seal(tx, v, reference.source_id).await?;
                let source = reference.source_id.to_string();
                let intent = reference.intent.to_vec();
                let binding = reference.binding.to_vec();
                let asset = reference.asset.to_string();
                let points = i64::try_from(reference.points)?;
                apply_one(
                    tx,
                    raw_sql!(
                        Sqlite,
                        r#"
                    INSERT INTO commissioning_iec61850(draft_id,source_id,intent,binding,proposal)
                    SELECT draft_id,source_id,{intent},{binding},{request}
                      FROM commissioning_source
                     WHERE draft_id={id} AND source_id={source} AND sealed=1
                       AND kind IN ('scl','mms') AND asset_digest={asset} AND entries={points}
                    ON CONFLICT(draft_id) DO UPDATE SET
                       source_id=excluded.source_id,intent=excluded.intent,
                       binding=excluded.binding,proposal=excluded.proposal
                "#
                    ),
                )
                .await?;
                change_one(
                    tx,
                    "UPDATE commissioning_draft SET target=? WHERE draft_id=?",
                    [target.into(), id.clone().into()],
                )
                .await?;
            }
            Self::Target(target) => {
                preserve_selected_targets(tx, &id, &target).await?;
                validate_devices(tx, &target, row.channel_id, row.device_id, protocol).await?;
                change_one(
                    tx,
                    "UPDATE commissioning_draft SET target=? WHERE draft_id=?",
                    [target.into(), id.clone().into()],
                )
                .await?;
            }
            Self::Selection(choice) => choice.apply(tx, v).await?,
            Self::Close => {
                change_one(
                    tx,
                    "UPDATE commissioning_draft SET state='closed' WHERE draft_id=?",
                    [id.clone().into()],
                )
                .await?;
            }
        }
        let revision = v.revision.checked_add(1).ok_or(WriterError::TooLarge)?;
        execute(
            tx,
            "DELETE FROM commissioning_preview WHERE draft_id=?",
            [id.clone().into()],
        )
        .await?;
        let expected = v.revision;
        let cutoff = super::now_ms();
        apply_one(
            tx,
            raw_sql!(
                Sqlite,
                r#"
            UPDATE commissioning_draft SET revision={revision},expires_ms={expires}
             WHERE draft_id={id} AND revision={expected} AND expires_ms>{cutoff}
        "#
            ),
        )
        .await?;
        if let Some(before) = replacement {
            before.replace(tx, limits.max_source_bytes).await?;
        }
        Ok(DraftVersion {
            draft_id: v.draft_id,
            revision,
        })
    }
}
