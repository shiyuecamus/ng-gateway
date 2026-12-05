use super::common::SortParams;
use crate::{
    authentication::ChannelCreationGrant,
    domain::{
        configuration::ConfigurationView, engineering_publication::EngineeringPublicationRecord,
    },
    enums::common::{CollectionType, ReportType, Status},
    error::PolicyError,
};
use ng_gateway_models::query::PageWindow;
use ng_gateway_sdk::{southward::model::ConnectionPolicy, supervision::state::ConnectionState};
use serde::{Deserialize, Serialize};
use serde_json::Value as Json;
use validator::{Validate, ValidationError};

/// Checked numbered channel selection consumed by persistence.
#[derive(Debug, Clone)]
pub struct ChannelPageQuery {
    /// Checked one-based window and SQLite offset.
    pub window: PageWindow,
    /// Channel name substring.
    pub name: Option<String>,
    /// Exact stored status value.
    pub status: Option<i32>,
    /// Whitelisted sort field and direction interpreted by the repository.
    pub sort: SortParams,
}

/// User information
#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ChannelInfo {
    /// Permission projected by the authenticated Web request, never by the client.
    #[serde(skip_deserializing)]
    pub can_activate: bool,
    /// Persisted desired/applied state, distinct from current connection health.
    #[serde(skip_deserializing)]
    pub configuration: Option<ConfigurationView>,
    /// Provenance only for the displayed desired revision; ordinary edits do not inherit it.
    #[serde(skip_deserializing)]
    pub engineering_publication: Option<EngineeringPublicationRecord>,
    pub id: i32,
    pub name: String,
    pub driver_id: i32,
    /// e.g. "modbus:0.0.1" (driver_type:version)
    pub driver_type: String,
    pub collection_type: CollectionType,
    pub period: Option<u32>,
    pub report_type: ReportType,
    pub status: Status,
    pub connection_policy: ConnectionPolicy,
    pub driver_config: Json,
    /// Connection state from runtime manager (optional, not from database)
    #[serde(skip_deserializing, default)]
    pub connection_state: Option<ConnectionState>,
    /// Protocol type of the installed runtime when desired configuration differs.
    #[serde(skip_deserializing, default)]
    pub runtime_driver_type: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Deserialize, Validate, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct NewChannel {
    /// Initial runtime state explicitly applied by the database writer.
    pub status: Status,
    pub name: String,
    pub driver_id: i32,
    pub collection_type: CollectionType,
    pub period: Option<u32>,
    pub report_type: ReportType,
    #[validate(custom(function = "validate_connection_policy"))]
    pub connection_policy: ConnectionPolicy,
    pub driver_config: Json,
}

/// User-requested configuration and server-only permission evidence for one creation.
#[derive(Debug, Serialize)]
pub struct ChannelCreation {
    /// Requested fields used for topology preparation and persistence.
    #[serde(flatten)]
    pub channel: NewChannel,
    /// The writer verifies this grant against the current database before inserting.
    #[serde(skip)]
    pub authority: ChannelCreationGrant,
}

/// Complete change to an existing channel configuration.
#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct UpdateChannel {
    pub id: i32,
    pub name: String,
    pub driver_id: i32,
    pub collection_type: CollectionType,
    /// Complete PUT replacement: null clears the polling period; omission is invalid.
    pub period: Option<u32>,
    pub report_type: ReportType,
    pub connection_policy: ConnectionPolicy,
    pub driver_config: Json,
}

/// Validate and encode the selected connection policy before a channel write.
pub fn encoded_connection_policy(policy: &ConnectionPolicy) -> Result<Json, PolicyError> {
    policy
        .validate()
        .map_err(|error| PolicyError::Invalid(error.to_string()))?;
    Ok(serde_json::to_value(policy)?)
}

#[derive(Clone, Debug, PartialEq, Validate, Deserialize, Serialize)]
pub struct ChangeChannelStatus {
    pub id: i32,
    pub status: Status,
}

fn validate_connection_policy(policy: &ConnectionPolicy) -> Result<(), ValidationError> {
    policy.validate().map_err(|error| {
        let mut validation = ValidationError::new("invalid_connection_policy");
        validation.message = Some(error.to_string().into());
        validation
    })
}
