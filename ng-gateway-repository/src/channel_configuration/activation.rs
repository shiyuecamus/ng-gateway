//! Apply runtime activation outcomes to the installed SQLite catalog.

use super::{
    transition, ChannelConfigurationRepository, ConfigurationError, ConfigurationState,
    SqliteChannelConfiguration,
};
use crate::{
    persistence::{self, access::Dependencies},
    writer::{WriteAdmission, WriteClass, WriteCommand, WriteCommit},
};
use async_trait::async_trait;
use chrono::Utc;
use ng_gateway_domain::{
    domain::{
        configuration::ConfigurationView,
        control::access::{ControlObject, Grant},
    },
    error::{storage::StorageError, NGError, NGResult},
    lifecycle::StartupContext,
    ports::channel_activation::{
        ActivationProgress, ActivationUpdate, ActivationWriteError, Attempt,
        ChannelActivationStore, Grants,
    },
};
use ng_gateway_runtime::allocation::Buffer;
use sea_orm::{
    ConnectionTrait, DatabaseBackend, DatabaseConnection, DatabaseTransaction, Statement,
    TransactionTrait,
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
        let tx = self.db.begin().await.map_err(StorageError::database)?;
        let desired = i64::try_from(revision)?;
        if tx
            .query_one_raw(Statement::from_sql_and_values(
                DatabaseBackend::Sqlite,
                "SELECT 1 FROM channel_configuration WHERE channel_id=? AND desired_revision=?",
                [channel_id.into(), desired.into()],
            ))
            .await
            .map_err(StorageError::database)?
            .is_none()
        {
            return Err(NGError::ConfigurationConflict(
                "grant revision no longer owns this channel".into(),
            ));
        }
        let budget = self.writer.budget()?;
        Dependencies::Effective(desired)
            .visit(&tx, channel_id, |row| {
                if entries.len() == self.writer.application_work_limit() {
                    return Err(NGError::DataAdmission);
                }
                let kind = row
                    .try_get::<String>("", "target_kind")
                    .map_err(StorageError::database)?;
                let id = row
                    .try_get::<i32>("", "target_id")
                    .map_err(StorageError::database)?;
                let target = match kind.as_str() {
                    "point" => ControlObject::Point(id.try_into()?),
                    "action" => ControlObject::Action(id.try_into()?),
                    _ => return Err(NGError::InvalidStateError("unknown control target".into())),
                };
                let entry = Grant {
                    device_id: row
                        .try_get::<i32>("", "device_id")
                        .map_err(StorageError::database)?
                        .try_into()?,
                    target,
                    app_id: row
                        .try_get::<i32>("", "application_id")
                        .map_err(StorageError::database)?
                        .try_into()?,
                    app_revision: row
                        .try_get::<i64>("", "app_revision")
                        .map_err(StorageError::database)?
                        .try_into()?,
                };
                if entries.len() == entries.capacity() {
                    let size = (entries.len() * 2).max(16);
                    entries.try_grow_capacity(budget, size)?;
                }
                entries.try_push_with(|| entry)?;
                Ok(())
            })
            .await?;
        tx.commit().await.map_err(StorageError::database)?;
        Grants::new(
            revision
                .try_into()
                .map_err(|_| NGError::InvalidStateError("invalid grant revision".into()))?,
            entries,
            budget.clone(),
            self.writer.application_work_limit(),
        )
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

    async fn progress(&self, attempt: Attempt) -> NGResult<ActivationProgress> {
        progress(&self.db, self.boot, attempt).await
    }

    async fn update(
        &self,
        channel_id: i32,
        desired: u64,
        outcome: ActivationUpdate<'_>,
    ) -> Result<Attempt, ActivationWriteError> {
        let bytes = match &outcome {
            ActivationUpdate::PublicationBlocked(_, reason)
            | ActivationUpdate::Retired(_, reason)
            | ActivationUpdate::Failed(_, reason)
            | ActivationUpdate::Blocked(_, reason)
            | ActivationUpdate::Invalid(reason) => reason.len(),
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
                        ActivationUpdate::Confirming(attempt) => Outcome::Confirming(attempt),
                        ActivationUpdate::PublicationBlocked(attempt, reason) => {
                            Outcome::PublicationBlocked(attempt, reason.to_owned())
                        }
                        ActivationUpdate::Retired(attempt, reason) => {
                            Outcome::Retired(attempt, reason.to_owned())
                        }
                        ActivationUpdate::Blocked(attempt, reason) => {
                            Outcome::Blocked(attempt, reason.to_owned())
                        }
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
    Confirming(Attempt),
    Blocked(Attempt, String),
    PublicationBlocked(Attempt, String),
    Retired(Attempt, String),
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

/// Read both sides of the activation CAS in the same SQLite snapshot. A later
/// attempt for the same desired revision invalidates even an earlier Active receipt.
async fn progress<C: ConnectionTrait>(
    db: &C,
    boot: Uuid,
    attempt: Attempt,
) -> NGResult<ActivationProgress> {
    let changed = || NGError::ConfigurationConflict("activation owner or receipt changed".into());
    if attempt.boot_id != boot {
        return Err(changed());
    }
    let row = db
        .query_one_raw(Statement::from_sql_and_values(
            DatabaseBackend::Sqlite,
            "SELECT a.phase,c.state,c.applied_revision FROM activation_attempt a
         JOIN channel_configuration c ON c.channel_id=a.channel_id AND c.desired_revision=a.revision
         WHERE a.channel_id=?1 AND a.revision=?2 AND a.attempt=?3 AND a.boot_id=?4
         AND NOT EXISTS (SELECT 1 FROM activation_attempt newer
            WHERE newer.channel_id=?1 AND newer.revision=?2 AND newer.attempt>?3)",
            [
                attempt.channel_id.into(),
                i64::try_from(attempt.revision)?.into(),
                i64::try_from(attempt.number)?.into(),
                boot.to_string().into(),
            ],
        ))
        .await
        .map_err(StorageError::database)?
        .ok_or_else(changed)?;
    let phase = row
        .try_get::<String>("", "phase")
        .map_err(StorageError::database)?;
    let state = row
        .try_get::<ConfigurationState>("", "state")
        .map_err(StorageError::database)?;
    let applied = row
        .try_get::<Option<i64>>("", "applied_revision")
        .map_err(StorageError::database)?;
    let applied = applied == Some(i64::try_from(attempt.revision)?);
    match (phase.as_str(), state) {
        ("activating", ConfigurationState::Activating) => Ok(ActivationProgress::Installing),
        ("activating", ConfigurationState::Confirming) => Ok(ActivationProgress::Confirming),
        ("activating", ConfigurationState::Blocked) => Ok(ActivationProgress::Blocked),
        ("active", ConfigurationState::Active) if applied => Ok(ActivationProgress::Active),
        ("active", ConfigurationState::Blocked) if applied => {
            Ok(ActivationProgress::AwaitingGrants)
        }
        ("disabled", ConfigurationState::Disabled) if applied => Ok(ActivationProgress::Disabled),
        // Retirement after Active leaves the original installation receipt
        // intact. The same latest owner and applied revision must both match.
        ("active", ConfigurationState::Failed) if applied => Ok(ActivationProgress::Failed),
        ("failed", ConfigurationState::Failed) => Ok(ActivationProgress::Failed),
        _ => Err(changed()),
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
            Outcome::Retired(attempt, reason) => {
                if id != attempt.channel_id || desired != attempt.revision {
                    return Err(NGError::ConfigurationConflict(
                        "retired installation was superseded".into(),
                    ));
                }
                match progress(tx, self.boot, *attempt).await? {
                    ActivationProgress::Active | ActivationProgress::AwaitingGrants => {
                        // Retirement is not a new installation. Keep the successful
                        // receipt and its attempt number. Only its matching active
                        // configuration may be fenced as no longer available.
                        transition(
                            tx,
                            id,
                            desired,
                            ConfigurationState::Failed,
                            Some(reason.as_str()),
                            Some(&[ConfigurationState::Active, ConfigurationState::Blocked]),
                        )
                        .await?;
                        return Ok(*attempt);
                    }
                    ActivationProgress::Failed => return Ok(*attempt),
                    ActivationProgress::Installing
                    | ActivationProgress::Confirming
                    | ActivationProgress::Blocked => (*attempt, "failed", Some(reason.as_str())),
                    _ => {
                        return Err(NGError::ConfigurationConflict(
                            "retirement no longer owns this projection".into(),
                        ))
                    }
                }
            }
            Outcome::Confirming(attempt)
            | Outcome::Blocked(attempt, _)
            | Outcome::PublicationBlocked(attempt, _) => {
                if id != attempt.channel_id || desired != attempt.revision {
                    return Err(NGError::ConfigurationConflict(
                        "another installation owns this confirmation".into(),
                    ));
                }
                let prior = match progress(tx, self.boot, *attempt).await? {
                    ActivationProgress::Installing => ConfigurationState::Activating,
                    ActivationProgress::Confirming => ConfigurationState::Confirming,
                    ActivationProgress::Blocked => ConfigurationState::Blocked,
                    ActivationProgress::Active
                        if matches!(self.outcome, Outcome::PublicationBlocked(..)) =>
                    {
                        ConfigurationState::Active
                    }
                    ActivationProgress::AwaitingGrants
                        if matches!(self.outcome, Outcome::PublicationBlocked(..)) =>
                    {
                        return Ok(*attempt)
                    }
                    _ => {
                        return Err(NGError::ConfigurationConflict(
                            "activation receipt is already terminal".into(),
                        ))
                    }
                };
                let (next, reason) = match &self.outcome {
                    Outcome::Blocked(_, reason) | Outcome::PublicationBlocked(_, reason) => {
                        (ConfigurationState::Blocked, Some(reason.as_str()))
                    }
                    _ => (ConfigurationState::Confirming, None),
                };
                if prior != next {
                    transition(tx, id, desired, next, reason, Some(&[prior])).await?;
                }
                return Ok(*attempt);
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
            if matches!(self.outcome, Outcome::Active(_))
                && progress(tx, self.boot, attempt).await? == ActivationProgress::AwaitingGrants
            {
                transition(
                    tx,
                    id,
                    desired,
                    ConfigurationState::Active,
                    None,
                    Some(&[ConfigurationState::Blocked]),
                )
                .await?;
                return Ok(attempt);
            }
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
            Outcome::Failed(_, reason) | Outcome::Retired(_, reason) => {
                ChannelConfigurationRepository::mark_failed(tx, id, desired, &reason).await?;
            }
            Outcome::Activating
            | Outcome::Confirming(_)
            | Outcome::Blocked(_, _)
            | Outcome::PublicationBlocked(..) => {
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
