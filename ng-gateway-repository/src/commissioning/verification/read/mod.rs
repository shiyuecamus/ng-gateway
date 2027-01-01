//! Owner-checked keyset reads retain missing observations in the denominator.

use super::{
    super::{archive::Decoder, uuid, SqliteCommissioning},
    destinations::{Destination as Application, Frozen},
    membership,
};
use futures_util::TryStreamExt;
use ng_gateway_domain::{
    domain::commissioning::{
        comparison::SourceRow,
        invalid,
        verification::{
            record::{ContentDigest, Proof},
            Destination, Page, Query, Row, RunId, Scope, Summary,
        },
        Authority,
    },
    error::{engineering::EngineeringError, storage::StorageError, NGError, NGResult},
    ports::channel_activation::Attempt,
};
use ng_gateway_models::commissioning::{EvidenceKind, VerificationState};
use sea_orm::{
    raw_sql,
    sea_query::{Expr, ExprTrait, JoinType, Order, Query as SqlQuery, SelectStatement},
    ConnectionTrait, DatabaseTransaction, FromQueryResult, Statement, StreamTrait,
};
use serde_json::value::RawValue;
use std::collections::HashMap;

#[cfg(test)]
mod queries;

/// Decode the same historical attempt for a direct window read and for a
/// change receipt. A left join without a window is handled before decoding.
#[derive(FromQueryResult)]
pub(in crate::commissioning) struct RunRecord {
    run_id: String,
    change_id: String,
    channel_id: i32,
    revision: i64,
    attempt: i64,
    boot_id: String,
    phase: String,
    predecessor: Option<String>,
    started_ms: i64,
    deadline_ms: i64,
    finished_ms: Option<i64>,
    expected: u32,
    observed: u32,
    qualified: u32,
    gaps: i64,
    verification_state: String,
}

impl TryFrom<RunRecord> for Summary {
    type Error = NGError;
    fn try_from(row: RunRecord) -> NGResult<Self> {
        let state = row
            .verification_state
            .parse::<VerificationState>()
            .map_err(|_| EngineeringError::Integrity("unknown verification state"))?;
        let activated = match row.phase.as_str() {
            "active" => true,
            "activating" | "disabled" | "failed" | "interrupted" => false,
            _ => {
                return Err(
                    EngineeringError::Integrity("unknown verification attempt phase").into(),
                )
            }
        };
        if row.channel_id <= 0
            || row.revision <= 0
            || row.attempt <= 0
            || row.deadline_ms <= row.started_ms
        {
            return Err(EngineeringError::Integrity("invalid verification attempt").into());
        }
        if row.expected == 0
            || row.qualified > row.observed
            || row.observed > row.expected
            || (state == VerificationState::Active) != row.finished_ms.is_none()
            || (state == VerificationState::Complete
                && (row.qualified != row.expected || row.gaps != 0))
        {
            return Err(EngineeringError::Integrity("inconsistent verification totals").into());
        }
        let run_id = RunId::try_from(uuid(&row.run_id)?)?;
        let predecessor = row
            .predecessor
            .as_deref()
            .map(|key| RunId::try_from(uuid(key)?))
            .transpose()?;
        if predecessor == Some(run_id) {
            return Err(
                EngineeringError::Integrity("verification names itself as predecessor").into(),
            );
        }
        Ok(Self {
            run_id,
            change_id: uuid(&row.change_id)?.try_into()?,
            attempt: Attempt {
                channel_id: row.channel_id,
                revision: u64::try_from(row.revision)?,
                boot_id: uuid(&row.boot_id)?,
                number: u64::try_from(row.attempt)?,
            },
            predecessor,
            started_ms: row.started_ms,
            deadline_ms: row.deadline_ms,
            finished_ms: row.finished_ms,
            expected: row.expected,
            observed: row.observed,
            qualified: row.qualified,
            gaps: u64::try_from(row.gaps)?,
            activated,
            state,
        })
    }
}

