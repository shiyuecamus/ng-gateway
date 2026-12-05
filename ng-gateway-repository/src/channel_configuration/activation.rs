//! Apply runtime activation outcomes to the installed SQLite catalog.

use super::{ChannelConfigurationRepository, ConfigurationError, SqliteChannelConfiguration};
use crate::{
    persistence,
    writer::{WriteAdmission, WriteClass, WriteCommand, WriteCommit},
};
use async_trait::async_trait;
use ng_gateway_domain::{
    domain::configuration::ConfigurationView,
    error::{storage::StorageError, NGError, NGResult},
    ports::channel_activation::{ActivationUpdate, ActivationWriteError, ChannelActivationStore},
};
use sea_orm::DatabaseConnection;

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
        let bytes = match &outcome {
            ActivationUpdate::Failed(reason) => reason.len(),
            _ => 0,
        };
        let admission = WriteAdmission {
            class: WriteClass::Completion,
            bytes,
            work: 1,
            deadline: None,
        };
        self.writer
            .submit(admission, || {
                Ok(Activation {
                    channel_id,
                    desired,
                    outcome: match outcome {
                        ActivationUpdate::Activating => Outcome::Activating,
                        ActivationUpdate::Active => Outcome::Active,
                        ActivationUpdate::Disabled => Outcome::Disabled,
                        ActivationUpdate::Failed(reason) => Outcome::Failed(reason.to_owned()),
                    },
                })
            })
            .await
            .map_err(ActivationWriteError::from)
    }
}

enum Outcome {
    Activating,
    Active,
    Disabled,
    Failed(String),
}
struct Activation {
    channel_id: i32,
    desired: u64,
    outcome: Outcome,
}

#[async_trait]
impl WriteCommand for Activation {
    type Output = ();
    type Error = NGError;
    async fn execute(self, db: &DatabaseConnection, commit: WriteCommit) -> NGResult<()> {
        let channel_id = self.channel_id;
        let desired = self.desired;
        let tx = persistence::begin_writer(db).await?;
        let result: NGResult<()> = async {
            match self.outcome {
                Outcome::Activating => {
                    ChannelConfigurationRepository::mark_activating(&tx, channel_id, desired)
                        .await?;
                }
                Outcome::Active => {
                    ChannelConfigurationRepository::mark_active(&tx, channel_id, desired).await?;
                }
                Outcome::Disabled => {
                    ChannelConfigurationRepository::mark_disabled(&tx, channel_id, desired).await?;
                }
                Outcome::Failed(reason) => {
                    ChannelConfigurationRepository::mark_failed(&tx, channel_id, desired, &reason)
                        .await?;
                }
            }
            Ok(())
        }
        .await;
        commit.conclude(tx, result).await
    }
}
