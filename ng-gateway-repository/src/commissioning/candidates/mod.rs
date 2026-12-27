//! Shared predicates for stable directory reads and frozen bulk selection.

#[cfg(test)]
mod queries;

use super::{inventory::Index, required};
use futures_util::TryStreamExt;
use ng_gateway_domain::{
    domain::commissioning::{
        candidate::{CandidateFilter, Selection},
        invalid, CandidatePage, PageRequest,
    },
    error::{engineering::EngineeringError, storage::StorageError, NGResult},
};
use ng_gateway_models::commissioning::Entry;
use sea_orm::{
    sea_query::{Expr, ExprTrait, JoinType, Order, Query, SelectStatement},
    DatabaseBackend, DatabaseTransaction, FromQueryResult, StreamTrait,
};
use std::{collections::BTreeMap, sync::Arc};
use uuid::Uuid;

/// Shared source, filter and range expressions. The only SQLite-specific
/// expressions are literals with their own bound values.
#[derive(Clone)]
pub(super) struct Candidates(SelectStatement);

#[derive(FromQueryResult)]
struct Matches {
    ordinals: String,
}

#[derive(FromQueryResult)]
struct Candidate {
    ordinal: u32,
    descriptor: String,
    fields: Option<String>,
}

// SQLite accepts negative array indices from the tail. A missing prefix
// must stay unselected, even when the live last position shares its block.
const POSITION: &str = "CASE WHEN (c.ordinal - 1) % 512 >= i.first_slot
    THEN i.positions ->> (((c.ordinal - 1) % 512) - i.first_slot) END";

impl Candidates {
    /// Every selection binds one sealed source and the owning draft.
    pub(super) fn new(draft: Uuid, source: Uuid) -> Self {
        let mut query = Query::select();
        query
            .from_as("commissioning_candidate", "c")
            .join_as(
                JoinType::InnerJoin,
                "commissioning_source",
                "s",
                Expr::col(("s", "source_id")).equals(("c", "source_id")),
            )
            .join_as(
                JoinType::LeftJoin,
                "commissioning_intent",
                "i",
                Expr::col(("i", "draft_id"))
                    .equals(("s", "draft_id"))
                    .and(Expr::col(("i", "source_id")).equals(("c", "source_id")))
                    .and(Expr::cust("i.block = (c.ordinal - 1) / 512")),
            )
            .and_where(Expr::col(("s", "draft_id")).eq(draft.to_string()))
            .and_where(Expr::col(("s", "sealed")).eq(1))
            .and_where(Expr::col(("c", "source_id")).eq(source.to_string()));
        Self(query)
    }

    /// Use literal substring matching. Percent and underscore are not wildcards.
    pub(super) fn filter(&mut self, filter: &CandidateFilter) -> NGResult<()> {
        filter.validate()?;
        if let Some(parent) = &filter.parent {
            self.0
                .and_where(Expr::col(("c", "parent")).eq(parent.as_str()));
        }
        if let Some(search) = filter.search.as_ref().filter(|v| !v.is_empty()) {
            self.0.and_where(Expr::cust_with_values(
                "(instr(lower(c.label), lower(?)) > 0 OR instr(lower(c.native_id), lower(?)) > 0)",
                [search.as_str(), search.as_str()],
            ));
        }
        if let Some(purpose) = filter.purpose {
            self.0
                .and_where(Expr::col(("c", "purpose")).eq(purpose.as_str()));
        }
        if filter.selected_only {
            self.0.and_where(Expr::cust(format!("({POSITION}) > 0")));
        }
        Ok(())
    }

    pub(super) fn include(&mut self, rows: &[u32]) -> NGResult<()> {
        self.0.and_where(Expr::cust_with_values(
            "c.ordinal IN (SELECT value FROM json_each(?))",
            [serde_json::to_string(rows)?],
        ));
        Ok(())
    }

    pub(super) fn exclude(&mut self, rows: &[u32]) -> NGResult<()> {
        if !rows.is_empty() {
            self.0.and_where(Expr::cust_with_values(
                "c.ordinal NOT IN (SELECT value FROM json_each(?))",
                [serde_json::to_string(rows)?],
            ));
        }
        Ok(())
    }

    /// A single explicit choice may also be an action. Associations and bulk
    /// operations are always constrained to eligible telemetry.
    pub(super) fn explicit_target(&mut self) {
        self.0
            .and_where(Expr::col(("c", "purpose")).is_in(["point", "action"]));
    }

    pub(super) fn telemetry(&mut self) {
        self.0.and_where(Expr::col(("c", "bulk_read")).eq(1));
    }

    fn page(mut self, after: u32, limit: u64) -> SelectStatement {
        self.0
            .columns([("c", "ordinal"), ("c", "descriptor")])
            .expr_as(
                Expr::cust(format!(
                    "CASE WHEN ({POSITION}) > 0 THEN i.choices ->> (({POSITION}) - 1) END"
                )),
                "fields",
            )
            .and_where(Expr::col(("c", "ordinal")).gt(after))
            .order_by(("c", "ordinal"), Order::Asc)
            .limit(limit);
        self.0
    }

