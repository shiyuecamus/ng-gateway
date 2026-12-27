//! Bind a reviewed change to its revision history. List revisions without loading topology BLOBs.

use super::{
    apply_one, authorize, conflict, now_ms, required, statement,
    storage::{Activity, Storage},
    Record,
};
use ng_gateway_domain::{
    domain::commissioning::{
        history::{Page, Query, Version},
        invalid,
        publication::{Confirmation, IntentDigest},
        Authority,
    },
    error::{storage::StorageError, NGResult},
};
use sea_orm::{raw_sql, ConnectionTrait, DatabaseTransaction};

/// One confirmation joins a live, owner-bound preview to an immutable receipt.
/// Both engineering and management paths retain this fence on the same writer.
pub(super) struct Recording<'a> {
    tx: &'a DatabaseTransaction,
    access: Authority,
    confirmed: &'a Confirmation,
}

impl<'a> Recording<'a> {
    pub(super) async fn begin(
        tx: &'a DatabaseTransaction,
        access: Authority,
        activity: Activity,
        confirmed: &'a Confirmation,
        proof: IntentDigest,
    ) -> NGResult<Self> {
        let change = confirmed.change_id.to_string();
        let draft = confirmed.version.draft_id.to_string();
        let version = confirmed.version.revision;
        let preview = confirmed.preview_id.to_string();
        let digest = confirmed.preview_digest.0.to_vec();
        let intent = proof.0.to_vec();
        let owner = access.session.user_id;
        let quick = activity == Activity::Editing;
        let now = now_ms();
        apply_one(tx,raw_sql!(Sqlite,r#"
            INSERT INTO configuration_change(
                change_id,owner,draft_id,draft_revision,preview_id,preview_digest,intent_digest,committed_ms)
            SELECT {change},d.owner,d.draft_id,d.revision,p.preview_id,p.digest,{intent},{now}
              FROM commissioning_draft AS d
              JOIN commissioning_preview AS p ON p.draft_id=d.draft_id AND p.revision=d.revision
             WHERE d.draft_id={draft} AND d.revision={version} AND d.owner={owner}
               AND d.state='editing' AND d.expires_ms>{now} AND (d.protocol IS NULL)={quick}
               AND p.preview_id={preview} AND p.digest={digest} AND p.expires_ms>{now} AND p.quick={quick}
        "#)).await?;
        Ok(Self {
            tx,
            access,
            confirmed,
        })
    }

    /// Consuming the fence retires the preview, seals the original target and
    /// checks the net transfer before the caller can submit this transaction.
    pub(super) async fn seal(self, maximum: usize) -> NGResult<()> {
        let tx = self.tx;
        let draft = self.confirmed.version.draft_id.to_string();
        let version = self.confirmed.version.revision;
        let preview = self.confirmed.preview_id.to_string();
        let owner = self.access.session.user_id;
        let cutoff = now_ms();
        apply_one(
            tx,
            raw_sql!(
                Sqlite,
                r#"
            DELETE FROM commissioning_preview
             WHERE preview_id={preview} AND draft_id={draft} AND revision={version}
               AND expires_ms>{cutoff}
        "#
            ),
        )
        .await?;
        let cutoff = now_ms();
        apply_one(
            tx,
            raw_sql!(
                Sqlite,
                r#"
            UPDATE commissioning_draft SET state='published'
             WHERE draft_id={draft} AND revision={version} AND owner={owner}
               AND state='editing' AND expires_ms>{cutoff}
        "#
            ),
        )
        .await?;
        Storage::publish(tx, maximum).await?;
        authorize(tx, self.access).await
    }
}

pub(super) async fn versions(tx: DatabaseTransaction, query: Query) -> NGResult<Page> {
    const COUNT: usize = 32;
    if query.channel <= 0
        || query.before.is_some() != query.head.is_some()
        || query
            .before
            .is_some_and(|n| n <= 0 || query.head.is_none_or(|head| n > head))
    {
        return Err(invalid("invalid configuration history window"));
    }
    let current = required(
        &tx,
        "SELECT desired_revision,applied_revision FROM channel_configuration WHERE channel_id=?",
        [query.channel.into()],
    )
    .await?;
    let head = current.field::<i64>("desired_revision")?;
    let applied = current.field("applied_revision")?;
    if query.head.is_some_and(|n| n != head) {
        return Err(conflict(
            "refresh history after the latest configuration change",
        ));
    }
    let mut versions = Vec::with_capacity(COUNT);
    let end = query.before.map_or(head, |v| v - 1);
    let mut before = None;
    let results=tx.query_all_raw(statement(
        "SELECT r.revision,r.content_digest,r.content_bytes AS bytes,r.created_ms,r.restored_from,c.change_id
         FROM channel_revision r LEFT JOIN configuration_change_channel c ON c.channel_id=r.channel_id AND c.desired=r.revision
         WHERE r.channel_id=? AND r.revision<=? ORDER BY r.revision DESC LIMIT ?",
        [query.channel.into(),end.into(),i64::try_from(COUNT+1)?.into()])).await.map_err(StorageError::database)?;
    tx.commit().await.map_err(StorageError::database)?;
    for row in results {
        if versions.len() == COUNT {
            before = versions.last().map(|v: &Version| v.revision);
            break;
        }
        let row = Record(row);
        versions.push(Version {
            revision: row.field("revision")?,
            bytes: usize::try_from(row.field::<i64>("bytes")?)?,
            restored_from: row.field("restored_from")?,
            created_ms: row.field("created_ms")?,
            change: row
                .field::<Option<String>>("change_id")?
                .as_deref()
                .map(super::uuid)
                .transpose()?,
            digest: row.digest("content_digest")?,
        });
    }
    Ok(Page {
        channel: query.channel,
        head,
        applied,
        versions,
        before,
    })
}
