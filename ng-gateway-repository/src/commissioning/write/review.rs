//! Stage the verified comparison and charge it before presenting a storage forecast.
//! This command never changes a channel revision or acquires a physical connection.
use super::{apply_one, authorize, conflict, invalid, Storage, TargetRecord};
use crate::{
    commissioning::SqliteCommissioning,
    persistence::begin_writer,
    writer::{WriteAdmission, WriteClass, WriteCommand, WriteCommit},
};
use async_trait::async_trait;
use ng_gateway_domain::{
    domain::commissioning::{
        comparison::Document,
        limits::{Assessed, PublicationSpace},
        publication::{DependencyDigest, Preview, PreviewId, ReviewDigest},
        Authority, DraftVersion,
    },
    error::{engineering::EngineeringError, storage::StorageError, NGError, NGResult},
};
use ng_gateway_runtime::admission::ByteLease;
use sea_orm::{raw_sql, ConnectionTrait, DatabaseConnection, DatabaseTransaction};
use std::{mem::size_of, sync::Arc};

struct Save {
    actor: Authority,
    document: Arc<Document>,
    version: DraftVersion,
    id: PreviewId,
    scope_digest: DependencyDigest,
    digest: ReviewDigest,
    expires_ms: i64,
    impact: String,
    ttl_seconds: u32,
    history_bytes: usize,
    maximum: usize,
    _credit: ByteLease,
}

pub(in crate::commissioning) async fn persist(
    store: &SqliteCommissioning,
    actor: Authority,
    mut preview: Preview,
    history_bytes: usize,
) -> NGResult<Assessed<Preview>> {
    let document = preview
        .document
        .take()
        .ok_or_else(|| invalid("missing review details"))?;
    let impact = serde_json::to_string(&preview.impact)?;
    if impact.len() > 262144 {
        return Err(EngineeringError::Capacity("preview impact bytes").into());
    }
    let bytes = impact
        .capacity()
        .saturating_add(document.bytes())
        .saturating_add(size_of::<Save>());
    let admission = WriteAdmission {
        class: WriteClass::Application,
        deadline: actor.deadline,
        bytes,
        work: document
            .pages
            .len()
            .saturating_mul(2)
            .saturating_add(bytes.div_ceil(1024))
            .saturating_add(16),
    };
    let storage = store
        .writer
        .submit(admission, || {
            Ok(Save {
                actor,
                document,
                version: preview.version,
                id: preview.id,
                scope_digest: preview.scope_digest,
                digest: preview.digest,
                expires_ms: preview.expires_ms,
                impact,
                ttl_seconds: store.limits.preview_ttl_secs,
                history_bytes,
                maximum: store.limits.max_source_bytes,
                _credit: store.writer.retain_input(bytes)?,
            })
        })
        .await?;
    Ok(Assessed {
        review: preview,
        storage,
    })
}

#[async_trait]
impl WriteCommand for Save {
    type Output = PublicationSpace;
    type Error = NGError;
    async fn execute(self, db: &DatabaseConnection, commit: WriteCommit) -> NGResult<Self::Output> {
        let tx = begin_writer(db).await?;
        let result = self.install(&tx).await;
        commit.conclude(tx, result).await
    }
}

impl Save {
    async fn install(&self, tx: &DatabaseTransaction) -> NGResult<PublicationSpace> {
        authorize(tx, self.actor).await?;
        let version = self.version;
        let row = TargetRecord::current(tx, self.actor.session.user_id, version).await?;
        let now = super::super::now_ms();
        let expires = self.expires_ms;
        if expires <= now
            || expires > now + i64::from(self.ttl_seconds) * 1000
            || expires > row.expires_ms
        {
            return Err(conflict("preview has expired or exceeds the review period"));
        }
        let before = Storage::read(tx).await?;
        let id = version.draft_id.to_string();
        let revision = version.revision;
        tx.execute_raw(raw_sql!(
            Sqlite,
            "DELETE FROM commissioning_preview WHERE draft_id={id}"
        ))
        .await
        .map_err(StorageError::database)?;
        let key = self.id.to_string();
        let scope = self.scope_digest.0.to_vec();
        let digest = self.digest.0.to_vec();
        let impact = self.impact.as_str();
        apply_one(
            tx,
            raw_sql!(
                Sqlite,
                r#"
            INSERT INTO commissioning_preview(
                preview_id,draft_id,revision,quick,scope_digest,digest,impact,expires_ms
            ) VALUES({key},{id},{revision},0,{scope},{digest},{impact},{expires})
        "#
            ),
        )
        .await?;
        for page in &self.document.pages {
            let category = page.class.as_str();
            let start = page.start;
            let count = page.count;
            let hash = page.digest.to_vec();
            let body = page.body.as_str();
            apply_one(
                tx,
                raw_sql!(
                    Sqlite,
                    r#"
                INSERT INTO commissioning_comparison(preview_id,category,start,items,digest,body)
                VALUES({key},{category},{start},{count},{hash},{body})
            "#
                ),
            )
            .await?;
        }
        before.replace(tx, self.maximum).await?;
        let forecast = Storage::forecast(tx, self.id, self.history_bytes, self.maximum).await?;
        if super::super::now_ms() >= expires {
            return Err(conflict("draft or preview expired during staging"));
        }
        authorize(tx, self.actor).await?;
        Ok(forecast)
    }
}