/// Metadata streams never enqueue the original payload before page admission.
#[derive(FromQueryResult)]
struct Body {
    seq: i64,
    size: u32,
}

#[derive(FromQueryResult)]
struct Original {
    seq: i64,
    field: String,
    fact: Vec<u8>,
    content_digest: String,
}

struct Originals {
    stored: HashMap<i64, Original>,
}

impl Originals {
    fn statement(run: RunId, ids: &[i64]) -> NGResult<Statement> {
        let keys = serde_json::to_string(ids)?;
        let run = run.to_string();
        Ok(raw_sql!(
            Sqlite,
            r#"
            SELECT e.seq, e.field, e.fact, e.content_digest
              FROM json_each({keys}) AS selected
             CROSS JOIN verification_evidence AS e ON e.seq=selected.value
             WHERE e.run_id={run}
            "#
        ))
    }

    /// SQLx buffers rows independently of the application stream. Restrict this
    /// final statement to the admitted IDs inside the same SQLite snapshot.
    async fn fetch(tx: &DatabaseTransaction, run: RunId, members: &[Member]) -> NGResult<Self> {
        let ids = members
            .iter()
            .flat_map(|row| {
                row.initial
                    .iter()
                    .chain(row.subsequent.iter())
                    .chain(row.outputs.iter().map(|output| &output.body))
            })
            .map(|body| body.seq)
            .collect::<Vec<_>>();
        let mut stored = HashMap::with_capacity(ids.len());
        if !ids.is_empty() {
            let sql = Self::statement(run, &ids)?;
            let mut stream = tx.stream_raw(sql).await.map_err(StorageError::database)?;
            while let Some(row) = stream.try_next().await.map_err(StorageError::database)? {
                let item = Original::from_query_result(&row, "").map_err(StorageError::database)?;
                if stored.insert(item.seq, item).is_some() {
                    return Err(
                        EngineeringError::Integrity("duplicate verification original").into(),
                    );
                }
            }
            if stored.len() != ids.len() {
                return Err(EngineeringError::Integrity("missing verification original").into());
            }
        }
        Ok(Self { stored })
    }

    fn take(&mut self, body: Body, decoder: &mut Decoder<'_>) -> NGResult<(String, Box<RawValue>)> {
        if !(1..=262144).contains(&body.size) {
            return Err(EngineeringError::Integrity("invalid verification size").into());
        }
        let original = self
            .stored
            .remove(&body.seq)
            .ok_or(EngineeringError::Integrity(
                "verification original already consumed",
            ))?;
        let digest = ContentDigest::try_from(original.content_digest)?;
        let bytes = decoder.original(original.fact, body.size as usize, digest.into())?;
        let text = String::from_utf8(bytes).map_err(StorageError::database)?;
        let raw = RawValue::from_string(text).map_err(StorageError::database)?;
        Ok((original.field, raw))
    }

    fn sample(&mut self, body: Body, decoder: &mut Decoder<'_>) -> NGResult<Box<RawValue>> {
        let (field, raw) = self.take(body, decoder)?;
        if !field.is_empty() {
            return Err(EngineeringError::Integrity("sample has output field").into());
        }
        Ok(raw)
    }
}

#[derive(FromQueryResult)]
struct Member {
    target_id: i32,
    device_id: i32,
    source_id: Option<String>,
    ordinal: Option<u32>,
    business_key: String,
    #[sea_orm(nested(prefix = "initial_"))]
    initial: Option<Body>,
    good: Option<bool>,
    #[sea_orm(nested(prefix = "subsequent_"))]
    subsequent: Option<Body>,
    #[sea_orm(skip)]
    outputs: Vec<Output>,
    #[sea_orm(skip)]
    more_outputs: bool,
}

