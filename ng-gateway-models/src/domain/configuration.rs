//! Persisted desired and applied channel configuration, independent of link health.

use crate::entities::channel_configuration;
use chrono::{DateTime, Utc};
use ng_gateway_error::NGError;
use sea_orm::{sea_query::StringLen, DbErr, DeriveActiveEnum, EnumIter};
use serde::{de::Error as DeserializeError, Deserialize, Deserializer, Serialize, Serializer};
use std::{fmt, str::FromStr};
use validator::Validate;

/// Explicit activation is bound to the desired revision displayed to the operator.
#[derive(Debug, Deserialize, Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ActivateRequest {
    /// Canonical positive decimal revision; never a JavaScript number.
    pub expected_revision: ConfigurationRevision,
}

/// Canonical positive revision encoded as a decimal string on management boundaries.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ConfigurationRevision(i64);

impl FromStr for ConfigurationRevision {
    type Err = NGError;
    fn from_str(value: &str) -> Result<Self, Self::Err> {
        value
            .parse::<i64>()
            .ok()
            .filter(|revision| *revision > 0 && revision.to_string() == value)
            .map(Self)
            .ok_or_else(|| {
                NGError::ConfigurationError(
                    "revision must be a canonical positive decimal SQLite integer".into(),
                )
            })
    }
}
impl fmt::Display for ConfigurationRevision {
    fn fmt(&self, output: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(output)
    }
}
impl From<ConfigurationRevision> for i64 {
    fn from(revision: ConfigurationRevision) -> Self {
        revision.0
    }
}
impl From<ConfigurationRevision> for u64 {
    fn from(revision: ConfigurationRevision) -> Self {
        revision.0 as u64
    }
}
impl Serialize for ConfigurationRevision {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_str(self)
    }
}
impl<'de> Deserialize<'de> for ConfigurationRevision {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        String::deserialize(deserializer)?
            .parse()
            .map_err(D::Error::custom)
    }
}

/// State of applying the persisted channel configuration to the runtime.
#[derive(Debug, Clone, Copy, PartialEq, Eq, EnumIter, DeriveActiveEnum, Serialize, Deserialize)]
#[sea_orm(rs_type = "String", db_type = "String(StringLen::N(16))")]
#[serde(rename_all = "camelCase")]
pub enum ConfigurationState {
    /// Desired state is committed but has not been applied.
    #[sea_orm(string_value = "pending")]
    Pending,
    /// An activation attempt is in progress for the desired revision.
    #[sea_orm(string_value = "activating")]
    Activating,
    /// The desired enabled configuration was successfully installed.
    #[sea_orm(string_value = "active")]
    Active,
    /// The desired disabled configuration was successfully applied.
    #[sea_orm(string_value = "disabled")]
    Disabled,
    /// Activation failed; `applied_revision` remains historical evidence only.
    #[sea_orm(string_value = "failed")]
    Failed,
}

/// Operator-facing configuration state with lossless decimal revision strings.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ConfigurationView {
    /// Channel owning the configuration.
    pub channel_id: i32,
    /// Desired revision, represented as a string to avoid JavaScript precision loss.
    pub desired_revision: String,
    /// Last successfully applied revision, if any.
    pub applied_revision: Option<String>,
    /// Configuration application state; this is not transport connection state.
    pub state: ConfigurationState,
    /// Bounded failure summary for the current desired revision.
    pub last_error: Option<String>,
    /// Last persisted configuration-state update.
    pub updated_at: DateTime<Utc>,
}

impl TryFrom<&channel_configuration::Model> for ConfigurationView {
    type Error = DbErr;

    fn try_from(model: &channel_configuration::Model) -> Result<Self, Self::Error> {
        model.validate()?;
        Ok(Self {
            channel_id: model.channel_id,
            desired_revision: model.desired_revision_value()?.to_string(),
            applied_revision: model
                .applied_revision_value()?
                .map(|value| value.to_string()),
            state: model.state,
            last_error: model.last_error.clone(),
            updated_at: model.updated_at,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn revisions_remain_exact_beyond_javascript_integer_precision(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let model = channel_configuration::Model {
            channel_id: 1,
            desired_revision: i64::MAX,
            applied_revision: Some(i64::MAX),
            state: ConfigurationState::Active,
            last_error: None,
            updated_at: Utc::now(),
        };
        let json = serde_json::to_value(ConfigurationView::try_from(&model)?)?;
        assert_eq!(json["desiredRevision"], i64::MAX.to_string());
        assert_eq!(json["appliedRevision"], i64::MAX.to_string());
        assert_eq!(json["state"], "active");
        Ok(())
    }
}
