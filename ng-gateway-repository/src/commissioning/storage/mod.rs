//! Logical bytes, independent of writer queue memory. SQLite maintains the
//! singleton in the same transactions as the owning rows, including cascades.
use ng_gateway_domain::{
    domain::commissioning::{
        limits::{Capacity, CommissioningSettings, Occupancy, OriginalLimits, PublicationSpace},
        publication::PreviewId,
    },
    error::{engineering::EngineeringError, storage::StorageError, NGError, NGResult},
};
use sea_orm::{raw_sql, DatabaseBackend, DatabaseTransaction, FromQueryResult, Statement};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Activity {
    Onboarding,
    Editing,
}

#[derive(FromQueryResult)]
struct Slots {
    occupied: i64,
    mine: i64,
}

impl Activity {
    /// Share the installation ceiling without letting a user's abandoned
    /// proposals take another activity's last slot. On larger pools, leave
    /// one slot in each activity for a different account.
    async fn occupancy(
        self,
        tx: &DatabaseTransaction,
        total: usize,
        owner: i32,
        now: i64,
    ) -> NGResult<Occupancy> {
        let reserved = (total / 4).max(1);
        let limit = match self {
            Self::Onboarding => total.saturating_sub(reserved),
            Self::Editing => reserved,
        };
        let direct = self == Self::Editing;
        let active = Slots::find_by_statement(raw_sql!(
            Sqlite,
            r#"
            SELECT count(*) AS occupied,count(*) FILTER(WHERE owner={owner}) AS mine
              FROM commissioning_draft
             WHERE state='editing' AND expires_ms>{now} AND (protocol IS NULL)={direct}
        "#
        ))
        .one(tx)
        .await
        .map_err(StorageError::database)?
        .ok_or(EngineeringError::Integrity("missing slot counts"))?;
        let limit = u64::try_from(limit)?;
        let used = u64::try_from(active.occupied)?;
        let personal = limit
            .saturating_sub(1)
            .max(1)
            .saturating_sub(u64::try_from(active.mine)?);
        Ok(Occupancy {
            limit,
            used,
            available: personal.min(limit.saturating_sub(used)),
        })
    }

    pub(super) async fn admit(
        self,
        tx: &DatabaseTransaction,
        total: usize,
        owner: i32,
        now: i64,
    ) -> NGResult<()> {
        if self.occupancy(tx, total, owner, now).await?.available == 0 {
            let resource = match self {
                Self::Onboarding => "onboarding_sessions",
                Self::Editing => "quick_previews",
            };
            return Err(EngineeringError::Capacity(resource).into());
        }
        Ok(())
    }
}

#[derive(FromQueryResult)]
struct Owners {
    assets: i64,
    bytes: i64,
    evidence: i64,
    pending: bool,
}

#[derive(Debug, FromQueryResult, PartialEq, Eq)]
pub(super) struct Storage {
    pub drafts: i64,
    pub sources: i64,
    pub worksheets: i64,
    pub selections: i64,
    pub previews: i64,
    pub edits: i64,
    pub history: i64,
    pub published: i64,
    pub used: i64,
}

pub(super) const CURRENT: &str = "
    SELECT drafts,sources,worksheets,selections,previews,edits,history,published,used
      FROM commissioning_storage WHERE singleton=1";

/// Logical bytes of the immutable receipt, channel snapshots and members.
/// The equivalent SQLite triggers charge the stored bytes independently.
pub(super) struct HistoryCharge(usize);

impl HistoryCharge {
    /// One configuration_change, regardless of the number of affected channels.
    pub(super) fn begin() -> Self {
        Self(256)
    }

    pub(super) fn channel(&mut self, archive: usize, applications: &str) -> NGResult<()> {
        self.0 = self
            .0
            .checked_add(160 + 128)
            .and_then(|sum| sum.checked_add(archive))
            .and_then(|sum| sum.checked_add(applications.len()))
            .ok_or(EngineeringError::Capacity("revision history bytes"))?;
        Ok(())
    }

    /// Original members carry canonical source UUIDs. Direct management
    /// enrollments have no source row.
    pub(super) fn members(
        &mut self,
        count: usize,
        key_bytes: usize,
        source: Activity,
    ) -> NGResult<()> {
        let overhead = match source {
            Activity::Onboarding => 128 + 36,
            Activity::Editing => 128,
        };
        self.0 = count
            .checked_mul(overhead)
            .and_then(|v| v.checked_add(key_bytes))
            .and_then(|sum| self.0.checked_add(sum))
            .ok_or(EngineeringError::Capacity("revision member bytes"))?;
        Ok(())
    }

    pub(super) fn bytes(self) -> usize {
        self.0
    }
}

/// Only already charged, sealed bytes move to history. A review and its
/// comparison pages or raw management command disappear in the same commit.
#[derive(FromQueryResult)]
struct Transfer {
    quick: bool,
    becomes_permanent: i64,
    released: i64,
}

