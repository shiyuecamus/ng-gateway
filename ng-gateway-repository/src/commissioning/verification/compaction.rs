//! Closed windows are repacked off the SQLite writer. A production, recovery
//! or audit reference always resolves to the same uncompressed fact and hash.
use super::super::{
    archive::{self, Decoder},
    change_one, conflict, execute, find, SqliteCommissioning,
};
use crate::{
    persistence::begin_writer,
    writer::{WriteAdmission, WriteClass, WriteCommand, WriteCommit},
};
use async_trait::async_trait;
use futures_util::TryStreamExt;
use ng_gateway_domain::{
    domain::commissioning::verification::record::ContentDigest,
    error::{
        engineering::EngineeringError,
        storage::{StorageError, WriterError},
        NGError, NGResult,
    },
};
use ng_gateway_runtime::admission::ByteLease;
use sea_orm::{
    raw_sql,
    sea_query::{CommonTableExpression, Expr, ExprTrait, Query, Values},
    ConnectionTrait, DatabaseBackend, DatabaseConnection, DatabaseTransaction, FromQueryResult,
    StreamTrait, TransactionTrait,
};
use sha2::{Digest, Sha256};
use std::{mem, sync::Arc};
use tokio::{sync::OwnedSemaphorePermit, task};

/// At most one job per installation. A dropped future before submission simply
/// releases its read snapshot. The writer owns the permit and bytes after submit.
struct Prepared {
    run: String,
    facts: Vec<Values>,
    released: i64,
    _credit: ByteLease,
    _permit: OwnedSemaphorePermit,
}

#[derive(FromQueryResult)]
struct Stored {
    seq: i64,
    content_digest: String,
    content_bytes: i64,
    fact: Vec<u8>,
}

const ROWS: usize = 128;
const BYTES: usize = 512 * 1024;
const ROW_OVERHEAD: usize = 1024;

pub(in crate::commissioning) async fn compact(store: &SqliteCommissioning) -> NGResult<bool> {
    let Ok(permit) = Arc::clone(&store.compactor).try_acquire_owned() else {
        return Ok(false);
    };
    let tx = store.db.begin().await.map_err(StorageError::database)?;
    let Some(job) = find(
        &tx,
        "
        SELECT q.run_id FROM verification_compaction AS q
         JOIN verification_run AS r ON r.run_id=q.run_id
         WHERE r.state<>'active' ORDER BY q.run_id LIMIT 1",
        [],
    )
    .await?
    else {
        tx.commit().await.map_err(StorageError::database)?;
        return Ok(false);
    };
    let run = job.id("run_id")?.to_string();
    let rows = ROWS.min(store.writer.application_work_limit().saturating_sub(4));
    let maximum = BYTES.min(store.writer.application_byte_limit().saturating_sub(4096));
    if rows == 0 || maximum <= ROW_OVERHEAD {
        return Err(WriterError::TooLarge.into());
    }
    // Bound retained input, planned replacements and the SQL builder. Native row
    // storage holds a distinct lease until the stream and its connection retire.
    let credit = store.writer.retain_input(maximum * 3 + 4096)?;
    let mut items = Vec::with_capacity(rows);
    let mut bytes = 0usize;
    {
        let limit = i64::try_from(rows)?;
        let mut input = tx
            .stream_raw(raw_sql!(
                Sqlite,
                r#"
            SELECT seq,content_digest,content_bytes,fact
              FROM verification_evidence
             WHERE run_id={run} AND encoding='pending'
             ORDER BY seq LIMIT {limit}
        "#
            ))
            .await
            .map_err(StorageError::database)?;
        while let Some(row) = input.try_next().await.map_err(StorageError::database)? {
            let n = row
                .try_get::<i64>("", "content_bytes")
                .map_err(StorageError::database)?;
            let length = usize::try_from(n)?;
            if !(1..=262144).contains(&length) {
                return Err(
                    EngineeringError::Integrity("invalid verification record length").into(),
                );
            }
            let end = bytes + length + ROW_OVERHEAD;
            if end > maximum {
                if items.is_empty() {
                    return Err(EngineeringError::Capacity("single archived observation").into());
                }
                break;
            }
            items.push(Stored::from_query_result(&row, "").map_err(StorageError::database)?);
            bytes = end;
        }
    }
    tx.commit().await.map_err(StorageError::database)?;

    let mut facts = Vec::with_capacity(items.len());
    let mut released = 0_i64;
    let mut decoder = Decoder::new(credit.budget());
    for (index, item) in items.into_iter().enumerate() {
        if index.is_multiple_of(8) {
            task::yield_now().await;
        }
        let original_digest: [u8; 32] =
            ContentDigest::try_from(item.content_digest.clone())?.into();
        if item.content_bytes != i64::try_from(item.fact.len())?
            || <[u8; 32]>::from(Sha256::digest(&item.fact)) != original_digest
        {
            return Err(EngineeringError::Integrity(
                "verification original changed before archiving",
            )
            .into());
        }
        let (mode, payload) =
            if let Some(encoded) = archive::compress(&item.fact, credit.budget(), || Ok(()))? {
                let data = encoded.as_ref();
                // Never replace the only retrievable original without checking the
                // exact compressed artifact, independently of its content digest.
                let decoded = decoder.original(data.to_vec(), item.fact.len(), original_digest)?;
                if decoded != item.fact {
                    return Err(EngineeringError::Integrity("verification round trip").into());
                }
                released += item.content_bytes - i64::try_from(data.len())?;
                ("zstd", data.to_vec())
            } else {
                ("literal", item.fact)
            };
        facts.push(Values(vec![
            item.seq.into(),
            item.content_digest.into(),
            mode.into(),
            payload.into(),
        ]));
    }
    drop(decoder);
    let admission = WriteAdmission {
        class: WriteClass::Maintenance,
        bytes: bytes + 4096,
        work: facts.len() + 4,
        deadline: None,
    };
    store
        .writer
        .submit(admission, || {
            Ok(Prepared {
                run,
                facts,
                released,
                _credit: credit,
                _permit: permit,
            })
        })
        .await
}