    /// Each window is ordered and bounded by the ordinal range before it is
    /// aggregated. The returned order defines the grouping into intent blocks.
    pub(super) async fn matching(
        mut self,
        tx: &DatabaseTransaction,
        start: usize,
        end: usize,
    ) -> NGResult<Vec<u32>> {
        self.0
            .column(("c", "ordinal"))
            .and_where(Expr::col(("c", "ordinal")).gt(i64::try_from(start)?))
            .and_where(Expr::col(("c", "ordinal")).lte(i64::try_from(end)?))
            .order_by(("c", "ordinal"), Order::Asc);
        let mut query = Query::select();
        query
            .expr_as(Expr::cust("json_group_array(ordinal)"), "ordinals")
            .from_subquery(self.0, "matching_candidates");
        let matched = Matches::find_by_statement(DatabaseBackend::Sqlite.build(&query))
            .one(tx)
            .await
            .map_err(StorageError::database)?
            .ok_or(EngineeringError::Integrity("missing selection aggregate"))?;
        let ordinals: Vec<u32> =
            serde_json::from_str(&matched.ordinals).map_err(StorageError::database)?;
        if ordinals
            .iter()
            .any(|id| *id as usize <= start || *id as usize > end)
            || ordinals.windows(2).any(|pair| pair[0] >= pair[1])
        {
            return Err(EngineeringError::Integrity("invalid selection window").into());
        }
        Ok(ordinals)
    }
}

/// Limit the SQL stream to one stable keyset page plus lookahead. The ORM
/// borrows the physical connection until the stream is dropped. Decode JSON
/// only after committing the short read transaction, never during HTTP output.
pub(super) async fn page(
    tx: DatabaseTransaction,
    request: PageRequest,
    index: Option<Arc<Index>>,
) -> NGResult<CandidatePage> {
    if !(1..=1024).contains(&request.count) || !(256..=4 * 1024 * 1024).contains(&request.bytes) {
        return Err(invalid("invalid commissioning browse budget"));
    }
    required(
        &tx,
        "SELECT 1 FROM commissioning_source WHERE draft_id=? AND source_id=? AND sealed=1",
        [
            request.version.draft_id.to_string().into(),
            request.source_id.to_string().into(),
        ],
    )
    .await?;
    let mut candidates = Candidates::new(request.version.draft_id, request.source_id);
    candidates.filter(&request.filter)?;
    let subset = match (index.as_ref(), request.filter.disposition) {
        (Some(selected), Some(category)) => {
            let rows = selected.ordinals(category);
            Some(&rows[rows.partition_point(|v| *v <= request.after)..])
        }
        (None, Some(_)) => return Err(super::conflict("missing inventory index")),
        _ => None,
    };
    let mut marks = BTreeMap::new();
    let grouped = if request.filter.search.is_none()
        && request.filter.parent.is_none()
        && request.filter.purpose.is_none()
        && !request.filter.selected_only
    {
        request.count + 1
    } else {
        4096
    };
    let mut rows = Vec::with_capacity(request.count.min(64));
    let mut remaining = request.bytes;
    let mut last = request.after;
    let mut more_after = None;
    let mut offset = 0;
    loop {
        let mut window = candidates.clone();
        if let Some(ids) = subset {
            if offset >= ids.len() {
                break;
            }
            let end = ids.len().min(offset + grouped);
            window.include(&ids[offset..end])?;
            offset = end;
        }
        let query = window.page(
            request.after,
            u64::try_from(request.count + 1 - rows.len())?,
        );
        let mut stream = tx.stream(&query).await.map_err(StorageError::database)?;
        while let Some(row) = stream.try_next().await.map_err(StorageError::database)? {
            if rows.len() == request.count {
                more_after = Some(last);
                break;
            }
            let Candidate {
                ordinal,
                descriptor,
                fields,
            } = Candidate::from_query_result(&row, "").map_err(StorageError::database)?;
            if ordinal <= last {
                return Err(EngineeringError::Integrity("invalid candidate page order").into());
            }
            let charge = descriptor
                .len()
                .saturating_add(fields.as_ref().map_or(0, String::len))
                .saturating_add(if index.is_some() { 256 } else { 96 });
            if charge > remaining {
                if rows.is_empty() {
                    return Err(
                        EngineeringError::Capacity("one entry exceeds the browse limit").into(),
                    );
                }
                more_after = Some(last);
                break;
            }
            remaining -= charge;
            last = ordinal;
            if let Some(selected) = &index {
                let mark = selected
                    .marks
                    .get(last as usize - 1)
                    .ok_or_else(|| super::conflict("inventory row no longer available"))?;
                marks.insert(last, *mark);
            }
            rows.push((last, descriptor, fields));
        }
        if subset.is_none() || more_after.is_some() {
            break;
        }
    }
    tx.commit().await.map_err(StorageError::database)?;
    let mut entries = Vec::with_capacity(rows.len());
    for (ordinal, descriptor, fields) in rows {
        let entry = serde_json::from_str::<Entry>(&descriptor).map_err(StorageError::database)?;
        let selection = fields
            .as_deref()
            .map(serde_json::from_str::<Selection>)
            .transpose()
            .map_err(StorageError::database)?;
        entries.push((ordinal, entry, selection));
    }
    Ok(CandidatePage {
        entries,
        more_after,
        marks,
    })
}
