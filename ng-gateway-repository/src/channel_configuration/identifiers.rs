//! Reserve real SQLite identities before a future configuration is validated outside SQL.

use crate::{
    auth_identity::AuthIdentityRepository,
    writer::{SqliteWriter, WriteAdmission, WriteClass, WriteCommand, WriteCommit},
};
use async_trait::async_trait;
use ng_gateway_domain::{
    authentication::SessionProof,
    domain::configuration::ConfigurationChange,
    error::{storage::StorageError, NGError, NGResult, StorageResult},
};
use sea_orm::{
    ConnectionTrait, DatabaseBackend, DatabaseConnection, DatabaseTransaction, DbErr, Statement,
    TransactionTrait,
};
use std::time::Instant;

#[derive(Clone, Copy)]
pub(crate) enum Table {
    Channel,
    Device,
    Point,
    Action,
}

impl Table {
    fn name(self) -> &'static str {
        match self {
            Self::Channel => "channel",
            Self::Device => "device",
            Self::Point => "point",
            Self::Action => "action",
        }
    }
}

/// A settled reservation may be consumed independently by projection and durable application.
#[derive(Clone, Copy, Default)]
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

    /// Ensure a failed candidate cannot transfer its old identifiers to a later activation.
    pub(super) async fn reserve(
        writer: &SqliteWriter,
        change: &ConfigurationChange,
        deadline: Option<Instant>,
    ) -> NGResult<Self> {
        let counts = Self::counts(change)?;
        let authority = match change {
            ConfigurationChange::CreateChannel(value) => {
                Some((value.authority.session, value.authority.policy_revision))
            }
            _ => None,
        };
        Self::reserve_counts(writer, counts, authority, deadline).await
    }

    pub(crate) async fn reserve_counts(
        writer: &SqliteWriter,
        counts: [usize; 4],
        authority: Option<(SessionProof, i64)>,
        deadline: Option<Instant>,
    ) -> NGResult<Self> {
        if counts == [0; 4] {
            return Ok(Self::default());
        }
        writer
            .submit(
                WriteAdmission {
                    class: WriteClass::Application,
                    bytes: 0,
                    work: 4,
                    deadline,
                },
                || Ok(Reserve { counts, authority }),
            )
            .await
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

    #[cfg(test)]
    pub(crate) async fn for_fixture(
        change: &ConfigurationChange,
        tx: &DatabaseTransaction,
    ) -> NGResult<Self> {
        Reserve {
            counts: Self::counts(change)?,
            authority: None,
        }
        .allocate(tx)
        .await
    }
}

struct Reserve {
    counts: [usize; 4],
    authority: Option<(SessionProof, i64)>,
}

impl Reserve {
    async fn allocate(self, tx: &DatabaseTransaction) -> NGResult<TopologyIds> {
        if let Some((session, revision)) = self.authority {
            AuthIdentityRepository::validate_session(tx, session, revision).await?;
        }
        let mut result = TopologyIds {
            remaining: self.counts,
            ..TopologyIds::default()
        };
        for table in [Table::Channel, Table::Device, Table::Point, Table::Action] {
            let i = table as usize;
            if self.counts[i] == 0 {
                continue;
            }
            let name = table.name();
            // The checked table name is closed. The high-water also covers explicit inserts and retired rows.
            let state = tx.query_one_raw(Statement::from_sql_and_values(DatabaseBackend::Sqlite,
                format!("SELECT (SELECT COALESCE(MAX(id),0) FROM {name}) AS high, count(*) AS slots, COALESCE(MAX(seq),0) AS last FROM sqlite_sequence WHERE name=?"), [name.into()])).await.map_err(StorageError::database)?.ok_or(NGError::ServiceUnavailable)?;
            let high = state
                .try_get::<i64>("", "high")
                .map_err(StorageError::database)?
                .max(
                    state
                        .try_get::<i64>("", "last")
                        .map_err(StorageError::database)?,
                );
            let last = high
                .checked_add(i64::try_from(self.counts[i]).map_err(StorageError::database)?)
                .filter(|last| *last <= i64::from(i32::MAX))
                .ok_or_else(|| {
                    NGError::ResourceExhausted("configuration identifier space exhausted".into())
                })?;
            let sql = match state
                .try_get::<i64>("", "slots")
                .map_err(StorageError::database)?
            {
                0 => "INSERT INTO sqlite_sequence(seq,name) VALUES(?,?)",
                1 => "UPDATE sqlite_sequence SET seq=? WHERE name=?",
                _ => {
                    return Err(NGError::InvalidStateError(
                        "multiple SQLite allocation sequences for one table".into(),
                    ))
                }
            };
            let changed = tx
                .execute_raw(Statement::from_sql_and_values(
                    DatabaseBackend::Sqlite,
                    sql,
                    [last.into(), name.into()],
                ))
                .await
                .map_err(StorageError::database)?;
            if changed.rows_affected() != 1 {
                return Err(NGError::InvalidStateError(
                    "configuration identifier reservation lost".into(),
                ));
            }
            result.next[i] = high + 1;
        }
        Ok(result)
    }
}

#[async_trait]
impl WriteCommand for Reserve {
    type Output = TopologyIds;
    type Error = NGError;
    async fn execute(self, db: &DatabaseConnection, commit: WriteCommit) -> NGResult<TopologyIds> {
        let tx = db.begin().await.map_err(StorageError::database)?;
        let ids = self.allocate(&tx).await;
        commit.conclude(tx, ids).await
    }
}
