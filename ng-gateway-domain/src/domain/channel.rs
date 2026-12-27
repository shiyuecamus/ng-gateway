use super::common::SortParams;
use crate::{
    domain::{
        configuration::ConfigurationView, engineering_publication::EngineeringPublicationRecord,
    },
    enums::common::{CollectionType, ReportType, Status},
    error::{NGError, NGResult, PolicyError},
};
use ng_gateway_models::query::PageWindow;
use ng_gateway_sdk::{southward::model::ConnectionPolicy, supervision::state::ConnectionState};
use serde::{Deserialize, Serialize};
use serde_json::Value as Json;
use std::collections::BTreeSet;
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

/// Complete change to an existing channel configuration.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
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
    /// Explicit replacement fields. A value of zero, false or null is still a value.
    pub driver_config: Json,
    /// Untouched top-level fields of the same driver at the editor's exact revision.
    pub retained_driver_fields: Vec<String>,
}

impl UpdateChannel {
    /// Produce the complete configuration on the protected snapshot. A field can
    /// have only one origin. Keys absent from both parts are deliberately removed.
    pub fn project_driver(&self, prior_driver: i32, original: &mut Json) -> NGResult<()> {
        if self.retained_driver_fields.is_empty() {
            original.clone_from(&self.driver_config);
            return Ok(());
        }
        let conflict = || {
            NGError::ConfigurationConflict(
                "retained driver fields do not match the original channel".into(),
            )
        };
        if self.driver_id != prior_driver {
            return Err(conflict());
        }
        let prior = original.as_object_mut().ok_or_else(conflict)?;
        let supplied = self.driver_config.as_object().ok_or_else(conflict)?;
        let mut names = BTreeSet::new();
        for name in &self.retained_driver_fields {
            if name.is_empty()
                || name.len() > 256
                || name.chars().any(char::is_control)
                || supplied.contains_key(name)
                || !prior.contains_key(name)
                || !names.insert(name.as_str())
            {
                return Err(conflict());
            }
        }
        prior.retain(|name, _| names.contains(name.as_str()));
        prior.extend(supplied.clone());
        Ok(())
    }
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

#[cfg(test)]
mod field_tests {
    use super::{CollectionType, ConnectionPolicy, ReportType, UpdateChannel};
    use crate::error::{NGError, NGResult};
    use serde_json::json;

    #[test]
    fn retained_driver_fields_have_one_original_owner_and_unambiguous_removal() -> NGResult<()> {
        let old = json!({"rows":[{"point":1},{"point":2}],"a":7,"b":true,"c":"old","obsolete":3});
        let mut next = UpdateChannel {
            id: 4,
            name: "Pump".into(),
            driver_id: 1,
            collection_type: CollectionType::Report,
            period: None,
            report_type: ReportType::Change,
            connection_policy: ConnectionPolicy::default(),
            driver_config: json!({"a":0,"b":false,"c":null}),
            retained_driver_fields: vec!["rows".into()],
        };
        let mut actual = old.clone();
        next.project_driver(1, &mut actual)?;
        assert_eq!(
            actual,
            json!({"rows":[{"point":1},{"point":2}],"a":0,"b":false,"c":null})
        );
        for (id, keys) in [
            (1, vec!["rows", "rows"]),
            (1, vec!["a"]),
            (1, vec!["missing"]),
            (2, vec!["rows"]),
        ] {
            next.retained_driver_fields = keys.into_iter().map(String::from).collect();
            let mut unchanged = old.clone();
            assert!(matches!(
                next.project_driver(id, &mut unchanged),
                Err(NGError::ConfigurationConflict(_))
            ));
            assert_eq!(unchanged, old);
        }
        next.retained_driver_fields.clear();
        next.project_driver(2, &mut actual)?;
        assert_eq!(actual, next.driver_config);
        Ok(())
    }
}
