//! Resolve multi-page selections on the read pool. The writer installs only
//! compact immutable blocks after comparing the exact original draft revision.

use super::{
    apply_one, candidates::Candidates, comparison, conflict, execute, find, read, required,
    SqliteCommissioning,
};
use ng_gateway_domain::{
    domain::commissioning::{
        candidate::{Intent, Range, Selection, SelectionChange},
        comparison::{Query, Reconciled, Resolve, ReviewTarget},
        invalid,
        publication::PreviewId,
        Authority, DraftVersion,
    },
    error::{engineering::EngineeringError, storage::StorageError, NGResult},
};
use ng_gateway_models::commissioning::{ComparisonClass, EntryKind, ReviewReason, SiteField};
use sea_orm::{raw_sql, DatabaseTransaction, FromQueryResult};
use std::{collections::HashSet, mem::size_of};
use uuid::Uuid;

/// One nonzero position addresses a one-based value in the local choice dictionary.
const WIDTH: usize = 512;
/// Limit reads to a small number of pages so that SQLite writers can make progress.
const READ_WINDOW: usize = WIDTH * 8;

/// Empty blocks are deleted. Distinct per-item choices stay in the local dictionary.
struct Block {
    index: i64,
    selected: i64,
    first_slot: i64,
    positions: String,
    choices: String,
}

/// Store exactly the nonempty portion of each 512-row decision dictionary.
/// Both active editing and sealed provenance read the same representation.
#[derive(FromQueryResult)]
struct StoredBlock {
    first_slot: i64,
    selected: i64,
    positions: String,
    choices: String,
}

#[derive(FromQueryResult)]
struct ResolvedChoice {
    selected: Option<String>,
}

struct Decisions {
    positions: [usize; WIDTH],
    choices: Vec<String>,
}

impl TryFrom<StoredBlock> for Decisions {
    type Error = ng_gateway_domain::error::NGError;
    fn try_from(stored: StoredBlock) -> NGResult<Self> {
        let invalid = || EngineeringError::Integrity("invalid selection block");
        let first = usize::try_from(stored.first_slot).map_err(|_| invalid())?;
        let slots: Vec<usize> = serde_json::from_str(&stored.positions).map_err(|_| invalid())?;
        let choices: Vec<String> = serde_json::from_str(&stored.choices).map_err(|_| invalid())?;
        if choices.is_empty()
            || choices.len() > WIDTH
            || slots.is_empty()
            || slots.len() > WIDTH
            || slots.first() == Some(&0)
            || slots.last() == Some(&0)
            || slots.iter().any(|&n| n > choices.len())
            || i64::try_from(slots.iter().filter(|&&n| n != 0).count())? != stored.selected
        {
            return Err(invalid().into());
        }
        let mut positions = [0; WIDTH];
        positions
            .get_mut(first..first.saturating_add(slots.len()))
            .ok_or_else(invalid)?
            .copy_from_slice(&slots);
        Ok(Self { positions, choices })
    }
}

