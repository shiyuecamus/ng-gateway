//! Persistence for committed app edits and their runtime activation evidence.

use super::AppRepository;
use crate::persistence::{
    app::{ActiveModel, Entity, Model},
    app_configuration::AppConfigurationRepository,
    configuration_state::ConfigurationState,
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
use sea_orm::{ActiveValue::Set, EntityTrait};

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
        let row = Self::create(&self.db, app.try_into().map_err(StorageError::database)?).await?;
        Self::validated_activation(row)
    }

    async fn update(&self, app: UpdateApp, expected: u64) -> NGResult<AppActivation> {
        let row = AppConfigurationRepository::advance(
            &self.db,
            app.try_into().map_err(StorageError::database)?,
            expected,
        )
        .await?;
        Self::validated_activation(row)
    }

    async fn change_status(
        &self,
        app_id: i32,
        status: Status,
        expected: u64,
    ) -> NGResult<AppActivation> {
        let row = AppConfigurationRepository::advance(
            &self.db,
            ActiveModel {
                id: Set(app_id),
                status: Set(status.into()),
                ..Default::default()
            },
            expected,
        )
        .await?;
        Self::validated_activation(row)
    }

    async fn record_activation(
        &self,
        app_id: i32,
        revision: u64,
        update: AppActivationUpdate<'_>,
    ) -> NGResult<()> {
        match update {
            AppActivationUpdate::Activating => {
                AppConfigurationRepository::mark_activating(&self.db, app_id, revision).await?;
            }
            AppActivationUpdate::Applied(status) => {
                let state = match status {
                    Status::Enabled => ConfigurationState::Active,
                    Status::Disabled => ConfigurationState::Disabled,
                };
                AppConfigurationRepository::mark_applied(&self.db, app_id, revision, state).await?;
            }
            AppActivationUpdate::Failed(reason) => {
                AppConfigurationRepository::mark_failed(&self.db, app_id, revision, reason).await?;
            }
        }
        Ok(())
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
