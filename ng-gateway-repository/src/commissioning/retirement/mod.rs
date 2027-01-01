//! Retire only demonstrably unreachable staging data. Yield the writer between pages.

#[cfg(test)]
mod expiry;
#[cfg(test)]
mod history_cost;

use super::{change_one, execute, find, prune, SqliteCommissioning};
use crate::{
    persistence::begin_writer,
    writer::{WriteAdmission, WriteClass, WriteCommand, WriteCommit},
};
use async_trait::async_trait;
use ng_gateway_domain::{
    domain::commissioning::DraftVersion,
    error::{
        engineering::EngineeringError,
        storage::{StorageError, WriterError},
        NGError, NGResult,
    },
};
use ng_gateway_runtime::admission::ByteLease;
use sea_orm::{raw_sql, DatabaseConnection, DatabaseTransaction, FromQueryResult};
use uuid::Uuid;

/// Keep rollback and busy time bounded even for a large cancelled upload.
const PAGE: usize = 256;
/// Bounds modified content, independent of the writer's retained in-memory command.
const CHANGED_BYTES: i64 = 1024 * 1024;

#[derive(FromQueryResult)]
struct Charge {
    ordinal: i64,
    charge: i64,
}

/// Seek a draft first. Neither branch can visit a published source.
const ABANDONED: &str = "
    SELECT d.draft_id,
           (SELECT s.source_id FROM commissioning_source AS s WHERE s.draft_id=d.draft_id
             ORDER BY s.source_id LIMIT 1) AS source_id
      FROM commissioning_draft AS d
     WHERE d.state='closed'
     UNION ALL
    SELECT d.draft_id,
           (SELECT s.source_id FROM commissioning_source AS s WHERE s.draft_id=d.draft_id
             ORDER BY s.source_id LIMIT 1) AS source_id
      FROM commissioning_draft AS d
     WHERE d.state='editing' AND d.expires_ms<=?
     LIMIT 1";

/// At startup no uploading session survived. During operation, hidden
/// sources are eligible only after cancellation or explicit supersession.
const HIDDEN: &str = "
    SELECT s.source_id
      FROM commissioning_source AS s INDEXED BY commissioning_source_hidden
     CROSS JOIN commissioning_draft AS d ON d.draft_id=s.draft_id
     WHERE s.sealed=0 AND (? OR s.retired>0 OR s.draft_revision<>d.revision OR d.state<>'editing')
     LIMIT 1";

const EXPIRED_PREVIEW: &str = "
    SELECT preview_id FROM commissioning_preview
     WHERE expires_ms<=? ORDER BY expires_ms LIMIT 1";

struct Sweep {
    reason: Retirement,
    rows: i64,
    _credit: ByteLease,
}

/// A cleanup command is never allowed to delete a reachable published source.
#[derive(Clone, Copy)]
pub(super) enum Retirement {
    /// Only used before any gateway tasks start.
    Startup,
    /// Closed or expired drafts and superseded, unsealed acquisitions.
    Expired,
    /// Cancellation after the original caller passed the owner check.
    Cancel(DraftVersion, Uuid),
}

impl SqliteCommissioning {
    /// Each maintenance transaction gives completion work a new admission opportunity.
    pub(super) async fn retire(&self, reason: Retirement) -> NGResult<bool> {
        // SQLite keeps descriptor payloads in the database. Only fixed-size
        // ordinal/charge records enter the command's bounded working set.
        const BASE: usize = 512;
        const PER_ROW: usize = 64;
        let rows = PAGE
            .min(self.writer.application_work_limit().saturating_sub(8))
            .min(self.writer.application_byte_limit().saturating_sub(BASE) / PER_ROW);
        if rows == 0 {
            return Err(WriterError::TooLarge.into());
        }
        let bytes = BASE + rows * PER_ROW;
        self.writer
            .submit(
                WriteAdmission {
                    class: WriteClass::Maintenance,
                    bytes,
                    work: rows + 8,
                    deadline: None,
                },
                || {
                    Ok(Sweep {
                        reason,
                        rows: i64::try_from(rows)?,
                        _credit: self.writer.retain_input(bytes)?,
                    })
                },
            )
            .await
    }
}

