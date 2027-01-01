//! Append and reserve in one writer transaction. Only prevalidated, bounded
//! material crosses the queue. An ambiguous COMMIT is handled by the outer witness.
use super::{
    super::{
        apply_one, authorize, change_one, conflict, execute, find, statement, SqliteCommissioning,
    },
    Enrollment,
};
use crate::{
    commissioning,
    persistence::begin_writer,
    writer::{WriteAdmission, WriteClass, WriteCommand, WriteCommit},
};
use async_trait::async_trait;
use ng_gateway_domain::{
    domain::commissioning::{
        verification::{
            record::{ContentDigest, ReceiptDigest},
            Fact, Inspection, RunId,
        },
        Authority,
    },
    error::{engineering::EngineeringError, storage::StorageError, NGError, NGResult},
};
use ng_gateway_models::commissioning::EvidenceKind;
use ng_gateway_runtime::admission::ByteLease;
use sea_orm::{raw_sql, ConnectionTrait, DatabaseConnection, DatabaseTransaction, FromQueryResult};
use serde::Serialize;
use sha2::{Digest, Sha256};

/// Serialized as text inside the batch, so SQLite returns exactly the original
/// UTF-8 bytes. json_extract on a nested object would normalize its whitespace.
#[derive(Serialize)]
struct Original<'a> {
    point_id: i32,
    app_id: i32,
    field: &'a str,
    kind: EvidenceKind,
    sample_key: &'a str,
    qualified: bool,
    fact: &'a str,
    digest: String,
    observed_ms: i64,
}

struct Batch {
    run: RunId,
    encoded: String,
    rows: i64,
    first: i64,
    qualified: i64,
    retained: i64,
}

struct InspectionRecord {
    access: Authority,
    report: Inspection,
    content: Vec<u8>,
    digest: String,
}

struct End {
    run: RunId,
    gaps: i64,
    interrupted: bool,
    observed: i64,
    qualified: i64,
}

enum Mutation {
    Start(Enrollment),
    Inspect(InspectionRecord),
    Append(Batch),
    Loss { run: RunId, gaps: i64 },
    Seal(End),
}

struct Pending {
    change: Mutation,
    maximum: Limit,
    _credit: ByteLease,
}

/// Payload bytes and fixed row overhead on disk are independent of queue RAM.
#[derive(Clone, Copy)]
struct Limit(i64);
struct Reservation(i64);

impl Limit {
    async fn reserve(self, tx: &DatabaseTransaction, bytes: i64) -> NGResult<Reservation> {
        let maximum = self.0;
        if bytes <= 0 {
            return Err(EngineeringError::Integrity("invalid verification charge").into());
        }
        if bytes > maximum {
            return Err(EngineeringError::Capacity("verification storage").into());
        }
        let result = tx
            .execute_raw(raw_sql!(
                Sqlite,
                r#"
            INSERT INTO verification_storage(owner,used) VALUES(1,{bytes})
            ON CONFLICT(owner) DO UPDATE SET used=used+excluded.used
            WHERE used<= {maximum}-excluded.used
        "#
            ))
            .await
            .map_err(StorageError::database)?;
        match result.rows_affected() {
            1 => Ok(Reservation(bytes)),
            0 => Err(EngineeringError::Capacity("verification storage").into()),
            _ => Err(EngineeringError::Integrity("ambiguous verification quota owner").into()),
        }
    }
}

impl Mutation {
    async fn submit(self, store: &SqliteCommissioning, bytes: usize, work: usize) -> NGResult<()> {
        let deadline = match &self {
            Self::Start(enrollment) => enrollment.requested.and_then(|a| a.deadline),
            Self::Inspect(job) => job.access.deadline,
            Self::Append(_) | Self::Loss { .. } | Self::Seal(_) => None,
        };
        let maximum = Limit(i64::try_from(store.limits.max_evidence_bytes)?);
        let admission = WriteAdmission {
            class: WriteClass::Application,
            bytes,
            work,
            deadline,
        };
        store
            .writer
            .submit(admission, || {
                Ok(Pending {
                    change: self,
                    maximum,
                    _credit: store.writer.retain_input(bytes)?,
                })
            })
            .await
    }
}

