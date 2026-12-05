//! Persistence for committed app edits and their runtime activation evidence.

use super::AppRepository;
use crate::{
    persistence::{
        app::{ActiveModel, Entity, Model},
        app_configuration::AppConfigurationRepository,
        configuration_state::ConfigurationState,
    },
    writer::{input as writer_input, WriteAdmission, WriteClass, WriteCommand, WriteCommit},
};
use async_trait::async_trait;
use ng_gateway_domain::{
    domain::app::{AppActivation, NewApp, UpdateApp},
    enums::common::Status,
    error::{storage::StorageError, NGError, NGResult},
    ports::app::{
        AppActivationUpdate, AppConfigurationPreimage, AppConfigurationStore, AppStartupRow,
    },
};
use ng_gateway_runtime::admission::ByteLease;
use sea_orm::{ActiveValue::Set, DatabaseConnection, EntityTrait, TransactionTrait};

#[async_trait]
impl AppConfigurationStore for AppRepository {
    async fn startup_topology(&self) -> NGResult<Vec<AppStartupRow>> {
        Ok(Self::find_with_sub(&self.db)
            .await?
            .into_iter()
            .map(|(row, subscription)| AppStartupRow {
                activation: Self::validated_activation(row),
                subscription,
            })
            .collect())
    }

    async fn preimage(&self, app_id: i32) -> NGResult<Option<AppConfigurationPreimage>> {
        let row = Entity::find_by_id(app_id)
            .one(&self.db)
            .await
            .map_err(StorageError::database)?;
        Ok(row.map(|row| {
            let revision = row
                .validate_configuration()
                .map_err(|error| NGError::InvalidStateError(error.to_string()));
            AppConfigurationPreimage {
                plugin_id: row.plugin_id,
                config: row.config,
                queue_policy: row.queue_policy,
                revision,
            }
        }))
    }

    async fn create(&self, app: NewApp) -> NGResult<AppActivation> {
        self.change(AppChange::Create(app)).await
    }

    async fn update(&self, app: UpdateApp, expected: u64) -> NGResult<AppActivation> {
        self.change(AppChange::Update(app, expected)).await
    }

    async fn change_status(
        &self,
        app_id: i32,
        status: Status,
        expected: u64,
    ) -> NGResult<AppActivation> {
        self.change(AppChange::Status(app_id, status, expected))
            .await
    }

    async fn record_activation(
        &self,
        app_id: i32,
        revision: u64,
        update: AppActivationUpdate<'_>,
    ) -> NGResult<()> {
        let bytes = match &update {
            AppActivationUpdate::Failed(reason) => reason.len(),
            _ => 0,
        };
        self.writer
            .submit(
                WriteAdmission {
                    class: WriteClass::Completion,
                    bytes,
                    work: 1,
                    deadline: None,
                },
                || {
                    let credit = self.writer.retain_input(bytes)?;
                    let update = match update {
                        AppActivationUpdate::Activating => OwnedActivation::Activating,
                        AppActivationUpdate::Applied(s) => OwnedActivation::Applied(s),
                        AppActivationUpdate::Failed(s) => OwnedActivation::Failed(s.to_owned()),
                    };
                    Ok(Activation {
                        app_id,
                        revision,
                        update,
                        _credit: credit,
                    })
                },
            )
            .await
    }
}

impl AppRepository {
    fn validated_activation(row: Model) -> NGResult<AppActivation> {
        let revision = row
            .validate_configuration()
            .map_err(|error| NGError::ConfigurationError(error.to_string()))?;
        Ok(Self::activation(row, revision))
    }

    pub(super) fn activation(row: Model, revision: u64) -> AppActivation {
        AppActivation {
            id: row.id,
            plugin_id: row.plugin_id,
            name: row.name,
            config: row.config,
            retry_policy: row.retry_policy,
            queue_policy: row.queue_policy,
            status: row.status.into(),
            revision,
        }
    }
}

