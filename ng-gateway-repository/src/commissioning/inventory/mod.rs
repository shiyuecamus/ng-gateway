//! Temporary source-wide comparisons. The cache holds compact positions, never an
//! open connection or transaction and never a permission to mutate installed objects.

use crate::commissioning;
use tokio::task;
mod reconcile;

use self::reconcile::Directory;
use super::{conflict, read, required, statement, Record, SqliteCommissioning};
use futures_util::TryStreamExt;
use ng_gateway_domain::{
    domain::commissioning::{
        candidate::{validate_entry, CandidateFilter},
        invalid,
        inventory::{Mark, Request, Summary},
        Authority, DraftVersion,
    },
    error::{engineering::EngineeringError, storage::StorageError, NGError, NGResult},
    json_bound::value_bound_from_slice,
};
use ng_gateway_models::commissioning::{Disposition, Entry};
use ng_gateway_runtime::admission::{ByteBudget, ByteLease};
use sea_orm::{DatabaseTransaction, StreamTrait};
use std::{
    collections::{HashMap, VecDeque},
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};
use uuid::Uuid;

/// Seal both the report and later bulk selection to an actual configuration head.
#[derive(Clone, Copy)]
pub(super) struct Anchor {
    pub channel: i32,
    pub revision: i64,
}
impl Anchor {
    pub(super) async fn check(self, tx: &DatabaseTransaction) -> NGResult<()> {
        let row = required(
            tx,
            "SELECT desired_revision FROM channel_configuration WHERE channel_id=?",
            [self.channel.into()],
        )
        .await?;
        if row.field::<i64>("desired_revision")? != self.revision {
            return Err(conflict(
                "installed configuration changed; repeat the inventory comparison",
            ));
        }
        Ok(())
    }
}

pub(super) struct Index {
    id: Uuid,
    owner: Authority,
    request: Request,
    expires: Instant,
    pub anchor: Option<Anchor>,
    pub marks: Vec<Mark>,
    by_category: HashMap<Disposition, Vec<u32>>,
    credit: ByteLease,
}
impl Index {
    pub(super) fn ordinals(&self, kind: Disposition) -> &[u32] {
        self.by_category.get(&kind).map_or(&[], Vec::as_slice)
    }

    pub(super) fn device(&self) -> &str {
        &self.request.device_ref
    }

    pub(super) async fn check(&self, tx: &DatabaseTransaction) -> NGResult<()> {
        if self.expires <= Instant::now() {
            return Err(conflict("inventory comparison expired"));
        }
        if let Some(anchor) = self.anchor {
            anchor.check(tx).await?;
        }
        Ok(())
    }
}

#[derive(Default)]
pub(super) struct Cache {
    items: Mutex<VecDeque<Arc<Index>>>,
}

impl Cache {
    pub(super) fn discard(&self, version: DraftVersion) {
        match self.items.lock() {
            Ok(mut items) => items.retain(|index| index.request.version != version),
            Err(_) => tracing::warn!("Inventory cache unavailable after committed draft edit"),
        }
    }
    pub(super) fn expire(&self) -> NGResult<()> {
        let now = Instant::now();
        self.items
            .lock()
            .map_err(|_| NGError::ServiceUnavailable)?
            .retain(|item| item.expires > now);
        Ok(())
    }

    fn save(&self, index: Index, maximum: usize) -> NGResult<()> {
        let mut items = self.items.lock().map_err(|_| NGError::ServiceUnavailable)?;
        let mut needed = index.credit.bytes();
        if needed > maximum {
            return Err(EngineeringError::Limit {
                resource: "inventory_bytes",
                requested: needed,
                maximum,
            }
            .into());
        }
        items.retain(|v| v.request.version.draft_id != index.request.version.draft_id);
        for item in items.iter() {
            needed = needed.saturating_add(item.credit.bytes());
        }
        while needed > maximum {
            let prior = items.pop_front().ok_or(NGError::DataAdmission)?;
            needed = needed.saturating_sub(prior.credit.bytes());
        }
        items.push_back(Arc::new(index));
        Ok(())
    }