#[derive(FromQueryResult)]
struct Output {
    point_id: i32,
    app_id: i32,
    field_bytes: u32,
    kind: String,
    sample_key: String,
    observed_ms: i64,
    #[sea_orm(nested(prefix = "body_"))]
    body: Body,
}

impl Output {
    fn page_bytes(&self) -> usize {
        256 + self.field_bytes as usize * 6 + self.body.size as usize + self.sample_key.len()
    }

    fn decode(self, originals: &mut Originals, decoder: &mut Decoder<'_>) -> NGResult<Destination> {
        let row = self;
        let kind = row
            .kind
            .parse::<EvidenceKind>()
            .map_err(|_| EngineeringError::Integrity("unknown output evidence"))?;
        let (field, original) = originals.take(row.body, decoder)?;
        if matches!(kind, EvidenceKind::First | EvidenceKind::Qualified)
            || row.app_id < 1
            || field.is_empty()
            || field.len() != row.field_bytes as usize
            || row.sample_key.is_empty()
        {
            return Err(EngineeringError::Integrity("invalid downstream evidence").into());
        }
        Ok(Destination {
            app_id: row.app_id,
            field,
            kind,
            sample_key: row.sample_key,
            observed_ms: row.observed_ms,
            original,
        })
    }
}

impl Member {
    /// Base response cost, excluding any separately selected output paths.
    fn page_bytes(&self) -> usize {
        512 + self.business_key.len() * 6
            + self.initial.as_ref().map_or(0, |body| body.size as usize)
            + self
                .subsequent
                .as_ref()
                .map_or(0, |body| body.size as usize)
    }

    fn decode(
        self,
        originals: &mut Originals,
        decoder: &mut Decoder<'_>,
        run: RunId,
        destinations: &[Application],
    ) -> NGResult<Row> {
        let row = self;
        if row.initial.is_some() != row.good.is_some()
            || row.subsequent.is_some() && row.good != Some(false)
            || row.target_id < 1
            || row.device_id < 1
        {
            return Err(EngineeringError::Integrity("inconsistent observed member").into());
        }
        let mut outputs = Vec::with_capacity(row.outputs.len());
        for item in row.outputs {
            let value = item.decode(originals, decoder)?;
            if let Proof::Producer(receipt) = value.proof(run, row.target_id, &row.business_key)? {
                let index = destinations
                    .binary_search_by_key(&value.app_id, |app| i32::from(app.id))
                    .map_err(|_| {
                        EngineeringError::Integrity("unregistered delivery destination")
                    })?;
                if destinations[index].revision != receipt.application_revision {
                    return Err(EngineeringError::Integrity(
                        "wrong application revision in delivery history",
                    )
                    .into());
                }
            }
            outputs.push(value);
        }
        Ok(Row {
            point_id: row.target_id,
            device_id: row.device_id,
            key: row.business_key,
            source: match (row.source_id, row.ordinal) {
                (Some(id), Some(ordinal)) if ordinal > 0 => Some(SourceRow {
                    source_id: uuid(&id)?,
                    ordinal,
                }),
                (None, None) => None,
                _ => return Err(EngineeringError::Integrity("partial member origin").into()),
            },
            first_qualified: row.good == Some(true),
            first: row
                .initial
                .map(|v| originals.sample(v, decoder))
                .transpose()?,
            subsequent_qualified: row
                .subsequent
                .map(|v| originals.sample(v, decoder))
                .transpose()?,
            outputs,
            more_outputs: row.more_outputs,
        })
    }
}