impl Transfer {
    async fn read(tx: &DatabaseTransaction, id: PreviewId) -> NGResult<Self> {
        let preview = id.to_string();
        Self::find_by_statement(raw_sql!(
            Sqlite,
            r#"
            SELECT p.quick,
                   256+octet_length(d.target)
                     +coalesce((SELECT sum(charged_bytes) FROM commissioning_source
                                 WHERE draft_id=d.draft_id AND sealed=1),0)
                     +coalesce((SELECT octet_length(proposal)+128 FROM commissioning_iec61850
                                 WHERE draft_id=d.draft_id),0)
                     +coalesce((SELECT sum(octet_length(positions)+octet_length(choices)+128)
                                  FROM commissioning_intent WHERE draft_id=d.draft_id),0)
                     AS becomes_permanent,
                   192+octet_length(p.impact)
                     +coalesce((SELECT length(command)+96 FROM commissioning_edit
                                 WHERE preview_id=p.preview_id),0)
                     +coalesce((SELECT sum(octet_length(body)+128) FROM commissioning_comparison
                                 WHERE preview_id=p.preview_id),0)
                     AS released
              FROM commissioning_preview AS p
              JOIN commissioning_draft AS d ON d.draft_id=p.draft_id AND d.revision=p.revision
             WHERE p.preview_id={preview} AND d.state='editing'
        "#
        ))
        .one(tx)
        .await
        .map_err(StorageError::database)?
        .ok_or_else(|| EngineeringError::Integrity("publication transfer owner").into())
    }
}

/// Permanent and temporary subtotals derived from one SQLite snapshot.
#[derive(Clone, Copy, Debug)]
struct Allocation {
    used: usize,
    permanent: usize,
    editing: usize,
}

impl TryFrom<&Storage> for Allocation {
    type Error = NGError;
    fn try_from(row: &Storage) -> NGResult<Self> {
        let used = usize::try_from(row.used)?;
        let permanent = usize::try_from(row.history)?
            .checked_add(usize::try_from(row.published)?)
            .ok_or(EngineeringError::Integrity("permanent storage overflow"))?;
        let editing = usize::try_from(row.edits)?;
        if permanent > used || editing > used - permanent {
            return Err(EngineeringError::Integrity("inconsistent storage classes").into());
        }
        Ok(Self {
            used,
            permanent,
            editing,
        })
    }
}

impl Allocation {
    fn unused(self, activity: Activity, maximum: usize) -> usize {
        let assigned = match activity {
            Activity::Editing => self.editing,
            Activity::Onboarding => self.used - self.permanent - self.editing,
        };
        (maximum / 8).min(1024 * 1024).saturating_sub(assigned)
    }

    fn room(self, maximum: usize, growth: usize) -> PublicationSpace {
        let onboarding = self.unused(Activity::Onboarding, maximum);
        let editing = self.unused(Activity::Editing, maximum);
        PublicationSpace {
            permanent_growth: growth as u64,
            permanent_after: self.permanent as u64,
            projected: self.used as u64,
            ceiling: maximum.saturating_sub(onboarding).saturating_sub(editing) as u64,
            onboarding_reserve: onboarding as u64,
            editing_reserve: editing as u64,
        }
    }

    fn publish(
        self,
        move_to_history: Transfer,
        charge: usize,
        maximum: usize,
    ) -> NGResult<PublicationSpace> {
        let held = usize::try_from(move_to_history.becomes_permanent)?;
        let released = usize::try_from(move_to_history.released)?;
        let transferred = held
            .checked_add(released)
            .ok_or(EngineeringError::Integrity("review byte overflow"))?;
        let assigned = if move_to_history.quick {
            self.editing
        } else {
            self.used - self.permanent - self.editing
        };
        if transferred > assigned {
            return Err(EngineeringError::Integrity("unowned publication bytes").into());
        }
        let growth = held
            .checked_add(charge)
            .ok_or(EngineeringError::Capacity("publication storage"))?;
        let used = (self.used - released)
            .checked_add(charge)
            .ok_or(EngineeringError::Capacity("publication storage"))?;
        let after = Self {
            used,
            permanent: self.permanent + growth,
            editing: if move_to_history.quick {
                self.editing - transferred
            } else {
                self.editing
            },
        };
        Ok(after.room(maximum, growth))
    }
}

impl Storage {
    /// This is a single integer-key lookup, even when all previous changes
    /// still reference their original immutable acquisitions.
    pub(super) async fn read(tx: &DatabaseTransaction) -> NGResult<Self> {
        Self::find_by_statement(Statement::from_string(DatabaseBackend::Sqlite, CURRENT))
            .one(tx)
            .await
            .map_err(StorageError::database)?
            .ok_or_else(|| {
                EngineeringError::Integrity("missing commissioning storage owner").into()
            })
    }

    /// The forecast is computed from the stored proposal in the same writer
    /// snapshot. Only that preview's own bytes are eligible for retirement.
    pub(super) async fn forecast(
        tx: &DatabaseTransaction,
        id: PreviewId,
        charge: usize,
        maximum: usize,
    ) -> NGResult<PublicationSpace> {
        let totals = Allocation::try_from(&Self::read(tx).await?)?;
        totals.publish(Transfer::read(tx, id).await?, charge, maximum)
    }

