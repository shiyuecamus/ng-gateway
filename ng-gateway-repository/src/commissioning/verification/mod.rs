//! Freeze an immutable owner-scoped read set outside the single SQLite writer.

use crate::commissioning;
pub(super) mod compaction;
mod destinations;
pub(super) mod read;
pub(super) mod write;

use self::destinations::{Destination, Frozen, Requested};
use super::{authorize, conflict, find, required, Record, SqliteCommissioning};
use futures_util::TryStreamExt;
use ng_gateway_domain::{
    domain::commissioning::{
        invalid,
        publication::ChangeId,
        verification::{RunId, Scope, Start},
        Authority,
    },
    error::{engineering::EngineeringError, storage::StorageError, NGResult},
    ports::{channel_activation::Attempt, commissioning::Window},
};
use ng_gateway_runtime::admission::{ByteBudget, ByteLease};
use sea_orm::{
    sea_query::{Expr, ExprTrait, Order, Query as SqlQuery, SelectStatement},
    DatabaseTransaction, StreamTrait, TransactionTrait,
};
use std::time::Instant;
use uuid::Uuid;

struct Enrollment {
    id: RunId,
    change: ChangeId,
    attempt: Attempt,
    requested: Option<Authority>,
    started_ms: i64,
    deadline_ms: i64,
    expected: i64,
    scope: String,
    subscribers: Option<Requested>,
}

const CHANGE: &str = "SELECT c.change_id,c.applications,a.attempt,a.boot_id
    FROM configuration_change_channel c JOIN configuration_change g ON g.change_id=c.change_id
    JOIN commissioning_draft d ON d.draft_id=g.draft_id
    JOIN gateway_boot b ON b.installation_id=d.installation_id
    JOIN activation_attempt a ON a.channel_id=c.channel_id AND a.revision=c.desired
    JOIN channel_configuration h ON h.channel_id=c.channel_id AND h.desired_revision=c.desired
    WHERE c.channel_id=? AND c.desired=?";

/// Both enrollment and inspection use the same immutable population.
/// The destination predicate is applied separately so missing facts are visible.
fn membership(change: ChangeId, channel: i32, scope: &Scope) -> NGResult<SelectStatement> {
    let mut members = SqlQuery::select();
    members
        .from_as("configuration_member", "m")
        .and_where(Expr::col(("m", "change_id")).eq(change.to_string()))
        .and_where(Expr::col(("m", "channel_id")).eq(channel))
        .and_where(Expr::col(("m", "collect")).eq(1))
        .order_by(("m", "target_id"), Order::Asc);
    if !scope.points.is_empty() {
        members.and_where(Expr::cust_with_values(
            "m.target_id IN (SELECT value FROM json_each(?))",
            [serde_json::to_string(&scope.points)?],
        ));
    }
    Ok(members)
}

async fn identifiers(
    tx: &DatabaseTransaction,
    change: ChangeId,
    channel: i32,
    scope: &Scope,
    deadline: Option<Instant>,
    budget: &ByteBudget,
) -> NGResult<Option<(Vec<i32>, ByteLease)>> {
    let all = scope.points.is_empty();
    let count = if all {
        let row=required(tx,"SELECT count(*) AS n FROM configuration_member WHERE change_id=? AND channel_id=? AND collect=1",
            [change.to_string().into(),channel.into()]).await?;
        usize::try_from(row.field::<i64>("n")?)?
    } else {
        scope.points.len()
    };
    if count == 0 {
        return Ok(None);
    }
    if count > 1_000_000 {
        return Err(EngineeringError::Capacity("verification members").into());
    }
    let credit = budget
        .reserve(count * size_of::<i32>() + 65536)
        .ok_or(EngineeringError::Capacity("verification scope"))?;
    let mut points = Vec::with_capacity(count);
    let mut query = membership(change, channel, scope)?;
    query
        .column(("m", "target_id"))
        .limit(u64::try_from(count + 1)?);
    let mut stream = tx.stream(&query).await.map_err(StorageError::database)?;
    while let Some(row) = stream.try_next().await.map_err(StorageError::database)? {
        if points.len() == count {
            return Err(conflict("verification population changed during admission"));
        }
        if deadline.is_some_and(|d| Instant::now() >= d) {
            return Err(EngineeringError::Deadline.into());
        }
        points.push(Record(row).field("target_id")?);
    }
    if points.len() != count || (!all && points != scope.points) {
        return Err(invalid(
            "verification requires readable enabled members of the original change",
        ));
    }
    Ok(Some((points, credit)))
}

