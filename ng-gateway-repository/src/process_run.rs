//! Atomic rotation and sealing of installation run evidence through the single writer.

use crate::{
    persistence::begin_writer,
    writer::{SqliteWriter, WriteAdmission, WriteClass, WriteCommand, WriteCommit},
};
use async_trait::async_trait;
use ng_gateway_domain::error::{storage::StorageError, StorageResult};
use ng_gateway_models::lifecycle::{ForwardingWatermark, RunRecord};
use ng_gateway_storage::installation::InstallationLease;
use sea_orm::{
    ConnectionTrait, DatabaseBackend, DatabaseConnection, DatabaseTransaction, DbErr, Statement,
};
use std::{io::Result as StdResult, mem::size_of, sync::Arc, time::Instant};
use tokio::time::Instant as TimeInstant;
use uuid::Uuid;

/// Installed capability for recording current and previous process facts.
pub struct RunJournal {
    writer: Arc<SqliteWriter>,
    // Keep the original installation locked through database close and process receipt publication.
    _installation: InstallationLease,
}

impl RunJournal {
    pub(crate) fn new(writer: Arc<SqliteWriter>, installation: InstallationLease) -> Self {
        Self {
            writer,
            _installation: installation,
        }
    }

    /// Prove the installed SQL scheduling loop responds while serving real work.
    pub fn accepting_writes(&self) -> bool {
        self.writer.accepting()
    }

    pub async fn check_responsive(&self, until: TimeInstant) -> StdResult<()> {
        self.writer.check_responsive(until).await
    }

    /// Record unclean-by-default startup and return the prior run in the same transaction.
    pub async fn begin(
        &self,
        id: Uuid,
        started_at_ms: i64,
        deadline: Instant,
    ) -> StorageResult<Option<RunRecord>> {
        self.writer
            .submit(
                WriteAdmission {
                    class: WriteClass::Control,
                    bytes: size_of::<BeginRun>(),
                    work: 5,
                    deadline: Some(deadline),
                },
                || Ok(BeginRun { id, started_at_ms }),
            )
            .await
    }

    /// Mark only the confirmed producer boundary. Repeating the same fact is idempotent.
    pub async fn seal(
        &self,
        id: Uuid,
        watermark: ForwardingWatermark,
        deadline: Instant,
    ) -> StorageResult<()> {
        self.writer
            .submit(
                WriteAdmission {
                    class: WriteClass::Completion,
                    bytes: size_of::<SealRun>(),
                    work: 3,
                    deadline: Some(deadline),
                },
                || Ok(SealRun { id, watermark }),
            )
            .await
    }
}

struct BeginRun {
    id: Uuid,
    started_at_ms: i64,
}

struct SealRun {
    id: Uuid,
    watermark: ForwardingWatermark,
}

async fn read_slot(db: &DatabaseTransaction, slot: i32) -> Result<Option<RunRecord>, DbErr> {
    let row = db.query_one_raw(Statement::from_sql_and_values(
        DatabaseBackend::Sqlite,
        "SELECT run_id,started_at_ms,publication_wakes,final_dispatches,fully_admitted_dispatches FROM gateway_run WHERE slot=?",
        [slot.into()],
    )).await?;
    row.map(|row| {
        let raw: String = row.try_get("", "run_id")?;
        let id = raw
            .parse::<Uuid>()
            .map_err(|error| DbErr::Type(error.to_string()))?;
        let count = |name: &str| -> Result<u64, DbErr> {
            u64::try_from(row.try_get::<i64>("", name)?)
                .map_err(|error| DbErr::Type(error.to_string()))
        };
        let watermark = if row
            .try_get::<Option<i64>>("", "publication_wakes")?
            .is_some()
        {
            Some(ForwardingWatermark {
                publication_wakes: count("publication_wakes")?,
                final_dispatches: count("final_dispatches")?,
                fully_admitted_dispatches: count("fully_admitted_dispatches")?,
            })
        } else {
            None
        };
        Ok(RunRecord {
            id,
            started_at_ms: row.try_get("", "started_at_ms")?,
            watermark,
        })
    })
    .transpose()
}

#[async_trait]
impl WriteCommand for BeginRun {
    type Output = Option<RunRecord>;
    type Error = StorageError;

    async fn execute(
        self,
        db: &DatabaseConnection,
        commit: WriteCommit,
    ) -> StorageResult<Self::Output> {
        let tx = begin_writer(db).await?;
        let outcome = async {
            let current = read_slot(&tx, 0).await.map_err(StorageError::database)?;
            let previous = read_slot(&tx, 1).await.map_err(StorageError::database)?;
            let result = if current
                .is_some_and(|run| run.id == self.id && run.started_at_ms == self.started_at_ms)
            {
                previous
            } else {
                if current.is_some_and(|run| run.id == self.id)
                    || previous.is_some_and(|run| run.id == self.id)
                {
                    return Err(StorageError::database(DbErr::Type(
                        "conflicting process run identity".into(),
                    )));
                }
                tx.execute_unprepared("DELETE FROM gateway_run WHERE slot=1")
                    .await
                    .map_err(StorageError::database)?;
                tx.execute_unprepared("UPDATE gateway_run SET slot=1 WHERE slot=0")
                    .await
                    .map_err(StorageError::database)?;
                tx.execute_raw(Statement::from_sql_and_values(
                    DatabaseBackend::Sqlite,
                    "INSERT INTO gateway_run(slot,run_id,started_at_ms) VALUES(0,?,?)",
                    [self.id.to_string().into(), self.started_at_ms.into()],
                ))
                .await
                .map_err(StorageError::database)?;
                current
            };
            Ok(result)
        }
        .await;
        commit.conclude(tx, outcome).await
    }
}

#[async_trait]
impl WriteCommand for SealRun {
    type Output = ();
    type Error = StorageError;

    async fn execute(self, db: &DatabaseConnection, commit: WriteCommit) -> StorageResult<()> {
        let tx = begin_writer(db).await?;
        let outcome = async {
        let run = read_slot(&tx, 0)
            .await
            .map_err(StorageError::database)?
            .filter(|record| record.id == self.id)
            .ok_or_else(|| StorageError::EntityNotFound("active process run".into()))?;
        if let Some(existing) = run.watermark {
            if existing != self.watermark {
                return Err(StorageError::database(DbErr::Type(
                    "process run already has a different watermark".into(),
                )));
            }
        } else {
            let value = self.watermark;
            let result = tx.execute_raw(Statement::from_sql_and_values(DatabaseBackend::Sqlite,
                "UPDATE gateway_run SET publication_wakes=?, final_dispatches=?, fully_admitted_dispatches=? WHERE slot=0 AND run_id=?",
                [i64::try_from(value.publication_wakes).map_err(StorageError::database)?.into(),
                 i64::try_from(value.final_dispatches).map_err(StorageError::database)?.into(),
                 i64::try_from(value.fully_admitted_dispatches).map_err(StorageError::database)?.into(),
                 self.id.to_string().into()])).await.map_err(StorageError::database)?;
            if result.rows_affected() != 1 {
                return Err(StorageError::UnexpectedMutationCount {
                    entity: "gateway_run",
                    expected: 1,
                    affected: result.rows_affected(),
                });
            }
        }
        Ok(())
        }.await;
        commit.conclude(tx, outcome).await
    }
}