    pub(super) fn get(
        &self,
        actor: Authority,
        version: DraftVersion,
        source: Uuid,
        filter: &CandidateFilter,
    ) -> NGResult<Option<Arc<Index>>> {
        filter.validate()?;
        let Some(id) = filter.inventory_id else {
            return Ok(None);
        };
        let now = Instant::now();
        let rows = self.items.lock().map_err(|_| NGError::ServiceUnavailable)?;
        let index = rows
            .iter()
            .find(|index| {
                index.expires > now
                    && index.id == id
                    && index.request.version == version
                    && index.request.source_id == source
                    && index.owner.session == actor.session
                    && index.owner.policy_revision == actor.policy_revision
            })
            .ok_or_else(|| {
                conflict("inventory scope changed or expired; compare this source again")
            })?;
        Ok(Some(Arc::clone(index)))
    }
}

const READ_ROWS: usize = 512;
const READ_BYTES: usize = 2 * 1024 * 1024;
const RESIDENT_BASE: usize = 4096;

pub(super) async fn compare(
    store: &SqliteCommissioning,
    actor: Authority,
    request: Request,
    budget: ByteBudget,
) -> NGResult<Summary> {
    store.inventories.expire()?;
    let v = request.version;
    let user = actor.session.user_id;
    let tx = store.snapshot(actor).await?;
    let draft = read::one(&tx, user, v.draft_id).await?;
    if draft.version != v || draft.change_id.is_some() {
        return Err(conflict("draft version changed"));
    }
    let device = draft
        .target
        .devices
        .iter()
        .find(|d| d.local_ref == request.device_ref)
        .ok_or_else(|| invalid("select a device in this draft before comparing"))?;
    let record=required(&tx,
        "SELECT entries,kind,digest,scope FROM commissioning_source WHERE source_id=? AND draft_id=? AND sealed=1",
        [request.source_id.to_string().into(),v.draft_id.to_string().into()]).await?;
    let total = usize::try_from(record.field::<i64>("entries")?)?;
    if total > store.limits.max_candidates {
        return Err(EngineeringError::Limit {
            resource: "draft_candidates",
            requested: total,
            maximum: store.limits.max_candidates,
        }
        .into());
    }
    let digest = record.digest("digest")?;
    let anchor = if let Some(channel) = draft.channel_id {
        let head = required(
            &tx,
            "SELECT desired_revision FROM channel_configuration WHERE channel_id=?",
            [channel.into()],
        )
        .await?;
        Some(Anchor {
            channel,
            revision: head.field("desired_revision")?,
        })
    } else {
        None
    };
    let source = record.json("scope")?;
    let mut directory = Directory::open(
        &tx,
        &draft,
        device,
        source,
        budget.clone(),
        actor,
        store.writer.application_work_limit(),
    )
    .await?;
    tx.commit().await.map_err(StorageError::database)?;
    let bytes =
        RESIDENT_BASE.saturating_add(total.saturating_mul(size_of::<Mark>() + size_of::<u32>()));
    let maximum = store.limits.max_task_bytes / 4;
    if bytes > maximum {
        return Err(EngineeringError::Limit {
            resource: "inventory_bytes",
            requested: bytes,
            maximum,
        }
        .into());
    }
    let credit = budget.reserve(bytes).ok_or(EngineeringError::Capacity(
        "inventory classification storage",
    ))?;
    let mut marks = Vec::<Mark>::new();
    marks
        .try_reserve_exact(total)
        .map_err(|_| NGError::DataAdmission)?;
    let _page = budget
        .reserve(READ_BYTES + READ_ROWS * size_of::<String>())
        .ok_or(EngineeringError::Capacity("comparison read window"))?;
    let mut pending = Vec::with_capacity(READ_ROWS);
    while marks.len() < total {
        // A transaction covers only the raw read window. Browser cancellation drops
        // the stream and its snapshot. The resolved index is published only after EOF.
        let tx = store.snapshot(actor).await?;
        read::check(&tx, user, v).await?;
        if let Some(head) = anchor {
            head.check(&tx).await?;
        }
        let mut stream=tx.stream_raw(statement(
            "SELECT ordinal,descriptor FROM commissioning_candidate WHERE source_id=? AND ordinal>? ORDER BY ordinal LIMIT ?",
            [request.source_id.to_string().into(),i64::try_from(marks.len())?.into(),i64::try_from(READ_ROWS)?.into()]))
            .await.map_err(StorageError::database)?;
        let mut available = READ_BYTES;
        while let Some(row) = stream.try_next().await.map_err(StorageError::database)? {
            let row = Record(row);
            if row.field::<u32>("ordinal")? as usize != marks.len() + pending.len() + 1 {
                return Err(conflict("inventory rows are not consecutive"));
            }
            let body = row.field::<String>("descriptor")?;
            if body.capacity() > available {
                break;
            }
            available -= body.capacity();
            pending.push(body);
        }
        drop(stream);
        tx.commit().await.map_err(StorageError::database)?;
        if pending.is_empty() || pending.len() + marks.len() > total {
            return Err(conflict("source coverage changed during analysis"));
        }
        for descriptor in pending.drain(..) {
            if actor.deadline.is_some_and(|end| end <= Instant::now()) {
                return Err(EngineeringError::Deadline.into());
            }
            let peak = value_bound_from_slice(descriptor.as_bytes(), 0)
                .map_err(|_| EngineeringError::Integrity("invalid inventory input"))?
                .peak
                .saturating_add(descriptor.len() * 3 + 4096);
            let _decode = budget
                .reserve(peak)
                .ok_or(EngineeringError::Capacity("inventory row decode"))?;
            let entry: Entry = serde_json::from_str(&descriptor)?;
            validate_entry(&entry)?;
            let mark = directory.evaluate(entry, &mut marks)?;
            marks.push(mark);
        }
        task::yield_now().await;
    }
    let unseen = directory.unseen();
    drop(directory);
    let tx = store.snapshot(actor).await?;
    read::check(&tx, user, v).await?;
    if let Some(head) = anchor {
        head.check(&tx).await?;
    }
    let original=required(&tx,"SELECT digest FROM commissioning_source WHERE source_id=? AND draft_id=? AND sealed=1 AND entries=?",
        [request.source_id.to_string().into(),v.draft_id.to_string().into(),i64::try_from(total)?.into()]).await?;
    if original.digest("digest")? != digest {
        return Err(conflict("source changed during analysis"));
    }
    tx.commit().await.map_err(StorageError::database)?;
    let mut sizes = HashMap::<Disposition, u32>::new();
    for mark in &marks {
        *sizes.entry(mark.category).or_default() += 1;
    }
    let mut by_category = HashMap::new();
    for (&category, &count) in &sizes {
        by_category.insert(category, Vec::with_capacity(count as usize));
    }
    for (n, mark) in marks.iter().enumerate() {
        by_category
            .get_mut(&mark.category)
            .ok_or(EngineeringError::Integrity("missing inventory partition"))?
            .push(u32::try_from(n + 1)?);
    }
    let duration = Duration::from_secs(u64::from(store.limits.preview_ttl_secs));
    let expires_ms = draft
        .expires_ms
        .min(commissioning::now_ms() + i64::try_from(duration.as_millis())?);
    let id = Uuid::new_v4();
    let summary = Summary {
        inventory_id: id,
        installed_revision: anchor.map(|a| a.revision),
        unseen,
        counts: sizes.into_iter().collect(),
        expires_ms,
    };
    store.inventories.save(
        Index {
            id,
            owner: actor,
            request,
            expires: Instant::now() + duration,
            anchor,
            marks,
            by_category,
            credit,
        },
        maximum,
    )?;
    Ok(summary)
}
