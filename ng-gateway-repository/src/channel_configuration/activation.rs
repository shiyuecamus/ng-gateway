//! Apply runtime activation outcomes to the installed SQLite catalog.

use super::{ChannelConfigurationRepository, ConfigurationError, SqliteChannelConfiguration};
use crate::{
    persistence,
    writer::{WriteAdmission, WriteClass, WriteCommand, WriteCommit},
};
use async_trait::async_trait;
use chrono::Utc;
use futures_util::TryStreamExt;
use ng_gateway_domain::{
    domain::{
        configuration::ConfigurationView,
        control::access::{Grant, Grants, Subject},
    },
    error::{storage::StorageError, NGError, NGResult},
    lifecycle::StartupContext,
    ports::channel_activation::{
        ActivationUpdate, ActivationWriteError, Attempt, ChannelActivationStore,
    },
};
use ng_gateway_runtime::allocation::Buffer;
use sea_orm::{
    ConnectionTrait, DatabaseBackend, DatabaseConnection, DatabaseTransaction, Statement,
    StreamTrait,
};
use uuid::Uuid;

impl From<ConfigurationError> for ActivationWriteError {
    fn from(error: ConfigurationError) -> Self {
        NGError::from(error).into()
    }
}

#[async_trait]
impl ChannelActivationStore for SqliteChannelConfiguration {
    async fn grants(&self, channel_id: i32, revision: u64) -> NGResult<Grants> {
        let mut entries = Buffer::default();
        let mut stream = self
            .db
            .stream_raw(Statement::from_sql_and_values(
                DatabaseBackend::Sqlite,
                "SELECT e.device_id,e.target_kind,e.target_id,e.application_id,e.app_revision
             FROM control_exposure e JOIN device d ON d.id=e.device_id AND d.status=0
             JOIN app a ON a.id=e.application_id AND a.desired_revision=e.app_revision
             JOIN channel_configuration c ON c.channel_id=d.channel_id
             WHERE d.channel_id=? AND c.desired_revision=? AND e.revision<=c.desired_revision
             ORDER BY e.device_id,e.target_kind,e.target_id,e.application_id LIMIT ?",
                [
                    channel_id.into(),
                    i64::try_from(revision)?.into(),
                    i64::try_from(self.writer.application_work_limit() + 1)?.into(),
                ],
            ))
            .await
            .map_err(StorageError::database)?;
        let budget = self.writer.budget()?;
        while let Some(row) = stream.try_next().await.map_err(StorageError::database)? {
            if entries.len() == self.writer.application_work_limit() {
                return Err(NGError::DataAdmission);
            }
            let kind = row
                .try_get::<String>("", "target_kind")
                .map_err(StorageError::database)?;
            let subject = match kind.as_str() {
                "point" => Subject::Point,
                "action" => Subject::Action,
                _ => return Err(NGError::InvalidStateError("unknown control target".into())),
            };
            let entry = Grant {
                device_id: row
                    .try_get("", "device_id")
                    .map_err(StorageError::database)?,
                subject,
                target_id: row
                    .try_get("", "target_id")
                    .map_err(StorageError::database)?,
                app_id: row
                    .try_get("", "application_id")
                    .map_err(StorageError::database)?,
                app_revision: u64::try_from(
                    row.try_get::<i64>("", "app_revision")
                        .map_err(StorageError::database)?,
                )?,
            };
            if entries.len() == entries.capacity() {
                let size = (entries.len() * 2).max(16);
                entries.try_grow_capacity(budget, size)?;
            }
            entries.try_push_with(|| entry)?;
        }
        entries.sort_unstable();
        Ok(Grants { revision, entries })
    }

    async fn view(&self, channel_id: i32) -> NGResult<Option<ConfigurationView>> {
        ChannelConfigurationRepository::get(&self.db, channel_id)
            .await?
            .as_ref()
            .map(ConfigurationView::try_from)
            .transpose()
            .map_err(StorageError::database)
            .map_err(NGError::from)
    }

    async fn update(
        &self,
        channel_id: i32,
        desired: u64,
        outcome: ActivationUpdate<'_>,
    ) -> Result<Attempt, ActivationWriteError> {
        let bytes = match &outcome {
            ActivationUpdate::Failed(_, reason) | ActivationUpdate::Invalid(reason) => reason.len(),
            _ => 0,
        };
        let admission = WriteAdmission {
            class: WriteClass::Completion,
            bytes,
            work: 4,
            deadline: None,
        };
        self.writer
            .submit(admission, || {
                Ok(Activation {
                    boot: self.boot,
                    channel_id,
                    desired,
                    outcome: match outcome {
                        ActivationUpdate::Activating => Outcome::Activating,
                        ActivationUpdate::Active(attempt) => Outcome::Active(attempt),
                        ActivationUpdate::Disabled(attempt) => Outcome::Disabled(attempt),
                        ActivationUpdate::Failed(attempt, reason) => {
                            Outcome::Failed(Some(attempt), reason.to_owned())
                        }
                        ActivationUpdate::Invalid(reason) => {
                            Outcome::Failed(None, reason.to_owned())
                        }
                    },
                })
            })
            .await
            .map_err(ActivationWriteError::from)
    }
}

enum Outcome {
    Activating,
    Active(Attempt),
    Disabled(Attempt),
    Failed(Option<Attempt>, String),
}
struct Activation {
    boot: Uuid,
    channel_id: i32,
    desired: u64,
    outcome: Outcome,
}

