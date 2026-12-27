//! Bounded comparison fragments. A stale draft, replacement review or caller cannot reuse a page.

use super::{conflict, read, required, statement, Record};
use crate::writer::fingerprint::Transcript;
use futures_util::TryStreamExt;
use ng_gateway_domain::{
    domain::commissioning::{
        comparison::{Page, Query},
        publication::{Impact, PreviewId},
        Authority,
    },
    error::{engineering::EngineeringError, storage::StorageError, NGResult},
};
use ng_gateway_models::commissioning::ComparisonClass;
use sea_orm::{DatabaseTransaction, StreamTrait};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;

pub(super) const MAX_PAGE: usize = 262144;
pub(super) const PER_PAGE: u32 = 64;

pub(super) async fn page(
    tx: DatabaseTransaction,
    access: Authority,
    query: Query,
) -> NGResult<Page> {
    read::check(&tx, access.session.user_id, query.version).await?;
    let preview = read::preview(&tx, query.version).await?;
    if query.preview_id != preview.id {
        return Err(conflict(
            "the comparison was superseded; refresh the review",
        ));
    }
    let class = query.class.as_str();
    let total = preview
        .impact
        .breakdown
        .get(&query.class)
        .copied()
        .unwrap_or_default();
    if total == 0 && query.start == 0 {
        tx.commit().await.map_err(StorageError::database)?;
        return Ok(Page {
            total,
            items: Vec::new(),
            next: None,
        });
    }
    let row=required(&tx,
        "SELECT items,digest,body FROM commissioning_comparison WHERE preview_id=? AND category=? AND start=?",
        [preview.id.to_string().into(),class.into(),query.start.into()]).await?;
    let count = row.field::<u32>("items")?;
    let expected = row.digest("digest")?;
    let body = row.field::<String>("body")?;
    tx.commit().await.map_err(StorageError::database)?;
    let end = query
        .start
        .checked_add(count)
        .ok_or(EngineeringError::Integrity("comparison position"))?;
    if body.len() > MAX_PAGE
        || count == 0
        || count > PER_PAGE
        || end > total
        || <[u8; 32]>::from(Sha256::digest(body.as_bytes())) != expected
    {
        return Err(EngineeringError::Integrity("comparison page changed").into());
    }
    let items: Vec<_> = serde_json::from_str(&body)?;
    if items.len() != count as usize {
        return Err(EngineeringError::Integrity("comparison page count").into());
    }
    Ok(Page {
        total,
        items,
        next: (end < total).then_some(end),
    })
}

/// Verify page order and actual content, including the final page, in the publication transaction.
pub(super) async fn verify(
    tx: &DatabaseTransaction,
    preview: PreviewId,
    impact: &Impact,
    limit: usize,
) -> NGResult<()> {
    let mut stream = tx
        .stream_raw(statement(
            "SELECT category,start,items,digest,body FROM commissioning_comparison
         WHERE preview_id=? ORDER BY category,start",
            [preview.to_string().into()],
        ))
        .await
        .map_err(StorageError::database)?;
    let mut proof = Transcript::new(limit);
    let mut total = BTreeMap::<ComparisonClass, u32>::new();
    let mut remaining = limit;
    while let Some(row) = stream.try_next().await.map_err(StorageError::database)? {
        let row = Record(row);
        let category = row.tag::<ComparisonClass>("category")?;
        let ordinal = row.field::<u32>("start")?;
        let count = row.field::<u32>("items")?;
        let digest = row.digest("digest")?;
        let body = row.field::<String>("body")?;
        remaining = remaining
            .checked_sub(body.len())
            .ok_or(EngineeringError::Capacity("comparison bytes"))?;
        let current = total.entry(category).or_default();
        if *current != ordinal || digest != <[u8; 32]>::from(Sha256::digest(body.as_bytes())) {
            return Err(conflict("comparison evidence changed"));
        }
        *current = current
            .checked_add(count)
            .ok_or(EngineeringError::Integrity("comparison length"))?;
        proof.row(0, &(category, ordinal, count, digest))?;
    }
    if total != impact.breakdown || proof.finish().0 != impact.comparison_digest {
        return Err(conflict("comparison scope changed"));
    }
    Ok(())
}
