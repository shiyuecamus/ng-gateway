//! Apply runtime activation outcomes to the installed SQLite catalog.

use super::{ChannelConfigurationRepository, ConfigurationError, SqliteChannelConfiguration};
use async_trait::async_trait;
use ng_gateway_domain::{
    domain::configuration::ConfigurationView,
    error::{storage::StorageError, NGError, NGResult},
    ports::channel_activation::{ActivationUpdate, ActivationWriteError, ChannelActivationStore},
};

impl From<ConfigurationError> for ActivationWriteError {
    fn from(error: ConfigurationError) -> Self {
        NGError::from(error).into()
    }
}

#[async_trait]
impl ChannelActivationStore for SqliteChannelConfiguration {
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
    ) -> Result<(), ActivationWriteError> {
        match outcome {
            ActivationUpdate::Activating => {
                ChannelConfigurationRepository::mark_activating(&self.db, channel_id, desired)
                    .await?;
            }
            ActivationUpdate::Active => {
                ChannelConfigurationRepository::mark_active(&self.db, channel_id, desired).await?;
            }
            ActivationUpdate::Disabled => {
                ChannelConfigurationRepository::mark_disabled(&self.db, channel_id, desired)
                    .await?;
            }
            ActivationUpdate::Failed(reason) => {
                ChannelConfigurationRepository::mark_failed(&self.db, channel_id, desired, reason)
                    .await?;
            }
        }
        Ok(())
    }
}