enum AppChange {
    Create(NewApp),
    Update(UpdateApp, u64),
    Status(i32, Status, u64),
}
struct Change {
    input: AppChange,
    _credit: ByteLease,
}

impl AppRepository {
    async fn change(&self, mut input: AppChange) -> NGResult<AppActivation> {
        let mut admission = WriteAdmission {
            class: WriteClass::Application,
            bytes: 0,
            work: 1,
            deadline: None,
        };
        match &input {
            AppChange::Create(x) => {
                admission.charge_bytes(x.name.capacity())?;
                if let Some(text) = &x.description {
                    admission.charge_bytes(text.capacity())?;
                }
                admission.charge_json(&x.config, self.writer.application_work_limit())?;
            }
            AppChange::Update(x, _) => {
                admission.charge_bytes(x.name.capacity())?;
                admission.charge_bytes(x.expected_revision.capacity())?;
                if let Some(Some(text)) = &x.description {
                    admission.charge_bytes(text.capacity())?;
                }
                admission.charge_json(&x.config, self.writer.application_work_limit())?;
            }
            AppChange::Status(..) => {}
        }
        self.writer
            .submit(admission, || {
                let credit = self.writer.retain_input(admission.bytes)?;
                match &mut input {
                    AppChange::Create(x) => writer_input::compact_numbers(&mut x.config),
                    AppChange::Update(x, _) => writer_input::compact_numbers(&mut x.config),
                    AppChange::Status(..) => {}
                }
                Ok(Change {
                    input,
                    _credit: credit,
                })
            })
            .await
    }
}

#[async_trait]
impl WriteCommand for Change {
    type Output = AppActivation;
    type Error = NGError;
    async fn execute(
        self,
        db: &DatabaseConnection,
        commit: WriteCommit,
    ) -> NGResult<AppActivation> {
        let tx = db.begin().await.map_err(StorageError::database)?;
        let result: NGResult<AppActivation> = async {
            let row = match self.input {
                AppChange::Create(app) => {
                    AppRepository::create(&tx, app.try_into().map_err(StorageError::database)?)
                        .await?
                }
                AppChange::Update(app, expected) => {
                    AppConfigurationRepository::advance(
                        &tx,
                        app.try_into().map_err(StorageError::database)?,
                        expected,
                    )
                    .await?
                }
                AppChange::Status(id, status, expected) => {
                    AppConfigurationRepository::advance(
                        &tx,
                        ActiveModel {
                            id: Set(id),
                            status: Set(status.into()),
                            ..Default::default()
                        },
                        expected,
                    )
                    .await?
                }
            };
            AppRepository::validated_activation(row)
        }
        .await;
        commit.conclude(tx, result).await
    }
}

enum OwnedActivation {
    Activating,
    Applied(Status),
    Failed(String),
}
struct Activation {
    app_id: i32,
    revision: u64,
    update: OwnedActivation,
    _credit: ByteLease,
}
#[async_trait]
impl WriteCommand for Activation {
    type Output = ();
    type Error = NGError;
    async fn execute(self, db: &DatabaseConnection, commit: WriteCommit) -> NGResult<()> {
        let app_id = self.app_id;
        let revision = self.revision;
        let tx = db.begin().await.map_err(StorageError::database)?;
        let result: NGResult<()> = async {
            match self.update {
                OwnedActivation::Activating => {
                    AppConfigurationRepository::mark_activating(&tx, app_id, revision).await?;
                }
                OwnedActivation::Applied(status) => {
                    let state = match status {
                        Status::Enabled => ConfigurationState::Active,
                        Status::Disabled => ConfigurationState::Disabled,
                    };
                    AppConfigurationRepository::mark_applied(&tx, app_id, revision, state).await?;
                }
                OwnedActivation::Failed(reason) => {
                    AppConfigurationRepository::mark_failed(&tx, app_id, revision, &reason).await?;
                }
            }
            Ok(())
        }
        .await;
        commit.conclude(tx, result).await
    }
}