pub(in crate::commissioning) async fn inspect(
    store: &SqliteCommissioning,
    access: Authority,
    report: Inspection,
) -> NGResult<()> {
    let content = serde_json::to_vec(&report)?;
    let bytes = content.capacity() + 1024;
    if bytes > 8192 {
        return Err(EngineeringError::Capacity("inspection receipt").into());
    }
    let digest = hex::encode(Sha256::digest(&content));
    Mutation::Inspect(InspectionRecord {
        access,
        report,
        content,
        digest,
    })
    .submit(store, bytes, 16)
    .await
}

pub(super) async fn open(store: &SqliteCommissioning, enrollment: Enrollment) -> NGResult<()> {
    let mut bytes = 1024 + enrollment.scope.capacity();
    let mut work = 8;
    if let Some(guard) = &enrollment.subscribers {
        bytes += guard.bytes();
        work += guard.work();
    }
    Mutation::Start(enrollment).submit(store, bytes, work).await
}

pub(in crate::commissioning) async fn record(
    store: &SqliteCommissioning,
    run: RunId,
    entries: &[Fact],
) -> NGResult<()> {
    if entries.is_empty() || entries.len() > 256 {
        return Err(EngineeringError::Capacity("verification page count").into());
    }
    let mut first = 0_i64;
    let mut qualified = 0_i64;
    let mut retained = 0_usize;
    let mut originals = Vec::with_capacity(entries.len());
    for entry in entries {
        let fact = entry.fact.get();
        retained = retained
            .saturating_add(fact.len())
            .saturating_add(entry.sample_key.len())
            .saturating_add(entry.field.len())
            .saturating_add(256);
        if fact.len() > 262144 || retained > 512 * 1024 + entries.len() * 256 {
            return Err(EngineeringError::Capacity("verification original").into());
        }
        if entry.observed_ms <= 0
            || entry.point_id <= 0
            || entry.app_id < 0
            || entry.kind == EvidenceKind::Observed
            || entry.app_id != 0 && entry.qualified
            || entry.kind == EvidenceKind::Qualified && !entry.qualified
            || !entry.sample_key.contains('/')
            || (entry.app_id == 0)
                != matches!(entry.kind, EvidenceKind::First | EvidenceKind::Qualified)
            || (entry.app_id == 0) != entry.field.is_empty()
        {
            return Err(EngineeringError::Integrity("inconsistent verification path").into());
        }
        first += i64::from(entry.kind == EvidenceKind::First);
        qualified += i64::from(entry.qualified);
        originals.push(Original {
            point_id: entry.point_id,
            app_id: entry.app_id,
            field: &entry.field,
            kind: entry.kind,
            sample_key: &entry.sample_key,
            qualified: entry.qualified,
            fact,
            digest: hex::encode(Sha256::digest(fact.as_bytes())),
            observed_ms: entry.observed_ms,
        });
    }
    let encoded = serde_json::to_string(&originals)?;
    let bytes = encoded.capacity() + size_of::<Batch>();
    Mutation::Append(Batch {
        run,
        encoded,
        rows: i64::try_from(entries.len())?,
        first,
        qualified,
        retained: i64::try_from(retained)?,
    })
    .submit(store, bytes, entries.len() + 4)
    .await
}

/// A retry reports the same count, never a second copy of a delta.
pub(in crate::commissioning) async fn checkpoint_gaps(
    store: &SqliteCommissioning,
    run: RunId,
    gaps: u64,
) -> NGResult<()> {
    Mutation::Loss {
        run,
        gaps: i64::try_from(gaps)?,
    }
    .submit(store, 256, 1)
    .await
}

async fn record_loss(tx: &DatabaseTransaction, run: RunId, gaps: i64) -> NGResult<()> {
    let id = run.to_string();
    let updated = tx
        .execute_raw(raw_sql!(
            Sqlite,
            r#"
        UPDATE verification_run SET gaps={gaps}
         WHERE run_id={id} AND state='active' AND gaps<={gaps}
    "#
        ))
        .await
        .map_err(StorageError::database)?;
    if updated.rows_affected() != 1 {
        return Err(conflict(
            "verification window advanced before recording loss",
        ));
    }
    Ok(())
}