fn observations(summary: &Summary, scope: &Scope, query: &Query) -> NGResult<SelectStatement> {
    let mut members = membership(summary.change_id, summary.attempt.channel_id, scope)?;
    members
        .columns([
            ("m", "target_id"),
            ("m", "device_id"),
            ("m", "source_id"),
            ("m", "ordinal"),
            ("m", "business_key"),
        ])
        .expr_as(Expr::col(("f", "seq")), "initial_seq")
        .expr_as(Expr::col(("f", "content_bytes")), "initial_size")
        .expr_as(Expr::col(("f", "qualified")), "good")
        .expr_as(Expr::col(("q", "seq")), "subsequent_seq")
        .expr_as(Expr::col(("q", "content_bytes")), "subsequent_size");
    for (alias, kind) in [("f", EvidenceKind::First), ("q", EvidenceKind::Qualified)] {
        members.join_as(
            JoinType::LeftJoin,
            "verification_evidence",
            alias,
            Expr::col((alias, "run_id"))
                .eq(query.run_id.to_string())
                .and(Expr::col((alias, "point_id")).equals(("m", "target_id")))
                .and(Expr::col((alias, "app_id")).eq(0))
                .and(Expr::col((alias, "kind")).eq(kind.as_str())),
        );
    }
    members
        .and_where(Expr::col(("m", "target_id")).gt(query.after))
        .limit(u64::try_from(query.limit + 1)?);
    if let Some(point) = query.point_id {
        members.and_where(Expr::col(("m", "target_id")).eq(point));
    }
    Ok(members)
}

fn destinations(query: &Query, rows: &[Member]) -> NGResult<SelectStatement> {
    let points = rows.iter().map(|row| row.target_id).collect::<Vec<_>>();
    let mut outputs = SqlQuery::select();
    outputs
        .columns(["point_id", "app_id", "kind", "sample_key", "observed_ms"])
        .expr_as(Expr::cust("length(CAST(field AS BLOB))"), "field_bytes")
        .expr_as(Expr::col("seq"), "body_seq")
        .expr_as(Expr::col("content_bytes"), "body_size")
        .from("verification_evidence")
        .and_where(Expr::col("run_id").eq(query.run_id.to_string()))
        .and_where(Expr::cust_with_values(
            "point_id IN (SELECT value FROM json_each(?))",
            [serde_json::to_string(&points)?],
        ))
        .and_where(match query.app_id {
            Some(app) => Expr::col("app_id").eq(app),
            None => Expr::col("app_id").gt(0),
        });
    for column in ["point_id", "app_id", "field", "kind", "sample_key"] {
        outputs.order_by(column, Order::Asc);
    }
    outputs.limit(257);
    Ok(outputs)
}

