use super::common::{PageParams, SortParams, TimeRangeParams};
use crate::{
    entities::channel::ActiveModel,
    enums::common::{CollectionType, ReportType, Status},
};
use ng_gateway_sdk::{southward::model::ConnectionPolicy, supervision::state::ConnectionState};
use sea_orm::{ActiveValue::Set, DbErr, DeriveIntoActiveModel};
use serde::{Deserialize, Serialize};
use serde_aux::prelude::*;
use serde_json::Value as Json;
use validator::{Validate, ValidationError};

#[derive(Debug, Clone, Deserialize, Validate)]
#[serde(rename_all = "camelCase")]
pub struct ChannelPageParams {
    pub name: Option<String>,
    #[serde(default, deserialize_with = "deserialize_option_number_from_string")]
    pub status: Option<i32>,
    #[serde(flatten)]
    #[validate(nested)]
    pub page: PageParams,
    #[serde(flatten)]
    #[validate(nested)]
    pub time_range: TimeRangeParams,
    /// Optional sort parameters
    #[serde(flatten)]
    #[validate(nested)]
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
    pub configuration: Option<crate::domain::configuration::ConfigurationView>,
    /// Provenance only for the displayed desired revision; ordinary edits do not inherit it.
    #[serde(skip_deserializing)]
    pub engineering_publication:
        Option<crate::domain::engineering_publication::EngineeringPublicationRecord>,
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
    pub name: String,
    pub driver_id: i32,
    pub collection_type: CollectionType,
    pub period: Option<u32>,
    pub report_type: ReportType,
    #[validate(custom(function = "validate_connection_policy"))]
    pub connection_policy: ConnectionPolicy,
    pub driver_config: Json,
}

impl TryFrom<NewChannel> for ActiveModel {
    type Error = DbErr;

    fn try_from(value: NewChannel) -> Result<Self, Self::Error> {
        value
            .connection_policy
            .validate()
            .map_err(|error| DbErr::Type(error.to_string()))?;
        Ok(Self {
            name: Set(value.name),
            driver_id: Set(value.driver_id),
            collection_type: Set(value.collection_type),
            period: Set(value.period),
            report_type: Set(value.report_type),
            connection_policy: Set(serde_json::to_value(value.connection_policy)
                .map_err(|error| DbErr::Json(error.to_string()))?),
            driver_config: Set(value.driver_config),
            ..Self::default()
        })
    }
}

#[derive(Clone, Debug, PartialEq, Deserialize, Validate, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct UpdateChannel {
    pub id: i32,
    pub name: String,
    pub driver_id: i32,
    pub collection_type: CollectionType,
    /// Complete PUT replacement: null clears the polling period; omission is invalid.
    #[serde(deserialize_with = "Option::deserialize")]
    pub period: Option<u32>,
    pub report_type: ReportType,
    #[validate(custom(function = "validate_connection_policy"))]
    pub connection_policy: ConnectionPolicy,
    pub driver_config: Json,
}

impl TryFrom<UpdateChannel> for ActiveModel {
    type Error = DbErr;

    fn try_from(value: UpdateChannel) -> Result<Self, Self::Error> {
        value
            .connection_policy
            .validate()
            .map_err(|error| DbErr::Type(error.to_string()))?;
        Ok(Self {
            id: Set(value.id),
            name: Set(value.name),
            driver_id: Set(value.driver_id),
            collection_type: Set(value.collection_type),
            period: Set(value.period),
            report_type: Set(value.report_type),
            connection_policy: Set(serde_json::to_value(value.connection_policy)
                .map_err(|error| DbErr::Json(error.to_string()))?),
            driver_config: Set(value.driver_config),
            ..Self::default()
        })
    }
}

#[derive(Clone, Debug, PartialEq, DeriveIntoActiveModel, Validate, Deserialize, Serialize)]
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
mod tests {
    use super::{ActiveModel, UpdateChannel};
    use ng_gateway_sdk::southward::model::ConnectionPolicy;
    use sea_orm::ActiveValue;
    use serde_json::json;
    use std::error::Error;

    #[test]
    fn complete_channel_update_preserves_nullable_period_as_a_database_clear(
    ) -> Result<(), Box<dyn Error>> {
        for (collection_type, period) in [(1, Some(500)), (0, None)] {
            let wire = json!({
                "id": 1, "name": "acquisition", "driverId": 1,
                "collectionType": collection_type, "period": period, "reportType": 0,
                "connectionPolicy": ConnectionPolicy::default(), "driverConfig": {}
            });
            let update: UpdateChannel = serde_json::from_value(wire)?;
            let model = ActiveModel::try_from(update)?;
            assert_eq!(model.period, ActiveValue::Set(period));
        }
        Ok(())
    }

    #[test]
    fn complete_channel_update_requires_the_explicit_period_field() -> Result<(), Box<dyn Error>> {
        let wire = json!({
            "id": 1, "name": "acquisition", "driverId": 1,
            "collectionType": 0, "reportType": 0,
            "connectionPolicy": ConnectionPolicy::default(), "driverConfig": {}
        });
        let error = serde_json::from_value::<UpdateChannel>(wire)
            .err()
            .ok_or("missing period was accepted as an implicit update")?;
        assert!(error.is_data());
        assert!(error.to_string().contains("missing field `period`"));
        Ok(())
    }
}
