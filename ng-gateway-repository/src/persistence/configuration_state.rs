//! SQLite names shared by the desired and applied configuration rows.

use ng_gateway_domain::domain::configuration::ConfigurationState as DomainState;
use sea_orm::{sea_query::StringLen, DeriveActiveEnum, EnumIter};
use serde::{Deserialize, Serialize};

/// Keep the original name used in native diagnostics for invalid stored states.
#[derive(Debug, Clone, Copy, PartialEq, Eq, EnumIter, DeriveActiveEnum, Serialize, Deserialize)]
#[sea_orm(rs_type = "String", db_type = "String(StringLen::N(16))")]
#[serde(rename_all = "camelCase")]
pub enum ConfigurationState {
    #[sea_orm(string_value = "pending")]
    Pending,
    #[sea_orm(string_value = "activating")]
    Activating,
    #[sea_orm(string_value = "confirming")]
    Confirming,
    #[sea_orm(string_value = "blocked")]
    Blocked,
    #[sea_orm(string_value = "active")]
    Active,
    #[sea_orm(string_value = "disabled")]
    Disabled,
    #[sea_orm(string_value = "failed")]
    Failed,
}

impl From<ConfigurationState> for DomainState {
    fn from(value: ConfigurationState) -> Self {
        match value {
            ConfigurationState::Pending => Self::Pending,
            ConfigurationState::Activating => Self::Activating,
            ConfigurationState::Confirming => Self::Confirming,
            ConfigurationState::Blocked => Self::Blocked,
            ConfigurationState::Active => Self::Active,
            ConfigurationState::Disabled => Self::Disabled,
            ConfigurationState::Failed => Self::Failed,
        }
    }
}