pub(in crate::commissioning) async fn page(
    store: &SqliteCommissioning,
    access: Authority,
    query: Query,
    max_bytes: usize,
) -> NGResult<Page> {
    if query.after < 0
        || !(1..=256).contains(&query.limit)
        || query.point_id.is_some_and(|id| id <= query.after)
        || query.app_id.is_some_and(|id| id < 1)
    {
        return Err(invalid("invalid verification cursor or page size"));
    }
    // Bound stored plus decoded material including the one-row lookahead.
    let budget = store.writer.budget()?;
    let _storage = budget
        .reserve(max_bytes.saturating_mul(2).saturating_add(1024 * 1024))
        .ok_or(EngineeringError::Capacity("verification page memory"))?;
    let tx = store.snapshot(access).await?;
    let run = query.run_id.to_string();
    let owner = access.session.user_id;
    let sql = raw_sql!(
        Sqlite,
        r#"
        SELECT v.run_id, v.change_id, v.channel_id, v.revision, v.attempt, v.predecessor,
               v.started_ms, v.deadline_ms, v.finished_ms, v.scope, v.expected, v.observed,
               v.qualified, v.gaps, v.state AS verification_state, a.boot_id, a.phase
          FROM verification_run AS v
          JOIN activation_attempt AS a ON a.channel_id=v.channel_id
              AND a.revision=v.revision AND a.attempt=v.attempt
          JOIN configuration_change AS c ON c.change_id=v.change_id
          JOIN commissioning_draft AS d ON d.draft_id=c.draft_id
          JOIN gateway_boot AS b ON b.installation_id=d.installation_id
         WHERE v.run_id={run} AND c.owner={owner}
        "#
    );
    let root = tx
        .query_one_raw(sql)
        .await
        .map_err(StorageError::database)?
        .ok_or(EngineeringError::NotFound("commissioning record"))?;
    let summary = Summary::try_from(
        RunRecord::from_query_result(&root, "").map_err(StorageError::database)?,
    )?;
    let scope_json: String = root.try_get("", "scope").map_err(StorageError::database)?;
    let (scope, destinations_bound) = Frozen::decode(&scope_json)?;
    if query
        .app_id
        .is_some_and(|app| !scope.applications.contains(&app))
    {
        return Err(invalid("application outside this verification window"));
    }
    let stmt = observations(&summary, &scope, &query)?;
    let mut remaining = max_bytes
        .checked_sub(2048 + scope.applications.len() * 12)
        .ok_or(EngineeringError::Capacity(
            "verification header exceeds page byte budget",
        ))?;
    let mut rows: Vec<Member> = Vec::with_capacity(query.limit);
    let mut next = None;
    {
        let mut stream = tx.stream(&stmt).await.map_err(StorageError::database)?;
        while let Some(raw) = stream.try_next().await.map_err(StorageError::database)? {
            let row = Member::from_query_result(&raw, "").map_err(StorageError::database)?;
            if rows.len() == query.limit || row.page_bytes() > remaining {
                next = Some(
                    rows.last()
                        .ok_or(EngineeringError::Capacity(
                            "verification entry exceeds page byte budget",
                        ))?
                        .target_id,
                );
                break;
            }
            remaining -= row.page_bytes();
            rows.push(row);
        }
    }
    if !rows.is_empty() && !scope.applications.is_empty() {
        let stmt = destinations(&query, &rows)?;
        let mut stream = tx.stream(&stmt).await.map_err(StorageError::database)?;
        let mut count = 0;
        while let Some(raw) = stream.try_next().await.map_err(StorageError::database)? {
            let item = Output::from_query_result(&raw, "").map_err(StorageError::database)?;
            let point = item.point_id;
            if scope.applications.binary_search(&item.app_id).is_err() {
                return Err(
                    EngineeringError::Integrity("output outside verification scope").into(),
                );
            }
            // Output rows are ordered by point. Only later, unvisited members
            // may be deferred to keep the earlier member and its evidence intact.
            if next.is_some_and(|last| point > last) {
                break;
            }
            let pos = rows
                .binary_search_by_key(&point, |row| row.target_id)
                .map_err(|_| EngineeringError::Integrity("missing verification row"))?;
            let cost = item.page_bytes();
            while count < 256 && cost > remaining && rows.len() > pos + 1 {
                let deferred = rows
                    .pop()
                    .ok_or(EngineeringError::Integrity("missing page tail"))?;
                remaining += deferred.page_bytes();
                next = rows.last().map(|row| row.target_id);
            }
            if count == 256 || cost > remaining {
                if pos > 0 {
                    rows.truncate(pos);
                    next = rows.last().map(|r| r.target_id);
                } else if query.app_id.is_none() {
                    if rows.len() > 1 {
                        rows.truncate(1);
                        next = Some(point);
                    }
                    rows[0].more_outputs = true;
                } else {
                    return Err(EngineeringError::Capacity(
                        "output exceeds verification response budget",
                    )
                    .into());
                }
                break;
            }
            remaining -= cost;
            rows[pos].outputs.push(item);
            count += 1;
        }
    }
    let mut originals = Originals::fetch(&tx, query.run_id, &rows).await?;
    tx.commit().await.map_err(StorageError::database)?;
    let mut decoder = Decoder::new(budget);
    let rows = rows
        .into_iter()
        .map(|row| {
            row.decode(
                &mut originals,
                &mut decoder,
                query.run_id,
                &destinations_bound,
            )
        })
        .collect::<NGResult<_>>()?;
    Ok(Page {
        summary,
        scope,
        rows,
        next,
    })
}
