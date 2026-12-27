//! Retire reproducible, unadopted directory entries. The original acquisition and
//! immutable bindings stay addressable at their original ordinals.
use super::{change_one, execute};
use ng_gateway_domain::error::{engineering::EngineeringError, storage::StorageError, NGResult};
use sea_orm::{raw_sql, DatabaseTransaction, FromQueryResult};
use uuid::Uuid;

#[derive(FromQueryResult)]
struct Job {
    source_id: String,
    high: i64,
    remaining: i64,
    entries: i64,
    retired: i64,
    charged_bytes: i64,
    metadata: i64,
    eligible: bool,
}

#[derive(FromQueryResult)]
struct Item {
    ordinal: i64,
    charge: i64,
    protected: bool,
}

// The pending queue must drive the join even when every historical source is
// published and no pruning job is pending. SQLite may reorder ordinary JOINs.
pub(super) const NEXT_JOB: &str = r#"
        SELECT q.source_id,q.high,q.remaining,s.entries,s.retired,s.charged_bytes,
               length(CAST(s.label AS BLOB))+length(CAST(s.scope AS BLOB))+256 AS metadata,
               d.state='published' AND s.sealed=1
                   AND (s.asset_digest IS NOT NULL OR s.kind='revision') AS eligible
          FROM commissioning_prune AS q
         CROSS JOIN commissioning_source AS s ON s.source_id=q.source_id
         CROSS JOIN commissioning_draft AS d ON d.draft_id=s.draft_id
         ORDER BY q.source_id LIMIT 1
"#;

/// Every comparison and arithmetic operation occurs in the same writer transaction.
/// A failed CAS, partial DELETE or corrupt charge leaves both rows and usage intact.
pub(super) async fn page(tx: &DatabaseTransaction, limit: i64, byte_limit: i64) -> NGResult<bool> {
    let Some(job) = Job::find_by_statement(super::statement(NEXT_JOB, []))
        .one(tx)
        .await
        .map_err(StorageError::database)?
    else {
        return Ok(false);
    };
    let source = Uuid::parse_str(&job.source_id)
        .map_err(|_| EngineeringError::Integrity("invalid pruning source"))?
        .to_string();
    let high = job.high;
    if !job.eligible
        || job.remaining + high != job.entries
        || job.retired > high
        || job.charged_bytes < job.metadata
    {
        return Err(EngineeringError::Integrity("invalid pruning watermark").into());
    }
    let rows = Item::find_by_statement(raw_sql!(
        Sqlite,
        r#"
        SELECT c.ordinal,c.charge,
               EXISTS(SELECT 1 FROM configuration_member AS m
                       WHERE m.source_id=c.source_id AND m.ordinal=c.ordinal) AS protected
          FROM commissioning_candidate AS c
         WHERE c.source_id={source} AND c.ordinal>{high}
         ORDER BY c.ordinal LIMIT {limit}
    "#
    ))
    .all(tx)
    .await
    .map_err(StorageError::database)?;
    let mut visited = 0_i64;
    let mut released = 0_i64;
    let mut removed = 0_i64;
    for row in rows {
        if row.ordinal != high + visited + 1 || row.charge <= 0 {
            return Err(EngineeringError::Integrity("inconsistent candidate sequence").into());
        }
        if !row.protected {
            let next = released
                .checked_add(row.charge)
                .ok_or(EngineeringError::Integrity("candidate byte overflow"))?;
            if next > byte_limit {
                break;
            }
            released = next;
            removed += 1;
        }
        visited += 1;
    }
    if visited == 0 || visited > job.remaining || released > job.charged_bytes - job.metadata {
        return Err(EngineeringError::Integrity("candidate retirement charge mismatch").into());
    }
    let end = high + visited;
    if removed != 0 {
        let affected=execute(tx,"
            DELETE FROM commissioning_candidate
             WHERE source_id=? AND ordinal>? AND ordinal<=?
               AND NOT EXISTS (SELECT 1 FROM configuration_member AS m
                   WHERE m.source_id=commissioning_candidate.source_id AND m.ordinal=commissioning_candidate.ordinal)",
            [source.as_str().into(),high.into(),end.into()]).await?;
        if affected != u64::try_from(removed)? {
            return Err(EngineeringError::Integrity("candidate retirement count").into());
        }
        change_one(
            tx,
            "
            UPDATE commissioning_source SET retired=retired+?,charged_bytes=charged_bytes-?
             WHERE source_id=? AND sealed=1 AND retired=? AND charged_bytes=?",
            [
                removed.into(),
                released.into(),
                source.as_str().into(),
                job.retired.into(),
                job.charged_bytes.into(),
            ],
        )
        .await?;
    }
    if visited == job.remaining {
        change_one(
            tx,
            "DELETE FROM commissioning_prune WHERE source_id=? AND high=? AND remaining=?",
            [source.as_str().into(), high.into(), job.remaining.into()],
        )
        .await?;
    } else {
        change_one(
            tx,
            "
            UPDATE commissioning_prune SET high=?,remaining=remaining-?
             WHERE source_id=? AND high=? AND remaining=?",
            [
                end.into(),
                visited.into(),
                source.as_str().into(),
                high.into(),
                job.remaining.into(),
            ],
        )
        .await?;
    }
    Ok(true)
}