impl Prepared {
    /// The queue row survives any abandoned page. Each replaced record was
    /// pending in the original snapshot and must still match the same digest.
    async fn install(&mut self, tx: &DatabaseTransaction) -> NGResult<bool> {
        let run = &self.run;
        let expected = u64::try_from(self.facts.len())?;
        if expected != 0 {
            let mut replacements = CommonTableExpression::new();
            replacements
                .table_name("replacement")
                .columns(["slot", "expected", "mode", "payload"])
                .values(mem::take(&mut self.facts));
            let mut query = Query::update();
            query
                .with_cte(replacements)
                .table("verification_evidence")
                .value("fact", Expr::col(("replacement", "payload")))
                .value("encoding", Expr::col(("replacement", "mode")))
                .from("replacement")
                .and_where(Expr::col("seq").equals(("replacement", "slot")))
                .and_where(Expr::col("content_digest").equals(("replacement", "expected")))
                .and_where(Expr::col("run_id").eq(run.as_str()))
                .and_where(Expr::col("encoding").eq("pending"));
            let affected = tx
                .execute_raw(DatabaseBackend::Sqlite.build(&query))
                .await
                .map_err(StorageError::database)?
                .rows_affected();
            if affected != expected {
                return Err(conflict("verification archive membership changed"));
            }
        }
        if self.released > 0 {
            change_one(tx,"
                UPDATE verification_run SET retained_bytes=retained_bytes-?
                 WHERE run_id=? AND state<>'active' AND retained_bytes>=?+1024+length(CAST(scope AS BLOB))",
                [self.released.into(),run.as_str().into(),self.released.into()]).await?;
            change_one(
                tx,
                "UPDATE verification_storage SET used=used-? WHERE owner=1 AND used>=?",
                [self.released.into(), self.released.into()],
            )
            .await?;
        }
        let removed = execute(
            tx,
            "
            DELETE FROM verification_compaction WHERE run_id=? AND NOT EXISTS(
                SELECT 1 FROM verification_evidence WHERE run_id=? AND encoding='pending')",
            [run.as_str().into(), run.as_str().into()],
        )
        .await?;
        if removed > 1 {
            return Err(EngineeringError::Integrity("invalid verification archive queue").into());
        }
        Ok(expected != 0 || removed == 1)
    }
}

#[async_trait]
impl WriteCommand for Prepared {
    type Output = bool;
    type Error = NGError;
    async fn execute(mut self, db: &DatabaseConnection, commit: WriteCommit) -> NGResult<bool> {
        let tx = begin_writer(db).await?;
        let result = self.install(&tx).await;
        commit.conclude(tx, result).await
    }
}
