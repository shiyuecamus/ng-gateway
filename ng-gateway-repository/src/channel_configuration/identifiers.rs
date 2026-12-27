//! Project the same bounded AUTOINCREMENT coordinates for review and the atomic writer.
//! Only the actual inserts may advance sqlite_sequence.

use ng_gateway_domain::{
    domain::configuration::ConfigurationChange,
    error::{
        engineering::EngineeringError, storage::StorageError, NGError, NGResult, StorageResult,
    },
};
use sea_orm::{raw_sql, DatabaseTransaction, DbErr, FromQueryResult};
use serde::Serialize;
#[derive(Clone, Copy)]
pub(crate) enum Table {
    Channel,
    Device,
    Point,
    Action,
}

#[derive(FromQueryResult)]
struct High {
    slot: i64,
    highest: i64,
    matches: i64,
}

/// Explicit inserts and previously retired rows both count against the high water.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
pub(crate) struct Watermarks([i64; 4]);

impl Watermarks {
    pub(crate) async fn read(tx: &DatabaseTransaction) -> NGResult<Self> {
        let rows = High::find_by_statement(raw_sql!(
            Sqlite,
            r#"
            WITH original(slot, kind, present) AS (
                SELECT 0, 'channel', coalesce(max(id),0) FROM channel
                UNION ALL SELECT 1, 'device', coalesce(max(id),0) FROM device
                UNION ALL SELECT 2, 'point', coalesce(max(id),0) FROM point
                UNION ALL SELECT 3, 'action', coalesce(max(id),0) FROM action
            )
            SELECT o.slot AS slot, max(o.present,coalesce(max(s.seq),0)) AS highest,
                   count(s.name) AS matches
              FROM original AS o LEFT JOIN sqlite_sequence AS s ON s.name=o.kind
             GROUP BY o.slot,o.present ORDER BY o.slot
        "#
        ))
        .all(tx)
        .await
        .map_err(StorageError::database)?;
        if rows.len() != 4 {
            return Err(EngineeringError::Integrity("missing identity sequence").into());
        }
        let mut high = [0; 4];
        for (index, row) in rows.into_iter().enumerate() {
            if row.slot != index as i64 || !(0..=1).contains(&row.matches) || row.highest < 0 {
                return Err(EngineeringError::Integrity("ambiguous identity sequence").into());
            }
            high[index] = row.highest;
        }
        Ok(Self(high))
    }

    pub(crate) fn next(&mut self, table: Table) -> NGResult<i32> {
        let high = &mut self.0[table as usize];
        *high = high
            .checked_add(1)
            .filter(|&n| n > 0 && n <= i64::from(i32::MAX))
            .ok_or_else(|| {
                NGError::ResourceExhausted("configuration identifier space exhausted".into())
            })?;
        Ok(i32::try_from(*high)?)
    }

    pub(crate) fn unchanged(self, next: Self, current: Self) -> bool {
        (0..4).all(|i| self.0[i] == next.0[i] || self.0[i] == current.0[i])
    }
}

/// A settled reservation may be consumed independently by projection and durable application.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize)]
pub(crate) struct TopologyIds {
    next: [i64; 4],
    remaining: [usize; 4],
}

impl TopologyIds {
    pub(crate) fn take(&mut self, table: Table) -> StorageResult<i32> {
        let index = table as usize;
        self.remaining[index] = self.remaining[index].checked_sub(1).ok_or_else(|| {
            StorageError::database(DbErr::Custom(
                "configuration exceeded its reserved identifiers".into(),
            ))
        })?;
        let id = i32::try_from(self.next[index]).map_err(StorageError::database)?;
        self.next[index] += 1;
        Ok(id)
    }

    pub(crate) async fn projected(
        tx: &DatabaseTransaction,
        change: &ConfigurationChange,
    ) -> NGResult<Self> {
        let remaining = Self::counts(change)?;
        if remaining == [0; 4] {
            return Ok(Self::default());
        }
        let high = Watermarks::read(tx).await?;
        let mut next = [0; 4];
        for (index, n) in remaining.iter().enumerate().filter(|(_, n)| **n > 0) {
            high.0[index]
                .checked_add(i64::try_from(*n)?)
                .filter(|&id| id <= i64::from(i32::MAX))
                .ok_or_else(|| {
                    NGError::ResourceExhausted("configuration identifier space exhausted".into())
                })?;
            next[index] = high.0[index] + 1;
        }
        Ok(Self { next, remaining })
    }
    fn counts(change: &ConfigurationChange) -> NGResult<[usize; 4]> {
        Ok(match change {
            ConfigurationChange::CreateChannel(_) => [1, 0, 0, 0],
            ConfigurationChange::CreateDevices(values) => [0, values.len(), 0, 0],
            ConfigurationChange::CreatePoints(values) => [0, 0, values.len(), 0],
            ConfigurationChange::CreateActions(values) => [0, 0, 0, values.len()],
            ConfigurationChange::ImportDevicePoints(groups) => [
                0,
                groups.len(),
                groups
                    .iter()
                    .try_fold(0usize, |sum, group| sum.checked_add(group.points.len()))
                    .ok_or(NGError::DataAdmission)?,
                0,
            ],
            _ => [0; 4],
        })
    }
}
