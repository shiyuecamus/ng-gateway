//! Keyset reads over the committed commissioning catalog.

use super::{conflict, digest, uuid, verification::read::RunRecord};
use crate::persistence::configuration_state::ConfigurationState as StoredState;
use futures_util::TryStreamExt;
use ng_gateway_domain::{
    domain::{
        commissioning::{
            iec61850::MappingRef,
            publication::{
                ChangeId, ChannelResult, DependencyDigest, IntentDigest, Preview, Receipt,
                ReviewDigest,
            },
            verification::Summary as VerificationSummary,
            Brief, Draft, DraftPage, DraftVersion, List, Source,
        },
        configuration::{ConfigurationRevision, ConfigurationState},
    },
    error::{engineering::EngineeringError, storage::StorageError, NGError, NGResult},
};
use ng_gateway_sdk::engineering::AssetDigest;
use sea_orm::{raw_sql, DatabaseTransaction, FromQueryResult, Statement, StreamTrait};
use uuid::Uuid;

/// Detail and directory use the same installation, owner and expiry predicates.
/// An optional mapping is either complete and source-backed, or entirely absent.
#[derive(FromQueryResult)]
struct StoredDraft {
    draft_id: String,
    protocol: String,
    channel_id: Option<i32>,
    device_id: Option<i32>,
    base_revision: Option<i64>,
    revision: i64,
    target: String,
    expires_ms: i64,
    change_id: Option<String>,
    selected: i64,
    mapping: Option<String>,
    intent: Option<Vec<u8>>,
    binding: Option<Vec<u8>>,
    asset_digest: Option<String>,
    mapped: Option<i64>,
}

impl TryFrom<StoredDraft> for Draft {
    type Error = NGError;
    fn try_from(row: StoredDraft) -> NGResult<Self> {
        let engineering = match (
            row.mapping,
            row.intent,
            row.binding,
            row.asset_digest,
            row.mapped,
        ) {
            (None, None, None, None, None) => None,
            (Some(source), Some(intent), Some(binding), Some(asset), Some(count)) => {
                Some(MappingRef {
                    source_id: uuid(&source)?,
                    asset: asset.parse().map_err(|_| {
                        EngineeringError::Integrity("invalid stored engineering asset")
                    })?,
                    points: usize::try_from(count)?,
                    intent: digest(intent)?,
                    binding: digest(binding)?,
                })
            }
            _ => return Err(EngineeringError::Integrity("incomplete engineering mapping").into()),
        };
        Ok(Self {
            version: DraftVersion {
                draft_id: uuid(&row.draft_id)?,
                revision: row.revision,
            },
            protocol: row
                .protocol
                .parse()
                .map_err(|_| EngineeringError::Integrity("unknown draft protocol"))?,
            channel_id: row.channel_id,
            device_id: row.device_id,
            base_revision: row.base_revision,
            target: serde_json::from_str(&row.target).map_err(StorageError::database)?,
            engineering,
            change_id: row.change_id.as_deref().map(uuid).transpose()?,
            expires_ms: row.expires_ms,
            selected: usize::try_from(row.selected)?,
        })
    }
}