/// Startup fences all unfinished attempts in bounded pages. Normal startup does not
/// execute one additional SQL statement for each of the potentially many channels.
struct Interrupt(usize);

impl SqliteChannelConfiguration {
    pub(super) async fn interrupt_attempts(&self, context: &StartupContext) -> NGResult<()> {
        let page = self.writer.application_work_limit().clamp(1, 256);
        loop {
            context.check()?;
            let affected = self
                .writer
                .submit(
                    WriteAdmission {
                        class: WriteClass::Control,
                        bytes: size_of::<Interrupt>(),
                        work: page,
                        deadline: Some(context.deadline),
                    },
                    || Ok(Interrupt(page)),
                )
                .await?;
            if affected < page as u64 {
                return Ok(());
            }
        }
    }
}

#[async_trait]
impl WriteCommand for Interrupt {
    type Output = u64;
    type Error = NGError;
    async fn execute(self, db: &DatabaseConnection, commit: WriteCommit) -> NGResult<u64> {
        let tx = persistence::begin_writer(db).await?;
        let result=tx.execute_raw(Statement::from_sql_and_values(DatabaseBackend::Sqlite,
            "UPDATE activation_attempt SET phase='interrupted',finished_ms=? WHERE phase='activating' AND channel_id IN
              (SELECT channel_id FROM activation_attempt WHERE phase='activating' ORDER BY channel_id LIMIT ?)",
            [Utc::now().timestamp_millis().into(),i64::try_from(self.0)?.into()])).await
            .map(|outcome|outcome.rows_affected()).map_err(StorageError::database).map_err(NGError::from);
        commit.conclude(tx, result).await
    }
}

impl Activation {
    async fn begin(&self, tx: &DatabaseTransaction) -> NGResult<Attempt> {
        let revision = i64::try_from(self.desired)?;
        let row=tx.query_one_raw(Statement::from_sql_and_values(DatabaseBackend::Sqlite,
            "INSERT INTO activation_attempt(channel_id,revision,attempt,boot_id,phase,started_ms)
             SELECT ?1,?2,coalesce(max(attempt),0)+1,?3,'activating',?4 FROM activation_attempt
             WHERE channel_id=?1 AND revision=?2 RETURNING attempt",
            [self.channel_id.into(),revision.into(),self.boot.to_string().into(),Utc::now().timestamp_millis().into()]))
            .await.map_err(StorageError::database)?.ok_or_else(||NGError::ConfigurationConflict("activation identity missing".into()))?;
        Ok(Attempt {
            boot_id: self.boot,
            channel_id: self.channel_id,
            revision: self.desired,
            number: u64::try_from(
                row.try_get::<i64>("", "attempt")
                    .map_err(StorageError::database)?,
            )?,
        })
    }

    /// The success or failure and its witness are one CAS. A late callback cannot
    /// finish a later retry, even if both attempts target the same revision.
    async fn record(self, tx: &DatabaseTransaction) -> NGResult<Attempt> {
        let id = self.channel_id;
        let desired = self.desired;
        let (attempt, phase, diagnostic) = match &self.outcome {
            Outcome::Activating => {
                ChannelConfigurationRepository::mark_activating(tx, id, desired).await?;
                return self.begin(tx).await;
            }
            Outcome::Active(attempt) => (*attempt, "active", None),
            Outcome::Disabled(attempt) => (*attempt, "disabled", None),
            Outcome::Failed(prior, reason) => {
                let attempt = if let Some(attempt) = prior {
                    *attempt
                } else {
                    self.begin(tx).await?
                };
                (attempt, "failed", Some(reason.as_str()))
            }
        };
        if attempt.boot_id != self.boot || attempt.channel_id != id || attempt.revision != desired {
            return Err(NGError::ConfigurationConflict(
                "another activation owns this outcome".into(),
            ));
        }
        let receipt = tx
            .execute_raw(Statement::from_sql_and_values(
                DatabaseBackend::Sqlite,
                "UPDATE activation_attempt SET phase=?,diagnostic=?,finished_ms=?
             WHERE channel_id=? AND revision=? AND attempt=? AND boot_id=? AND phase='activating'",
                [
                    phase.into(),
                    diagnostic.into(),
                    Utc::now().timestamp_millis().into(),
                    id.into(),
                    i64::try_from(desired)?.into(),
                    i64::try_from(attempt.number)?.into(),
                    self.boot.to_string().into(),
                ],
            ))
            .await
            .map_err(StorageError::database)?;
        if receipt.rows_affected() != 1 {
            return Err(NGError::ConfigurationConflict(
                "the original activation attempt is no longer open".into(),
            ));
        }
        match self.outcome {
            Outcome::Active(_) => {
                ChannelConfigurationRepository::mark_active(tx, id, desired).await?;
            }
            Outcome::Disabled(_) => {
                ChannelConfigurationRepository::mark_disabled(tx, id, desired).await?;
            }
            Outcome::Failed(_, reason) => {
                ChannelConfigurationRepository::mark_failed(tx, id, desired, &reason).await?;
            }
            Outcome::Activating => {
                return Err(NGError::InvalidStateError(
                    "invalid activation completion".into(),
                ))
            }
        }
        Ok(attempt)
    }
}

#[async_trait]
impl WriteCommand for Activation {
    type Output = Attempt;
    type Error = NGError;
    async fn execute(self, db: &DatabaseConnection, commit: WriteCommit) -> NGResult<Attempt> {
        let tx = persistence::begin_writer(db).await?;
        let result = self.record(&tx).await;
        commit.conclude(tx, result).await
    }
}