    fn bound(&self, activity: Activity, maximum: usize) -> NGResult<usize> {
        let other = match activity {
            Activity::Onboarding => Activity::Editing,
            Activity::Editing => Activity::Onboarding,
        };
        Ok(maximum.saturating_sub(Allocation::try_from(self)?.unused(other, maximum)))
    }

    fn check(&self, extra: usize, limit: usize) -> NGResult<()> {
        let used = usize::try_from(self.used)?;
        let requested = used.checked_add(extra).ok_or(EngineeringError::Integrity(
            "commissioning storage overflow",
        ))?;
        if requested > limit {
            return Err(EngineeringError::Limit {
                resource: "stored_source_bytes",
                requested,
                maximum: limit,
            }
            .into());
        }
        Ok(())
    }

    pub(super) async fn observe(
        tx: &DatabaseTransaction,
        limits: &CommissioningSettings,
        asset_limits: OriginalLimits,
        owner: i32,
        now: i64,
    ) -> NGResult<Capacity> {
        let storage = Self::read(tx).await?;
        let info=Owners::find_by_statement(raw_sql!(Sqlite,r#"
            SELECT assets,bytes,
                   coalesce((SELECT used FROM verification_storage WHERE owner=1),0) AS evidence,
                   (EXISTS(SELECT 1 FROM commissioning_prune)
                    OR EXISTS(SELECT 1 FROM verification_compaction)
                    OR EXISTS(SELECT 1 FROM commissioning_draft WHERE state='closed')
                    OR EXISTS(SELECT 1 FROM commissioning_draft WHERE state='editing' AND expires_ms<={now})
                    OR EXISTS(SELECT 1 FROM commissioning_preview WHERE expires_ms<={now})) AS pending
              FROM engineering_asset_usage WHERE singleton=1
        "#)).one(tx).await.map_err(StorageError::database)?
            .ok_or(EngineeringError::Integrity("missing original quota owner"))?;
        let occupied = Allocation::try_from(&storage)?;
        let used = occupied.used;
        let available = |activity| -> NGResult<u64> {
            Ok(u64::try_from(
                storage
                    .bound(activity, limits.max_source_bytes)?
                    .saturating_sub(used),
            )?)
        };
        Ok(Capacity {
            onboarding: Activity::Onboarding
                .occupancy(tx, limits.max_drafts, owner, now)
                .await?,
            previews: Activity::Editing
                .occupancy(tx, limits.max_drafts, owner, now)
                .await?,
            source_bytes: Occupancy::measured(
                u64::try_from(limits.max_source_bytes)?,
                u64::try_from(used)?,
            ),
            original_files: Occupancy::measured(asset_limits.files, u64::try_from(info.assets)?),
            original_bytes: Occupancy::measured(asset_limits.bytes, u64::try_from(info.bytes)?),
            evidence_bytes: Occupancy::measured(
                u64::try_from(limits.max_evidence_bytes)?,
                u64::try_from(info.evidence)?,
            ),
            history_bytes: u64::try_from(occupied.permanent)?,
            publication_ceiling: occupied.room(limits.max_source_bytes, 0).ceiling,
            preview_bytes: u64::try_from(storage.previews + storage.edits)?,
            onboarding_available: available(Activity::Onboarding)?,
            edit_available: available(Activity::Editing)?,
            retirement_pending: info.pending,
        })
    }

    /// A page knows its exact delta before writing. Do not read the full
    /// source, its siblings, or the historical preview and publication sets.
    pub(super) async fn reserve_source(
        tx: &DatabaseTransaction,
        delta: usize,
        maximum: usize,
    ) -> NGResult<()> {
        let row = Self::read(tx).await?;
        row.check(delta, row.bound(Activity::Onboarding, maximum)?)
    }

    /// Replacements, cascades and history transfer charge the actual net
    /// result. Any error is returned to the original writer before COMMIT.
    pub(super) async fn finish(
        tx: &DatabaseTransaction,
        activity: Activity,
        maximum: usize,
    ) -> NGResult<()> {
        let row = Self::read(tx).await?;
        row.check(0, row.bound(activity, maximum)?)
    }

    /// A permanent transfer must preserve both classes after retiring temporary work.
    pub(super) async fn publish(tx: &DatabaseTransaction, maximum: usize) -> NGResult<()> {
        let row = Self::read(tx).await?;
        let capacity = Allocation::try_from(&row)?.room(maximum, 0);
        row.check(0, usize::try_from(capacity.ceiling)?)
    }

    /// Replacing a selection after a policy reduction may free space even
    /// when the whole database still exceeds the new limit.
    pub(super) async fn replace(self, tx: &DatabaseTransaction, maximum: usize) -> NGResult<()> {
        let row = Self::read(tx).await?;
        if row.used < self.used {
            return Ok(());
        }
        row.check(0, row.bound(Activity::Onboarding, maximum)?)
    }
}

#[cfg(test)]
mod accounting;