/// Foreign and expired records are indistinguishable from unknown IDs.
pub(super) async fn one(db: &DatabaseTransaction, owner: i32, id: Uuid) -> NGResult<Draft> {
    let key = id.to_string();
    let now = super::now_ms();
    StoredDraft::find_by_statement(raw_sql!(Sqlite,r#"
        SELECT d.draft_id,d.protocol,d.channel_id,d.device_id,d.base_revision,d.revision,
               d.target,d.expires_ms,c.change_id,e.source_id AS mapping,e.intent,e.binding,
               s.asset_digest,s.entries AS mapped,
               (SELECT coalesce(sum(i.selected),0) FROM commissioning_intent AS i
                 WHERE i.draft_id=d.draft_id) AS selected
          FROM commissioning_draft AS d
          JOIN gateway_boot AS b ON b.installation_id=d.installation_id
          LEFT JOIN configuration_change AS c ON c.draft_id=d.draft_id AND c.draft_revision=d.revision
          LEFT JOIN commissioning_iec61850 AS e ON e.draft_id=d.draft_id
          LEFT JOIN commissioning_source AS s
            ON s.source_id=e.source_id AND s.draft_id=d.draft_id AND s.sealed=1
         WHERE d.draft_id={key} AND d.owner={owner} AND d.protocol IS NOT NULL
           AND (d.state='published' OR (d.state='editing' AND d.expires_ms>{now}))
    "#)).one(db).await.map_err(StorageError::database)?
        .ok_or(EngineeringError::NotFound("commissioning record"))?.try_into()
}

#[derive(FromQueryResult)]
struct Summary {
    serial: i64,
    draft_id: String,
    revision: i64,
    protocol: String,
    channel_id: Option<i32>,
    device_id: Option<i32>,
    name: Option<String>,
    restored: Option<i64>,
    expires_ms: i64,
    change_id: Option<String>,
    selected: i64,
}

impl TryFrom<Summary> for Brief {
    type Error = NGError;
    fn try_from(row: Summary) -> NGResult<Self> {
        if row.serial <= 0
            || row.revision <= 0
            || row.name.as_ref().is_some_and(|name| name.len() > 4096)
            || row.restored.is_some_and(|v| v < 1)
        {
            return Err(EngineeringError::Integrity("invalid commissioning summary").into());
        }
        Ok(Self {
            version: DraftVersion {
                draft_id: uuid(&row.draft_id)?,
                revision: row.revision,
            },
            restored_from: row.restored,
            change: row.change_id.as_deref().map(uuid).transpose()?,
            protocol: row
                .protocol
                .parse()
                .map_err(|_| EngineeringError::Integrity("unknown draft protocol"))?,
            channel: row.channel_id,
            device: row.device_id,
            name: row.name,
            expires_ms: row.expires_ms,
            selected: u32::try_from(row.selected)?,
        })
    }
}

const DIRECTORY_LIMIT: usize = 32;

/// Seek publication history separately from live work. Only the shortlisted
/// primary keys can load targets, memberships and original source provenance.
/// Both indexes are required parts of the installed format. Under stale
/// statistics SQLite otherwise selects a reverse table walk across every
/// hidden edit before finding even the first visible publication.
fn directory_statement(owner: i32, list: List, now: i64) -> NGResult<Statement> {
    let (published, ceiling, limit) = match list {
        List::Recent => (true, i64::MAX, DIRECTORY_LIMIT),
        List::Editable { before: None } => (false, i64::MAX, DIRECTORY_LIMIT + 1),
        List::Editable { before: Some(end) } if end > 0 => (false, end - 1, DIRECTORY_LIMIT + 1),
        List::Editable { .. } => return Err(conflict("invalid draft continuation")),
    };
    let limit = i64::try_from(limit)?;
    Ok(raw_sql!(
        Sqlite,
        r#"
        WITH visible(serial) AS MATERIALIZED (
            SELECT serial
              FROM commissioning_draft INDEXED BY commissioning_recent
             WHERE {published} AND owner={owner}
               AND installation_id=(SELECT installation_id FROM gateway_boot WHERE name='boot')
               AND state='published' AND protocol IS NOT NULL
             UNION ALL
            SELECT serial
              FROM commissioning_draft INDEXED BY commissioning_open
             WHERE owner={owner}
               AND installation_id=(SELECT installation_id FROM gateway_boot WHERE name='boot')
               AND state='editing' AND protocol IS NOT NULL
               AND expires_ms>{now} AND serial<={ceiling}
             ORDER BY serial DESC LIMIT {limit}
        )
        SELECT d.serial,d.draft_id,d.revision,d.protocol,d.channel_id,d.device_id,
               d.expires_ms,c.change_id,
               coalesce(json_extract(d.target,'$.channel.name'),
                        json_extract(d.target,'$.devices[0].name')) AS name,
               json_extract(d.target,'$.restoration.target.revision') AS restored,
               (SELECT coalesce(sum(i.selected),0)
                  FROM commissioning_intent AS i
                 WHERE i.draft_id=d.draft_id) + coalesce(s.entries,0) AS selected
          FROM visible AS v
         CROSS JOIN commissioning_draft AS d ON d.serial=v.serial
          LEFT JOIN configuration_change AS c ON c.draft_id=d.draft_id AND c.draft_revision=d.revision
          LEFT JOIN commissioning_iec61850 AS e ON e.draft_id=d.draft_id
          LEFT JOIN commissioning_source AS s
            ON s.source_id=e.source_id AND s.draft_id=d.draft_id AND s.sealed=1
         ORDER BY v.serial DESC
    "#
    ))
}

/// Later inserts cannot reappear behind an issued continuation.
pub(super) async fn directory(
    tx: &DatabaseTransaction,
    owner: i32,
    list: List,
    now: i64,
) -> NGResult<DraftPage> {
    let query = directory_statement(owner, list, now)?;
    let mut rows = Summary::find_by_statement(query)
        .all(tx)
        .await
        .map_err(StorageError::database)?;
    let before = if rows.len() > DIRECTORY_LIMIT {
        rows.truncate(DIRECTORY_LIMIT);
        rows.last().map(|row| row.serial)
    } else {
        None
    };
    let items = rows
        .into_iter()
        .map(Brief::try_from)
        .collect::<NGResult<Vec<_>>>()?;
    Ok(DraftPage { items, before })
}

#[cfg(test)]
mod directory;

/// Assert the original snapshot before traversing another page or mutation.
pub(super) async fn check(
    db: &DatabaseTransaction,
    owner: i32,
    version: DraftVersion,
) -> NGResult<()> {
    let now = super::now_ms();
    let key = version.draft_id.to_string();
    #[derive(FromQueryResult)]
    struct Current {
        revision: i64,
    }
    let active = Current::find_by_statement(raw_sql!(
        Sqlite,
        r#"
        SELECT d.revision
          FROM commissioning_draft AS d
          JOIN gateway_boot AS b ON b.installation_id=d.installation_id
         WHERE d.draft_id={key} AND d.owner={owner} AND d.protocol IS NOT NULL
           AND (d.state='published' OR (d.state='editing' AND d.expires_ms>{now}))
    "#
    ))
    .one(db)
    .await
    .map_err(StorageError::database)?
    .ok_or(EngineeringError::NotFound("commissioning record"))?;
    if active.revision != version.revision {
        return Err(conflict(
            "draft revision changed; refresh the reviewed selection",
        ));
    }
    Ok(())
}

#[derive(FromQueryResult)]
struct StoredSource {
    source_id: String,
    kind: String,
    label: String,
    digest: Vec<u8>,
    asset_digest: Option<String>,
    scope: String,
    entries: i64,
    retired: i64,
    created_ms: i64,
    complete: bool,
    gaps: u32,
}

impl TryFrom<StoredSource> for Source {
    type Error = NGError;
    fn try_from(row: StoredSource) -> NGResult<Self> {
        let source = Self {
            id: uuid(&row.source_id)?,
            kind: row
                .kind
                .parse()
                .map_err(|_| EngineeringError::Integrity("invalid source kind"))?,
            label: row.label,
            digest: digest(row.digest)?,
            asset: row
                .asset_digest
                .map(|s| s.parse::<AssetDigest>().map_err(StorageError::database))
                .transpose()?,
            coverage: serde_json::from_str(&row.scope).map_err(StorageError::database)?,
            entries: usize::try_from(row.entries)?,
            retired: usize::try_from(row.retired)?,
            created_ms: row.created_ms,
        };
        if source.retired > source.entries
            || source.coverage.gaps != row.gaps
            || source.coverage.complete != row.complete
        {
            return Err(EngineeringError::Integrity("inconsistent source coverage").into());
        }
        Ok(source)
    }
}

/// Only sealed acquisitions are visible. Release each raw scope after decoding.
pub(super) async fn sources(
    db: &DatabaseTransaction,
    draft_id: Uuid,
    maximum: usize,
) -> NGResult<Vec<Source>> {
    let key = draft_id.to_string();
    let count = i64::try_from(maximum)?
        .checked_add(1)
        .ok_or(EngineeringError::Capacity("draft source count"))?;
    let query = raw_sql!(
        Sqlite,
        r#"
        SELECT source_id,kind,label,digest,asset_digest,scope,entries,retired,created_ms,complete,gaps
          FROM commissioning_source
         WHERE draft_id={key} AND sealed=1
         ORDER BY created_ms,source_id LIMIT {count}
    "#
    );
    let mut stream = db.stream_raw(query).await.map_err(StorageError::database)?;
    let mut rows = Vec::new();
    while let Some(row) = stream.try_next().await.map_err(StorageError::database)? {
        if rows.len() >= maximum {
            return Err(EngineeringError::Capacity("draft source count").into());
        }
        let stored = StoredSource::from_query_result(&row, "").map_err(StorageError::database)?;
        rows.push(stored.try_into()?);
    }
    Ok(rows)
}

#[derive(FromQueryResult)]
struct SavedPreview {
    preview_id: String,
    scope_digest: Vec<u8>,
    digest: Vec<u8>,
    impact: String,
    expires_ms: i64,
}

/// Read the reviewed facts in the same transaction that will publish the new head.
pub(crate) async fn preview(db: &DatabaseTransaction, version: DraftVersion) -> NGResult<Preview> {
    let id = version.draft_id.to_string();
    let revision = version.revision;
    let row = SavedPreview::find_by_statement(raw_sql!(
        Sqlite,
        r#"
        SELECT preview_id,scope_digest,digest,impact,expires_ms
          FROM commissioning_preview
         WHERE draft_id={id} AND revision={revision}
    "#
    ))
    .one(db)
    .await
    .map_err(StorageError::database)?
    .ok_or(EngineeringError::NotFound("commissioning record"))?;
    if row.expires_ms <= super::now_ms() {
        return Err(
            ng_gateway_domain::domain::commissioning::publication::Rejection::Expired.into(),
        );
    }
    Ok(Preview {
        document: None,
        id: uuid(&row.preview_id)?.try_into()?,
        version,
        scope_digest: DependencyDigest(digest(row.scope_digest)?),
        digest: ReviewDigest(digest(row.digest)?),
        impact: serde_json::from_str(&row.impact).map_err(StorageError::database)?,
        expires_ms: row.expires_ms,
    })
}

#[derive(FromQueryResult)]
struct ChangeRecord {
    draft_id: String,
    draft_revision: i64,
    committed_ms: i64,
    intent_digest: Vec<u8>,
    edit: Option<String>,
}

#[derive(FromQueryResult)]
struct ChannelStatus {
    channel_id: i32,
    desired: i64,
    desired_revision: Option<i64>,
    applied_revision: Option<i64>,
    state: Option<StoredState>,
    last_error: Option<String>,
    run_id: Option<String>,
}

impl ChannelStatus {
    fn resolve(self, change: ChangeId, window: Option<RunRecord>) -> NGResult<ChannelResult> {
        let revision = ConfigurationRevision::try_from(self.desired)
            .map_err(|_| EngineeringError::Integrity("invalid target revision in receipt"))?;
        let state = self.state.map(ConfigurationState::from);
        match (state, self.desired_revision) {
            (None, None) if self.applied_revision.is_none() && self.last_error.is_none() => {}
            (Some(current), Some(head)) if head >= i64::from(revision) => {
                current
                    .validate_stored(head, self.applied_revision, self.last_error.as_deref())
                    .map_err(|_| {
                        EngineeringError::Integrity("inconsistent channel revision in receipt")
                    })?;
            }
            _ => {
                return Err(
                    EngineeringError::Integrity("inconsistent channel head in receipt").into(),
                )
            }
        }
        let verification = window.map(VerificationSummary::try_from).transpose()?;
        if let Some(sample) = &verification {
            if sample.change_id != change
                || sample.attempt.channel_id != self.channel_id
                || sample.attempt.revision != u64::try_from(self.desired)?
            {
                return Err(
                    EngineeringError::Integrity("verification references another change").into(),
                );
            }
        }
        Ok(ChannelResult {
            channel_id: self.channel_id,
            target_revision: revision.into(),
            desired: self.desired_revision,
            applied: self.applied_revision,
            state,
            diagnostic: self.last_error,
            verification,
        })
    }
}

/// Resolve response loss against exactly the submission made by this account.
pub(super) async fn receipt(
    db: &DatabaseTransaction,
    owner: i32,
    change_id: ChangeId,
) -> NGResult<Option<Receipt>> {
    let key = change_id.to_string();
    let Some(change) = ChangeRecord::find_by_statement(raw_sql!(
        Sqlite,
        r#"
        SELECT c.draft_id,c.draft_revision,c.committed_ms,c.intent_digest,
               CASE WHEN d.protocol IS NULL THEN d.target END AS edit
          FROM configuration_change AS c
          JOIN commissioning_draft AS d ON d.draft_id=c.draft_id AND d.owner=c.owner
          JOIN gateway_boot AS b ON b.installation_id=d.installation_id
         WHERE c.change_id={key} AND c.owner={owner}
    "#
    ))
    .one(db)
    .await
    .map_err(StorageError::database)?
    else {
        return Ok(None);
    };
    let sql = raw_sql!(
        Sqlite,
        r#"
        SELECT c.channel_id,c.desired,h.desired_revision,h.applied_revision,h.state,h.last_error,
               v.run_id,v.change_id,v.revision,v.attempt,v.predecessor,v.started_ms,v.deadline_ms,
               v.finished_ms,v.expected,v.observed,v.qualified,v.gaps,
               v.state AS verification_state,a.boot_id,a.phase
          FROM configuration_change_channel AS c
          LEFT JOIN channel_configuration AS h ON h.channel_id=c.channel_id
          LEFT JOIN verification_run AS v ON v.run_id=(
              SELECT run_id FROM verification_run
               WHERE change_id=c.change_id AND channel_id=c.channel_id
               ORDER BY started_ms DESC,run_id DESC LIMIT 1
          )
          LEFT JOIN activation_attempt AS a
            ON a.channel_id=v.channel_id AND a.revision=v.revision AND a.attempt=v.attempt
         WHERE c.change_id={key}
         ORDER BY c.channel_id LIMIT 1025
    "#
    );
    let mut channels = Vec::new();
    let mut stream = db.stream_raw(sql).await.map_err(StorageError::database)?;
    while let Some(row) = stream.try_next().await.map_err(StorageError::database)? {
        if channels.len() >= 1024 {
            return Err(EngineeringError::Integrity("change channel footprint").into());
        }
        let head = ChannelStatus::from_query_result(&row, "").map_err(StorageError::database)?;
        // A malformed joined run must never be projected as an absent window.
        let run = head
            .run_id
            .as_ref()
            .map(|_| RunRecord::from_query_result(&row, ""))
            .transpose()
            .map_err(StorageError::database)?;
        channels.push(head.resolve(change_id, run)?);
    }
    if channels.is_empty() {
        return Err(EngineeringError::Integrity("empty change footprint").into());
    }
    Ok(Some(Receipt {
        edit: change
            .edit
            .as_deref()
            .map(serde_json::from_str)
            .transpose()?,
        change_id,
        version: DraftVersion {
            draft_id: uuid(&change.draft_id)?,
            revision: change.draft_revision,
        },
        committed_ms: change.committed_ms,
        intent_digest: IntentDigest(digest(change.intent_digest)?),
        channels,
    }))
}
