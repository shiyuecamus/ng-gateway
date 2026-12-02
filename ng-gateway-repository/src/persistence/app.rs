//! Private persisted northward application rows and write mappings.

use super::{configuration_state::ConfigurationState, integer_enum::Status, policy_error};
use ng_gateway_domain::domain::app::{NewApp, UpdateApp};
use sea_orm::{
    entity::prelude::{
        ActiveModelBehavior, DateTimeUtc, DbErr, DeriveEntityModel, DerivePrimaryKey,
        DeriveRelation, EntityTrait, EnumIter, PrimaryKeyTrait,
    },
    ActiveValue::{NotSet, Set},
};
use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, PartialEq, DeriveEntityModel, Serialize, Deserialize)]
#[sea_orm(table_name = "app")]
pub struct Model {
    #[sea_orm(primary_key)]
    pub id: i32,
    pub plugin_id: i32,
    pub name: String,
    pub description: Option<String>,
    pub config: serde_json::Value,
    pub retry_policy: serde_json::Value,
    pub queue_policy: serde_json::Value,
    pub status: Status,
    pub created_at: Option<DateTimeUtc>,
    pub updated_at: Option<DateTimeUtc>,
    /// Positive generation of the desired persisted app configuration.
    pub desired_revision: i64,
    /// Last revision whose runtime activation completed.
    pub applied_revision: Option<i64>,
    /// Activation status of the current desired revision.
    pub configuration_state: ConfigurationState,
    /// Bounded failure reason for a failed activation.
    pub activation_error: Option<String>,
    pub configuration_updated_at: Option<DateTimeUtc>,
}

impl Model {
    /// Reject impossible activation evidence before exposing it to operators.
    pub fn validate_configuration(&self) -> Result<u64, DbErr> {
        let desired = u64::try_from(self.desired_revision)
            .ok()
            .filter(|revision| *revision > 0)
            .ok_or_else(|| DbErr::Type("app desired revision must be positive".into()))?;
        let applied = self
            .applied_revision
            .map(|revision| {
                u64::try_from(revision)
                    .ok()
                    .filter(|revision| *revision > 0 && *revision <= desired)
                    .ok_or_else(|| DbErr::Type("app applied revision is invalid".into()))
            })
            .transpose()?;
        if matches!(
            self.configuration_state,
            ConfigurationState::Active | ConfigurationState::Disabled
        ) && applied != Some(desired)
        {
            return Err(DbErr::Type(
                "active app configuration must apply the desired revision".into(),
            ));
        }
        if self.configuration_updated_at.is_none() {
            return Err(DbErr::Type("app configuration timestamp is missing".into()));
        }
        match (self.configuration_state, self.activation_error.as_deref()) {
            (ConfigurationState::Failed, Some(error))
                if !error.trim().is_empty() && error.len() <= 4096 => {}
            (ConfigurationState::Failed, _) => {
                return Err(DbErr::Type(
                    "failed app configuration needs an error".into(),
                ));
            }
            (_, None) => {}
            (_, Some(_)) => {
                return Err(DbErr::Type("nonfailed app has activation error".into()));
            }
        }
        Ok(desired)
    }
}

#[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
pub enum Relation {}

impl TryFrom<NewApp> for ActiveModel {
    type Error = DbErr;

    fn try_from(value: NewApp) -> Result<Self, Self::Error> {
        let (retry_policy, queue_policy) = value.encoded_policies().map_err(policy_error)?;
        Ok(Self {
            plugin_id: Set(value.plugin_id),
            name: Set(value.name),
            description: Set(value.description),
            config: Set(value.config),
            retry_policy: Set(retry_policy),
            queue_policy: Set(queue_policy),
            ..Self::default()
        })
    }
}

impl TryFrom<UpdateApp> for ActiveModel {
    type Error = DbErr;

    fn try_from(value: UpdateApp) -> Result<Self, Self::Error> {
        let retry_policy = value.encoded_retry_policy().map_err(policy_error)?;
        Ok(Self {
            id: Set(value.id),
            name: Set(value.name),
            description: value.description.map_or(NotSet, Set),
            config: Set(value.config),
            retry_policy: Set(retry_policy),
            ..Self::default()
        })
    }
}

impl ActiveModelBehavior for ActiveModel {}