/// No unbounded access to the data plane and no writer admission for unrelated configurations.
pub(super) async fn begin(
    store: &SqliteCommissioning,
    start: Start,
    budget: ByteBudget,
) -> NGResult<Option<Window>> {
    let tx = store.db.begin().await.map_err(StorageError::database)?;
    let (row, attempt, operator, mut scope) = match start {
        Start::Automatic(attempt) => {
            let Some(row) = find(
                &tx,
                format!("{CHANGE} AND a.phase='activating' AND a.boot_id=? AND a.attempt=?"),
                [
                    attempt.channel_id.into(),
                    i64::try_from(attempt.revision)?.into(),
                    attempt.boot_id.to_string().into(),
                    i64::try_from(attempt.number)?.into(),
                ],
            )
            .await?
            else {
                tx.commit().await.map_err(StorageError::database)?;
                return Ok(None);
            };
            (row, attempt, None, Scope::default())
        }
        Start::Recheck(actor, request) => {
            authorize(&tx, actor).await?;
            request.scope.validate()?;
            let channel_id = request.channel_id;
            let revision = request.revision;
            let row=required(&tx,format!("{CHANGE} AND c.change_id=? AND g.owner=? AND h.state='active'
                AND h.applied_revision=c.desired AND a.phase='active' ORDER BY a.attempt DESC LIMIT 1"),
                [channel_id.into(),i64::from(revision).into(),request.change_id.to_string().into(),actor.session.user_id.into()]).await?;
            let attempt = Attempt {
                channel_id,
                revision: revision.into(),
                boot_id: row.id("boot_id")?,
                number: u64::try_from(row.field::<i64>("attempt")?)?,
            };
            (row, attempt, Some(actor), request.scope)
        }
    };
    let change = ChangeId::try_from(row.id("change_id")?)?;
    let (subscribers, applications) = if scope.applications.is_empty() {
        // Original members are immutable. A changed route can never claim the old revision.
        let published = row.json::<Vec<(i32, i64)>>("applications")?;
        scope.applications = published.iter().map(|pair| pair.0).collect();
        (None, published)
    } else {
        let (subscribers, destinations) =
            Requested::prepare(&tx, attempt.channel_id, &scope.applications).await?;
        (Some(subscribers), destinations)
    };
    scope.validate_population()?;
    let frozen = applications
        .iter()
        .copied()
        .map(Destination::try_from)
        .collect::<Result<Vec<_>, _>>()?;
    let Some((points, credit)) = identifiers(
        &tx,
        change,
        attempt.channel_id,
        &scope,
        operator.and_then(|op| op.deadline),
        &budget,
    )
    .await?
    else {
        tx.commit().await.map_err(StorageError::database)?;
        return Ok(None);
    };
    tx.commit().await.map_err(StorageError::database)?;
    let id = RunId::try_from(Uuid::new_v4())?;
    let started_ms = commissioning::now_ms();
    let deadline_ms = started_ms + i64::from(store.limits.verification_secs) * 1000;
    write::open(
        store,
        Enrollment {
            id,
            change,
            attempt,
            requested: operator,
            started_ms,
            deadline_ms,
            expected: i64::try_from(points.len())?,
            scope: serde_json::to_string(&Frozen {
                points: scope.points,
                applications: frozen,
            })?,
            subscribers,
        },
    )
    .await?;
    Ok(Some(Window {
        id,
        attempt,
        points,
        deadline_ms,
        applications,
        credit,
    }))
}
