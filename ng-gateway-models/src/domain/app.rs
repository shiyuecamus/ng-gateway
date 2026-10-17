use super::common::{PageParams, TimeRangeParams};
use crate::{
    entities::app::{ActiveModel, Entity as NorthwardAppEntity},
    enums::common::Status,
    initializer::SeedableTrait,
};
use chrono::{DateTime, Utc};
use ng_gateway_sdk::{
    northward::model::QueuePolicy, retry::RetryPolicy, supervision::state::ConnectionState,
};
use sea_orm::{ActiveValue, DeriveIntoActiveModel, FromQueryResult, IntoActiveModel};
use serde::{Deserialize, Serialize};
use serde_aux::prelude::*;
use validator::{Validate, ValidationError};

/// Page query parameters for northward app listing
#[derive(Debug, Clone, Deserialize, Validate)]
#[serde(rename_all = "camelCase")]
pub struct AppPageParams {
    /// Optional fuzzy search by app name
    pub name: Option<String>,
    /// Optional filter by plugin id
    #[serde(default, deserialize_with = "deserialize_option_number_from_string")]
    pub plugin_id: Option<i32>,
    /// Optional filter by status
    #[serde(default, deserialize_with = "deserialize_option_number_from_string")]
    pub status: Option<i32>,
    /// Pagination parameters
    #[serde(flatten)]
    #[validate(nested)]
    pub page: PageParams,
    /// Time range parameters
    #[serde(flatten)]
    #[validate(nested)]
    pub time_range: TimeRangeParams,
}

/// Northward app information used for read-only responses
#[derive(Debug, Serialize, Clone, Deserialize, FromQueryResult)]
#[serde(rename_all = "camelCase")]
pub struct AppInfo {
    /// App id
    pub id: i32,
    /// Plugin id
    pub plugin_id: i32,
    /// Exact plugin type identifier.
    pub plugin_type: String,
    /// App name
    pub name: String,
    /// App description
    pub description: Option<String>,
    /// App config
    pub config: serde_json::Value,
    /// App retry policy
    pub retry_policy: RetryPolicy,
    /// App queue policy
    pub queue_policy: QueuePolicy,
    /// App status
    pub status: Status,
    /// App created at
    pub created_at: DateTime<Utc>,
    /// App updated at
    pub updated_at: DateTime<Utc>,
    /// Persisted desired revision as a lossless decimal string.
    pub desired_revision: String,
    pub applied_revision: Option<String>,
    pub configuration_state: crate::domain::configuration::ConfigurationState,
    pub activation_error: Option<String>,
    pub configuration_updated_at: DateTime<Utc>,
    /// Connection state from runtime manager (optional, not from database)
    #[sea_orm(skip)]
    #[serde(skip_deserializing, default)]
    pub connection_state: Option<ConnectionState>,
}

/// New northward app for insertion
#[derive(Clone, Debug, PartialEq, DeriveIntoActiveModel, Validate, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct NewApp {
    pub plugin_id: i32,
    pub name: String,
    pub description: Option<String>,
    pub config: serde_json::Value,
    pub retry_policy: RetryPolicy,
    #[validate(custom(function = "validate_queue_policy"))]
    pub queue_policy: QueuePolicy,
}

impl SeedableTrait for NewApp {
    type ActiveModel = ActiveModel;
    type Entity = NorthwardAppEntity;

    fn get_active_model(&self) -> Self::ActiveModel {
        self.clone().into_active_model()
    }
}

/// Payload to update an existing northward app
#[derive(Clone, Debug, PartialEq, Deserialize, Serialize, Validate)]
#[serde(rename_all = "camelCase")]
pub struct UpdateApp {
    /// App id
    pub id: i32,
    /// App name
    pub name: String,
    /// App description
    pub description: Option<Option<String>>,
    /// App config
    pub config: serde_json::Value,
    /// App retry policy
    pub retry_policy: RetryPolicy,
    /// App queue policy
    #[validate(custom(function = "validate_queue_policy"))]
    pub queue_policy: QueuePolicy,
    /// The exact desired revision seen by the operator before editing.
    #[validate(length(min = 1, max = 19))]
    pub expected_revision: String,
}

impl UpdateApp {
    pub fn into_active_model(self) -> ActiveModel {
        ActiveModel {
            id: ActiveValue::Set(self.id),
            name: ActiveValue::Set(self.name),
            description: self
                .description
                .map_or(ActiveValue::NotSet, ActiveValue::Set),
            config: ActiveValue::Set(self.config),
            retry_policy: ActiveValue::Set(self.retry_policy),
            queue_policy: ActiveValue::Set(self.queue_policy),
            ..Default::default()
        }
    }
}

/// Change northward app status payload
#[derive(Clone, Debug, PartialEq, Validate, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ChangeAppStatus {
    /// App id
    pub id: i32,
    /// Target status
    pub status: Status,
    #[validate(length(min = 1, max = 19))]
    pub expected_revision: String,
}

impl ChangeAppStatus {
    pub fn into_active_model(self) -> ActiveModel {
        ActiveModel {
            id: ActiveValue::Set(self.id),
            status: ActiveValue::Set(self.status),
            ..Default::default()
        }
    }
}

/// Delete only the app revision the operator actually inspected.
#[derive(Debug, Deserialize, Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct DeleteAppRequest {
    #[validate(length(min = 1, max = 19))]
    pub expected_revision: String,
}

/// Reject delivery budgets at the API boundary before persisting app configuration.
fn validate_queue_policy(policy: &QueuePolicy) -> Result<(), ValidationError> {
    policy.validate().map_err(|error| {
        let mut validation = ValidationError::new("invalid_delivery_budget");
        validation.message = Some(error.to_string().into());
        validation
    })
}
