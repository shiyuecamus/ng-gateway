use crate::{enums::common::Status, error::PolicyError};
use chrono::{DateTime, Utc};
use ng_gateway_models::query::PageWindow;
use ng_gateway_sdk::{
    northward::model::QueuePolicy, retry::RetryPolicy, supervision::state::ConnectionState,
};
use serde::{Deserialize, Serialize};
use validator::{Validate, ValidationError};

/// Checked numbered northward selection consumed by persistence.
#[derive(Debug, Clone)]
pub struct AppPageQuery {
    /// Checked one-based window and SQLite offset.
    pub window: PageWindow,
    /// Application name substring.
    pub name: Option<String>,
    /// Exact owning plugin identifier.
    pub plugin_id: Option<i32>,
    /// Exact stored status value.
    pub status: Option<i32>,
    /// Inclusive lower creation-time bound.
    pub start_time: Option<DateTime<Utc>>,
    /// Inclusive upper creation-time bound.
    pub end_time: Option<DateTime<Utc>>,
}

/// Northward app information used for read-only responses
#[derive(Debug, Serialize, Clone, Deserialize)]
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
    #[serde(skip_deserializing, default)]
    pub connection_state: Option<ConnectionState>,
}

/// Activation fields moved from the app revision returned by the committed write.
pub struct AppActivation {
    /// Stable application identifier.
    pub id: i32,
    /// Installed plugin identifier.
    pub plugin_id: i32,
    /// Original app name.
    pub name: String,
    /// Raw plugin config converted only at the original activation stage.
    pub config: serde_json::Value,
    /// Raw retry policy decoded at actor creation.
    pub retry_policy: serde_json::Value,
    /// Raw delivery policy decoded at actor creation.
    pub queue_policy: serde_json::Value,
    /// Persisted enabled or disabled status.
    pub status: Status,
    /// Validated CAS revision from the exact returned row.
    pub revision: u64,
}

/// Typed runtime policies decoded from one persisted app revision.
#[derive(Debug, Clone, Copy)]
pub struct AppPolicies {
    /// Checked connection retry parameters from the same stored app revision.
    pub retry: RetryPolicy,
    /// Checked delivery limits from that stored app revision.
    pub queue: QueuePolicy,
}

impl AppPolicies {
    /// Decode the original stored policies in the actor's activation order.
    pub fn decode(
        retry: &serde_json::Value,
        queue: &serde_json::Value,
    ) -> Result<Self, PolicyError> {
        let retry = RetryPolicy::deserialize(retry)?;
        let queue = QueuePolicy::deserialize(queue)?;
        Self::validate(&retry, Some(&queue))?;
        Ok(Self { retry, queue })
    }

    fn validate(retry: &RetryPolicy, queue: Option<&QueuePolicy>) -> Result<(), PolicyError> {
        retry
            .validate()
            .map_err(|error| PolicyError::Invalid(error.to_string()))?;
        if let Some(queue) = queue {
            queue
                .validate()
                .map_err(|error| PolicyError::Invalid(error.to_string()))?;
        }
        Ok(())
    }
}

/// New northward app for insertion
#[derive(Clone, Debug, PartialEq, Validate, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct NewApp {
    pub plugin_id: i32,
    pub name: String,
    pub description: Option<String>,
    pub config: serde_json::Value,
    #[validate(custom(function = "validate_retry_policy"))]
    pub retry_policy: RetryPolicy,
    #[validate(custom(function = "validate_queue_policy"))]
    pub queue_policy: QueuePolicy,
}

impl NewApp {
    /// Validate and encode the selected retry and initial delivery policies in order.
    pub fn encoded_policies(&self) -> Result<(serde_json::Value, serde_json::Value), PolicyError> {
        AppPolicies::validate(&self.retry_policy, Some(&self.queue_policy))?;
        Ok((
            serde_json::to_value(self.retry_policy)?,
            serde_json::to_value(self.queue_policy)?,
        ))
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
    #[validate(custom(function = "validate_retry_policy"))]
    pub retry_policy: RetryPolicy,
    /// Legacy echo of the stored queue policy. Omitting this field keeps it unchanged.
    #[validate(custom(function = "validate_queue_policy"))]
    pub queue_policy: Option<QueuePolicy>,
    /// The exact desired revision seen by the operator before editing.
    #[validate(length(min = 1, max = 19))]
    pub expected_revision: String,
}

impl UpdateApp {
    /// Validate the optional queue echo and encode only the updated retry policy.
    pub fn encoded_retry_policy(&self) -> Result<serde_json::Value, PolicyError> {
        AppPolicies::validate(&self.retry_policy, self.queue_policy.as_ref())?;
        Ok(serde_json::to_value(self.retry_policy)?)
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

/// Reject delivery budgets at the API boundary before persisting app configuration.
fn validate_queue_policy(policy: &QueuePolicy) -> Result<(), ValidationError> {
    policy.validate().map_err(|error| {
        let mut validation = ValidationError::new("invalid_delivery_budget");
        validation.message = Some(error.to_string().into());
        validation
    })
}

fn validate_retry_policy(policy: &RetryPolicy) -> Result<(), ValidationError> {
    policy.validate().map_err(|error| {
        let mut validation = ValidationError::new("invalid_retry_policy");
        validation.message = Some(error.to_string().into());
        validation
    })
}