impl Decisions {
    async fn read(
        tx: &DatabaseTransaction,
        version: DraftVersion,
        source_id: Uuid,
        index: i64,
    ) -> NGResult<Self> {
        let draft = version.draft_id.to_string();
        let source = source_id.to_string();
        let row=StoredBlock::find_by_statement(raw_sql!(Sqlite,r#"
            SELECT first_slot,selected,positions,choices
              FROM commissioning_intent WHERE draft_id={draft} AND source_id={source} AND block={index}
        "#)).one(tx).await.map_err(StorageError::database)?;
        match row {
            Some(row) => row.try_into(),
            None => Ok(Self {
                positions: [0; WIDTH],
                choices: Vec::new(),
            }),
        }
    }
}

impl Block {
    /// Remap the occupied slots only, releasing overwritten settings immediately.
    async fn prepare(
        tx: &DatabaseTransaction,
        version: DraftVersion,
        source_id: Uuid,
        ordinals: &[u32],
        choice: Option<&str>,
        single: bool,
    ) -> NGResult<Self> {
        let index = i64::from(
            *ordinals
                .first()
                .ok_or_else(|| invalid("empty selection block"))?
                - 1,
        ) / WIDTH as i64;
        let Decisions {
            mut positions,
            choices: mut values,
        } = Decisions::read(tx, version, source_id, index).await?;
        let change = if let Some(value) = choice {
            if let Some(n) = values.iter().position(|old| old == value) {
                n + 1
            } else {
                values.push(value.to_owned());
                values.len()
            }
        } else {
            0
        };
        for &ordinal in ordinals {
            let slot = (ordinal as usize - 1) % WIDTH;
            if change == 0 || single || positions[slot] == 0 {
                positions[slot] = change;
            }
        }
        let mut used = vec![0usize; values.len() + 1];
        let mut selected = 0i64;
        let mut retained = Vec::new();
        for slot in &mut positions {
            if *slot == 0 {
                continue;
            }
            if used[*slot] == 0 {
                retained.push(&values[*slot - 1]);
                used[*slot] = retained.len();
            }
            selected += 1;
            *slot = used[*slot];
        }
        let choices = serde_json::to_string(&retained)?;
        if choices.len() > 1024 * 1024 {
            return Err(EngineeringError::Capacity("selected settings per block").into());
        }
        let first = positions.iter().position(|&n| n != 0).unwrap_or(0);
        let end = positions.iter().rposition(|&n| n != 0).map_or(0, |i| i + 1);
        Ok(Self {
            index,
            selected,
            first_slot: i64::try_from(first)?,
            positions: serde_json::to_string(&positions[first..end])?,
            choices,
        })
    }
}

/// A mutation computed against an authenticated frozen source. The writer
/// compares the revision again before accepting this exact bounded result.
pub(super) struct Choose {
    source_id: Uuid,
    reviewed: Option<(PreviewId, i64)>,
    inventory: Option<super::inventory::Anchor>,
    device: Option<String>,
    blocks: Vec<Block>,
    pub bytes: usize,
}

impl Choose {
    /// Only a live conflicting row can be reconciled. Read the actual selection dictionary,
    /// never accepting a client-supplied patch to its target, role, controls or other fields.
    pub(super) async fn resolve(
        store: &SqliteCommissioning,
        access: Authority,
        version: DraftVersion,
        request: Resolve,
    ) -> NGResult<Self> {
        let Resolve {
            preview_id,
            start,
            source,
            point_id,
            installed,
            proposed,
        } = request;
        let row = source.ordinal;
        if row == 0 || point_id <= 0 || source.source_id.is_nil() {
            return Err(invalid("missing conflict identity"));
        }
        let tx = store.snapshot(access).await?;
        read::check(&tx, access.session.user_id, version).await?;
        let review = read::preview(&tx, version).await?;
        if review.id != preview_id {
            return Err(conflict("the review has been superseded"));
        }
        let head = review
            .impact
            .desired
            .ok_or_else(|| conflict("no installed version for this row"))?;
        let draft = version.draft_id.to_string();
        let source_id = source.source_id.to_string();
        let slot = i64::from(row - 1) % WIDTH as i64;
        let block = i64::from(row - 1) / WIDTH as i64;
        let raw = ResolvedChoice::find_by_statement(raw_sql!(
            Sqlite,
            r#"
            SELECT CASE WHEN {slot}>=first_slot THEN
                choices ->> (nullif(positions ->> ({slot}-first_slot),0)-1) END AS selected
              FROM commissioning_intent
             WHERE draft_id={draft} AND source_id={source_id} AND block={block}
        "#
        ))
        .one(&tx)
        .await
        .map_err(StorageError::database)?
        .and_then(|r| r.selected)
        .ok_or_else(|| conflict("the conflicting row is no longer selected"))?;
        comparison::verify(
            &tx,
            preview_id,
            &review.impact,
            store.writer.application_byte_limit(),
        )
        .await?;
        let page = comparison::page(
            tx,
            access,
            Query {
                version,
                preview_id,
                class: ComparisonClass::Conflict,
                start,
            },
        )
        .await?;
        let conflict_row = page
            .items
            .into_iter()
            .find(|item| {
                item.kind == ReviewTarget::Member(EntryKind::Point)
                    && item.reason == ReviewReason::ConcurrentFieldConflict
                    && item.existing_id == Some(point_id)
                    && item
                        .source
                        .is_some_and(|v| v.source_id == source.source_id && v.ordinal == row)
            })
            .ok_or_else(|| conflict("requested item is not a resolvable field conflict"))?;
        let fields: HashSet<_> = installed.iter().chain(&proposed).copied().collect();
        if fields.is_empty()
            || fields.len() != installed.len() + proposed.len()
            || fields.len() != conflict_row.overlaps.len()
            || conflict_row.overlaps.iter().any(|v| !fields.contains(v))
        {
            return Err(invalid(
                "choose exactly one value for each conflicting field",
            ));
        }
        let mut choice: Selection = serde_json::from_str(&raw)?;
        if conflict_row.choice.is_none_or(|v| v.get() != raw) || choice.intent != Intent::Add {
            return Err(conflict("the compared selection changed"));
        }
        for field in installed {
            match field {
                SiteField::Name => choice.name = None,
                SiteField::Unit => choice.unit = None,
                SiteField::TransformScale => choice.scale = None,
                SiteField::TransformOffset => choice.offset = None,
                SiteField::TransformNegate => choice.negate = None,
            }
        }
        choice.reconciled = Some(Reconciled {
            revision: head
                .try_into()
                .map_err(|_| conflict("invalid reviewed head"))?,
            point_id,
            fields: proposed,
        });
        let mut mutation = Self::prepare(
            store,
            access,
            version,
            SelectionChange {
                source_id: source.source_id,
                range: Range::Rows {
                    ordinals: vec![row],
                },
                selection: Some(choice),
            },
        )
        .await?;
        mutation.reviewed = Some((preview_id, head));
        Ok(mutation)
    }

    /// Read the matching ordinals from sealed rows without holding the writer or
    /// materializing the descriptors for every unchanged point.
    pub(super) async fn prepare(
        store: &SqliteCommissioning,
        access: Authority,
        v: DraftVersion,
        change: SelectionChange,
    ) -> NGResult<Self> {
        change.validate()?;
        let mut candidates = Candidates::new(v.draft_id, change.source_id);
        let mut index = None;
        let mut partition = None;
        let (first, last, expected) = match change.range {
            Range::Rows { ordinals } => {
                let first = *ordinals
                    .iter()
                    .min()
                    .ok_or_else(|| invalid("empty candidate selection"))?;
                let last = *ordinals
                    .iter()
                    .max()
                    .ok_or_else(|| invalid("empty candidate selection"))?;
                candidates.include(&ordinals)?;
                (first, last, Some(ordinals.len()))
            }
            Range::Matching { filter, except } => {
                candidates.filter(&filter)?;
                index = store
                    .inventories
                    .get(access, v, change.source_id, &filter)?;
                if let Some(analysis) = &index {
                    if change
                        .selection
                        .as_ref()
                        .is_some_and(|choice| choice.device_ref != analysis.device())
                    {
                        return Err(conflict("select the original comparison device"));
                    }
                    if let Some(bucket) = filter.disposition {
                        partition = Some(analysis.ordinals(bucket));
                    }
                }
                candidates.exclude(&except)?;
                (1, u32::MAX, None)
            }
        };
        let single = expected == Some(1);
        let choice = change
            .selection
            .as_ref()
            .map(serde_json::to_string)
            .transpose()?;
        if let Some(selection) = &change.selection {
            if choice.as_ref().is_some_and(|s| s.len() > 131072) {
                return Err(EngineeringError::Capacity("intent bytes").into());
            }
            if single {
                candidates.explicit_target();
            }
            if !single || matches!(selection.intent, Intent::Associate { .. }) {
                candidates.telemetry();
            }
        }
        let device = change.selection.map(|s| s.device_ref);
        let mut bytes = device.as_ref().map_or(0, String::capacity);
        let mut upper = store.limits.max_candidates.min(last as usize);
        let mut start = ((first as usize - 1) / READ_WINDOW) * READ_WINDOW;
        let mut total = 0usize;
        let mut blocks = Vec::new();
        while start < upper {
            let tx = store.snapshot(access).await?;
            read::check(&tx, access.session.user_id, v).await?;
            let source=required(&tx,"SELECT entries FROM commissioning_source WHERE draft_id=? AND source_id=? AND sealed=1",
                [v.draft_id.to_string().into(),change.source_id.to_string().into()]).await?;
            upper = upper.min(usize::try_from(source.field::<i64>("entries")?)?);
            let end = (start + READ_WINDOW).min(upper);
            let mut window = candidates.clone();
            if let Some(analysis) = &index {
                analysis.check(&tx).await?;
            }
            if let Some(selected) = partition {
                let from = selected.partition_point(|id| *id as usize <= start);
                let to = selected.partition_point(|id| *id as usize <= end);
                if from == to {
                    tx.commit().await.map_err(StorageError::database)?;
                    start = end;
                    continue;
                }
                window.include(&selected[from..to])?;
            }
            let ids = window.matching(&tx, start, end).await?;
            total += ids.len();
            for group in ids.chunk_by(|a, b| (*a as usize - 1) / WIDTH == (*b as usize - 1) / WIDTH)
            {
                let block =
                    Block::prepare(&tx, v, change.source_id, group, choice.as_deref(), single)
                        .await?;
                bytes = bytes.saturating_add(block.positions.capacity() + block.choices.capacity());
                if bytes > store.writer.application_byte_limit() {
                    return Err(EngineeringError::Capacity("selection bytes").into());
                }
                blocks.push(block);
            }
            tx.commit().await.map_err(StorageError::database)?;
            start = end;
        }
        if total == 0 || expected.is_some_and(|n| total != n) {
            return Err(conflict(
                "selection includes missing, ineligible or stale candidates",
            ));
        }
        bytes = bytes.saturating_add(blocks.capacity() * size_of::<Block>());
        Ok(Self {
            source_id: change.source_id,
            reviewed: None,
            inventory: index.and_then(|value| value.anchor),
            device,
            blocks,
            bytes,
        })
    }

    /// Bound actual changed SQL rows rather than the size of the installed directory.
    pub(super) fn work(&self) -> usize {
        self.blocks.len()
    }

    /// Each bounded block is replaced once, all under the outer version guard.
    pub(super) async fn apply(self, tx: &DatabaseTransaction, v: DraftVersion) -> NGResult<()> {
        if let Some(scope) = self.inventory {
            scope.check(tx).await?;
        }
        if let Some((preview, head)) = self.reviewed {
            find(tx,"SELECT 1 FROM commissioning_preview r JOIN commissioning_draft d ON d.draft_id=r.draft_id
                JOIN channel_configuration c ON c.channel_id=d.channel_id
                WHERE r.draft_id=? AND r.revision=? AND r.preview_id=? AND r.expires_ms>? AND c.desired_revision=?",
                [v.draft_id.to_string().into(),v.revision.into(),preview.to_string().into(),super::now_ms().into(),head.into()]).await?
                .ok_or_else(||conflict("the installed version changed since the field decision; review again"))?;
        }
        if let Some(device) = self.device {
            required(
                tx,
                "SELECT 1 FROM commissioning_draft d,json_each(d.target,'$.devices') t
                WHERE d.draft_id=? AND json_extract(t.value,'$.local_ref')=?",
                [v.draft_id.to_string().into(), device.into()],
            )
            .await?;
        }
        let draft = v.draft_id.to_string();
        let source = self.source_id.to_string();
        for block in self.blocks {
            if block.selected == 0 {
                execute(
                    tx,
                    "DELETE FROM commissioning_intent WHERE draft_id=? AND source_id=? AND block=?",
                    [
                        draft.as_str().into(),
                        source.as_str().into(),
                        block.index.into(),
                    ],
                )
                .await?;
            } else {
                let Block {
                    index,
                    selected,
                    first_slot,
                    positions,
                    choices,
                } = block;
                apply_one(tx,raw_sql!(Sqlite,r#"
                    INSERT INTO commissioning_intent(draft_id,source_id,block,selected,first_slot,positions,choices)
                    VALUES ({draft},{source},{index},{selected},{first_slot},{positions},{choices})
                    ON CONFLICT(draft_id,source_id,block) DO UPDATE SET
                        selected=excluded.selected,first_slot=excluded.first_slot,
                        positions=excluded.positions,choices=excluded.choices
                "#)).await?;
            }
        }
        Ok(())
    }
}