impl Retirement {
    /// Remove tail ordinals first so a partially retired source can never be sealed.
    async fn page(self, tx: &DatabaseTransaction, limit: i64, now: i64) -> NGResult<bool> {
        if matches!(self,Self::Startup) && execute(tx,
            "UPDATE verification_run SET state='interrupted',gaps=gaps+1,finished_ms=?
             WHERE run_id IN (SELECT run_id FROM verification_run WHERE state='active' ORDER BY channel_id LIMIT ?)",
             [now.into(),limit.into()]).await? > 0 { return Ok(true); }
        if matches!(self,Self::Startup) && execute(tx,
            "UPDATE operation_feedback SET verdict='uncertain',observation=json_object('reason','host_restarted')
            WHERE point_id IN (SELECT point_id FROM operation_feedback WHERE verdict='pending' LIMIT ?) AND verdict='pending'",
             [limit.into()]).await?>0 {return Ok(true);}
        if let Self::Cancel(version, id) = self {
            let pending = find(
                tx,
                "SELECT source_id FROM commissioning_source
                WHERE source_id=? AND draft_id=? AND draft_revision=? AND sealed=0",
                [
                    id.to_string().into(),
                    version.draft_id.to_string().into(),
                    version.revision.into(),
                ],
            )
            .await?;
            if let Some(row) = pending {
                retire_tail(tx, &row.id("source_id")?.to_string(), limit).await?;
                return Ok(true);
            }
            return Ok(false);
        }
        if let Some(row) = find(tx, ABANDONED, [now.into()]).await? {
            let draft = row.id("draft_id")?.to_string();
            if let Some(source) = row.field::<Option<String>>("source_id")? {
                let source = super::uuid(&source)?.to_string();
                if !retire_choices(tx, &draft, &source).await? {
                    retire_tail(tx, &source, limit).await?;
                }
            } else if !retire_comparison(tx, &draft).await? {
                change_one(tx,"
                    DELETE FROM commissioning_draft
                     WHERE draft_id=? AND (state='closed' OR (state='editing' AND expires_ms<=?))
                       AND NOT EXISTS(SELECT 1 FROM commissioning_source s WHERE s.draft_id=commissioning_draft.draft_id)",
                     [draft.into(),now.into()]).await?;
            }
            return Ok(true);
        }
        if let Some(row) = find(tx, HIDDEN, [matches!(self, Self::Startup).into()]).await? {
            retire_tail(tx, &row.id("source_id")?.to_string(), limit).await?;
            return Ok(true);
        }
        if let Some(row) = find(tx, EXPIRED_PREVIEW, [now.into()]).await? {
            let id = row.id("preview_id")?.to_string();
            if !retire_page(tx, &id).await? {
                change_one(
                    tx,
                    "DELETE FROM commissioning_preview WHERE preview_id=? AND expires_ms<=?",
                    [id.into(), now.into()],
                )
                .await?;
            }
            return Ok(true);
        }
        prune::page(tx, limit, CHANGED_BYTES).await
    }
}

/// A comparison page holds at most 256 KiB. Selection blocks also have a
/// physical maximum; retire one at a time before deleting their parent.
async fn retire_page(tx: &DatabaseTransaction, preview: &str) -> NGResult<bool> {
    let deleted = execute(
        tx,
        "
        DELETE FROM commissioning_comparison
         WHERE (preview_id,category,start)=(
            SELECT preview_id,category,start FROM commissioning_comparison
             WHERE preview_id=? ORDER BY category,start LIMIT 1
         )",
        [preview.into()],
    )
    .await?;
    if deleted > 1 {
        return Err(EngineeringError::Integrity("comparison retirement count").into());
    }
    Ok(deleted == 1)
}

async fn retire_comparison(tx: &DatabaseTransaction, draft: &str) -> NGResult<bool> {
    let Some(row) = find(
        tx,
        "SELECT preview_id FROM commissioning_preview WHERE draft_id=?",
        [draft.into()],
    )
    .await?
    else {
        return Ok(false);
    };
    retire_page(tx, &row.id("preview_id")?.to_string()).await
}

async fn retire_choices(tx: &DatabaseTransaction, draft: &str, source: &str) -> NGResult<bool> {
    let deleted = execute(
        tx,
        "
        DELETE FROM commissioning_intent WHERE (draft_id,source_id,block)=(
            SELECT draft_id,source_id,block FROM commissioning_intent
             WHERE draft_id=? AND source_id=? ORDER BY block LIMIT 1
        )",
        [draft.into(), source.into()],
    )
    .await?;
    if deleted > 1 {
        return Err(EngineeringError::Integrity("selection retirement count").into());
    }
    Ok(deleted == 1)
}

/// A cancelled upload cannot resume, even if the original task vanishes
/// between pages. The first partial retirement seals off both append and seal.
async fn retire_tail(tx: &DatabaseTransaction, id: &str, limit: i64) -> NGResult<()> {
    let rows = Charge::find_by_statement(raw_sql!(
        Sqlite,
        r#"
        SELECT ordinal,charge FROM commissioning_candidate
         WHERE source_id={id}
         ORDER BY ordinal DESC LIMIT {limit}
    "#
    ))
    .all(tx)
    .await
    .map_err(StorageError::database)?;
    if rows.is_empty() {
        return change_one(
            tx,
            "
            DELETE FROM commissioning_source WHERE source_id=?
              AND NOT EXISTS(SELECT 1 FROM commissioning_candidate WHERE source_id=?)
              AND charged_bytes=length(CAST(label AS BLOB))+length(CAST(scope AS BLOB))+256",
            [id.into(), id.into()],
        )
        .await;
    }
    let mut released = 0_i64;
    let mut count = 0_u64;
    let mut first = 0_i64;
    for row in rows {
        if row.charge <= 0 || row.charge > CHANGED_BYTES || row.ordinal < 1 {
            return Err(EngineeringError::Integrity("invalid cancelled candidate charge").into());
        }
        if released + row.charge > CHANGED_BYTES {
            break;
        }
        released += row.charge;
        count += 1;
        first = row.ordinal;
    }
    let removed = execute(
        tx,
        "
        DELETE FROM commissioning_candidate
         WHERE source_id=? AND ordinal>=?",
        [id.into(), first.into()],
    )
    .await?;
    if removed != count {
        return Err(EngineeringError::Integrity("cancelled candidate count changed").into());
    }
    change_one(tx,"
        UPDATE commissioning_source SET retired=retired+?,charged_bytes=charged_bytes-?
         WHERE source_id=? AND charged_bytes>=?+length(CAST(label AS BLOB))+length(CAST(scope AS BLOB))+256",
        [i64::try_from(count)?.into(),released.into(),id.into(),released.into()]).await
}

#[async_trait]
impl WriteCommand for Sweep {
    type Output = bool;
    type Error = NGError;

    async fn execute(self, db: &DatabaseConnection, commit: WriteCommit) -> NGResult<bool> {
        let tx = begin_writer(db).await?;
        let result = self.reason.page(&tx, self.rows, super::now_ms()).await;
        commit.conclude(tx, result).await
    }
}