/// Reconcile independently from immutable detail on a reader. The writer compares both
/// counters before sealing. A lost last frame can never be converted to full coverage.
pub(in crate::commissioning) async fn seal(
    store: &SqliteCommissioning,
    run: RunId,
    gaps: u64,
    interrupted: bool,
) -> NGResult<()> {
    let row = store
        .db
        .query_one_raw(statement(
            "SELECT count(*) FILTER(WHERE kind='first') AS firsts,
        coalesce(sum(qualified),0) AS good FROM verification_evidence WHERE run_id=? AND app_id=0",
            [run.to_string().into()],
        ))
        .await
        .map_err(StorageError::database)?
        .ok_or(EngineeringError::Integrity("verification counts missing"))?;
    let observed = row.try_get("", "firsts").map_err(StorageError::database)?;
    let qualified = row.try_get("", "good").map_err(StorageError::database)?;
    Mutation::Seal(End {
        run,
        gaps: i64::try_from(gaps)?,
        interrupted,
        observed,
        qualified,
    })
    .submit(store, 256, 2)
    .await
}

impl Enrollment {
    async fn insert(self, tx: &DatabaseTransaction, limit: Limit) -> NGResult<()> {
        let channel = self.attempt.channel_id;
        let revision = i64::try_from(self.attempt.revision)?;
        let number = i64::try_from(self.attempt.number)?;
        let change = self.change.to_string();
        let requested = self.requested.is_some();
        if let Some(actor) = self.requested {
            authorize(tx, actor).await?;
        }
        if let Some(guard) = &self.subscribers {
            guard.recheck(tx, channel).await?;
        }
        let active=find(tx,"SELECT run_id,revision,attempt FROM verification_run WHERE channel_id=? AND state='active'",[channel.into()]).await?;
        if let Some(active) = active {
            if requested
                || (active.field::<i64>("revision")? == revision
                    && active.field::<i64>("attempt")? == number)
            {
                return Err(conflict(
                    "a verification window is already active on this channel",
                ));
            }
            change_one(tx,"UPDATE verification_run SET state='interrupted',gaps=gaps+1,finished_ms=? WHERE run_id=? AND state='active'",
                [self.started_ms.into(),active.id("run_id")?.to_string().into()]).await?;
        }
        let previous = find(
            tx,
            "SELECT run_id FROM verification_run WHERE change_id=? AND channel_id=?
            ORDER BY started_ms DESC,run_id DESC LIMIT 1",
            [change.as_str().into(), channel.into()],
        )
        .await?
        .map(|row| RunId::try_from(row.id("run_id")?))
        .transpose()?;
        if commissioning::now_ms() >= self.deadline_ms {
            return Err(EngineeringError::Deadline.into());
        }
        let Reservation(bytes) = limit
            .reserve(tx, i64::try_from(1024 + self.scope.len())?)
            .await?;
        let run = self.id.to_string();
        let predecessor = previous.map(|id| id.to_string());
        let started = self.started_ms;
        let deadline = self.deadline_ms;
        let scope = self.scope;
        let expected = self.expected;
        let boot = self.attempt.boot_id.to_string();
        let phase = if requested { "active" } else { "activating" };
        apply_one(tx,raw_sql!(Sqlite,r#"
            INSERT INTO verification_run(
                run_id,change_id,channel_id,revision,attempt,predecessor,
                started_ms,deadline_ms,scope,expected,retained_bytes,state,gaps)
            SELECT {run},{change},a.channel_id,a.revision,a.attempt,{predecessor},
                   {started},{deadline},{scope},{expected},{bytes},'active',0
              FROM activation_attempt AS a JOIN channel_configuration AS h
                ON a.channel_id=h.channel_id AND a.revision=h.desired_revision
             WHERE a.channel_id={channel} AND a.revision={revision} AND a.attempt={number}
               AND a.boot_id={boot} AND a.phase={phase} AND h.state={phase}
               AND NOT EXISTS(
                   SELECT 1 FROM activation_attempt AS b
                    WHERE b.channel_id=a.channel_id AND b.revision=a.revision AND b.attempt>a.attempt)
        "#)).await
    }
}

#[derive(FromQueryResult)]
struct OriginalPath {
    field: String,
    content_digest: String,
    used: i64,
    active: bool,
}

impl InspectionRecord {
    async fn append(self, tx: &DatabaseTransaction, limit: Limit) -> NGResult<()> {
        authorize(tx, self.access).await?;
        let key = self.report.target;
        let owner = self.access.session.user_id;
        let run = key.run_id.to_string();
        let point = key.point_id;
        let app = key.app_id;
        let delivery = key.delivery_id.to_string();
        let check = key.check_id.to_string();
        let path=OriginalPath::find_by_statement(raw_sql!(Sqlite,r#"
            SELECT e.field,e.content_digest,v.state='active' AS active,
                   (SELECT count(*) FROM verification_evidence AS p
                     WHERE p.run_id=e.run_id AND p.point_id=e.point_id AND p.app_id=e.app_id) AS used
              FROM verification_evidence AS e
              JOIN verification_run AS v ON e.run_id=v.run_id
              JOIN configuration_change AS c ON v.change_id=c.change_id
             WHERE e.run_id={run} AND e.point_id={point} AND e.app_id={app}
               AND e.kind='delivery' AND c.owner={owner} AND e.delivery_id={delivery}
        "#)).one(tx).await.map_err(StorageError::database)?.ok_or(EngineeringError::NotFound("delivery evidence"))?;
        if ReceiptDigest(ContentDigest::try_from(path.content_digest)?)
            != self.report.receipt_sha256
        {
            return Err(conflict("delivery proof changed during inspection"));
        }
        if path.used >= 17 {
            return Err(EngineeringError::Capacity("inspection count for this destination").into());
        }
        let field = path.field;
        let category = EvidenceKind::from(self.report.finding).as_str();
        let observed = self.report.finished_ms;
        let digest = self.digest;
        let length = i64::try_from(self.content.len())?;
        let Reservation(used) = limit
            .reserve(tx, length + i64::try_from(field.len() + check.len() + 256)?)
            .await?;
        let content = self.content;
        let inserted=tx.execute_raw(raw_sql!(Sqlite,r#"
            INSERT INTO verification_evidence(
                run_id,point_id,app_id,field,kind,sample_key,qualified,fact,
                observed_ms,content_bytes,content_digest
            )
            SELECT {run},{point},{app},{field},{category},{check},0,{content},{observed},{length},{digest}
             WHERE NOT EXISTS(
                SELECT 1 FROM verification_evidence
                 WHERE run_id={run} AND app_id>0 AND instr(sample_key,'/')=0 AND sample_key={check}
             )
        "#)).await.map_err(StorageError::database)?;
        if inserted.rows_affected() != 1 {
            return Err(conflict("inspection id has already been recorded"));
        }
        change_one(
            tx,
            "UPDATE verification_run SET retained_bytes=retained_bytes+? WHERE run_id=?",
            [used.into(), run.as_str().into()],
        )
        .await?;
        if !path.active {
            let queued=execute(tx,"INSERT INTO verification_compaction(run_id) VALUES(?) ON CONFLICT(run_id) DO NOTHING",
                [run.into()]).await?;
            if queued > 1 {
                return Err(EngineeringError::Integrity("ambiguous compaction owner").into());
            }
        }
        authorize(tx, self.access).await
    }
}

impl Batch {
    async fn append(self, tx: &DatabaseTransaction, limit: Limit) -> NGResult<()> {
        let id = self.run.to_string();
        let Reservation(used) = limit.reserve(tx, self.retained).await?;
        change_one(
            tx,
            "
            UPDATE verification_run
               SET observed=observed+?,qualified=qualified+?,retained_bytes=retained_bytes+?
             WHERE run_id=? AND state='active'",
            [
                self.first.into(),
                self.qualified.into(),
                used.into(),
                id.as_str().into(),
            ],
        )
        .await?;
        // Exact original bytes are passed as a string in the input array. Use a
        // single numbered parameter scheme for all repeated scope comparisons.
        let inserted=execute(tx,"
            INSERT INTO verification_evidence(
                run_id,point_id,app_id,field,kind,sample_key,qualified,fact,observed_ms,
                content_bytes,content_digest,delivery_id
            )
            SELECT r.run_id,m.target_id,e.value ->> 'app_id',e.value ->> 'field',e.value ->> 'kind',
                   e.value ->> 'sample_key',e.value ->> 'qualified',CAST(e.value ->> 'fact' AS BLOB),
                   e.value ->> 'observed_ms',length(CAST(e.value ->> 'fact' AS BLOB)),e.value ->> 'digest',
                   CASE WHEN e.value ->> 'kind'='delivery' THEN json_extract(e.value ->> 'fact','$.delivery_id') END
              FROM verification_run AS r CROSS JOIN json_each(?1) AS e
              CROSS JOIN configuration_member AS m
                ON m.change_id=r.change_id AND m.channel_id=r.channel_id AND m.kind='point' AND m.collect=1
               AND m.target_id=e.value ->> 'point_id'
             WHERE r.run_id=?2 AND r.state='active'
               AND (json_array_length(r.scope,'$.points')=0 OR m.target_id IN (
                    SELECT p.value FROM verification_run AS v CROSS JOIN json_each(v.scope,'$.points') AS p
                     WHERE v.run_id=?2))
               AND (e.value ->> 'app_id'=0 OR EXISTS (
                    SELECT 1 FROM json_each(r.scope,'$.applications') AS a
                     WHERE a.value ->> 'id'=e.value ->> 'app_id'
                       AND a.value ->> 'revision'=json_extract(e.value ->> 'fact','$.application_revision')))",
            [self.encoded.into(),id.into()]).await?;
        if i64::try_from(inserted)? != self.rows {
            return Err(conflict("verification point is outside the frozen scope"));
        }
        Ok(())
    }
}

impl End {
    async fn close(self, tx: &DatabaseTransaction) -> NGResult<()> {
        let Self {
            run,
            gaps,
            interrupted,
            observed,
            qualified,
        } = self;
        let id = run.to_string();
        let now = commissioning::now_ms();
        let updated=tx.execute_raw(raw_sql!(Sqlite,r#"
            UPDATE verification_run
               SET gaps={gaps},finished_ms={now},state=CASE
                   WHEN {interrupted} OR NOT EXISTS (
                       SELECT 1 FROM activation_attempt AS a
                        WHERE a.channel_id=verification_run.channel_id AND a.revision=verification_run.revision
                          AND a.attempt=verification_run.attempt AND a.phase='active'
                   ) THEN 'interrupted'
                   WHEN qualified=expected AND {gaps}=0 THEN 'complete'
                   ELSE 'partial' END
             WHERE run_id={id} AND state='active' AND gaps<={gaps}
               AND observed={observed} AND qualified={qualified}
        "#)).await.map_err(StorageError::database)?;
        if updated.rows_affected() != 1 {
            return Err(conflict("verification window advanced before closing"));
        }
        Ok(())
    }
}

#[async_trait]
impl WriteCommand for Pending {
    type Output = ();
    type Error = NGError;
    async fn execute(self, db: &DatabaseConnection, commit: WriteCommit) -> NGResult<()> {
        let tx = begin_writer(db).await?;
        let result = match self.change {
            Mutation::Start(enrollment) => enrollment.insert(&tx, self.maximum).await,
            Mutation::Inspect(job) => job.append(&tx, self.maximum).await,
            Mutation::Append(batch) => batch.append(&tx, self.maximum).await,
            Mutation::Loss { run, gaps } => record_loss(&tx, run, gaps).await,
            Mutation::Seal(end) => end.close(&tx).await,
        };
        commit.conclude(tx, result).await
    }
}
