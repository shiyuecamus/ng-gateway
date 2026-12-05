//! Directional roots for control operation history discovery.

use chrono::{DateTime, Utc};
use ng_gateway_models::control::{binding::PhysicalAuthorityId, state::ControlOperationState};
#[cfg(test)]
use schemars::{JsonSchema, Schema, SchemaGenerator};
use serde::{Deserialize, Serialize};
#[cfg(test)]
use std::borrow::Cow;
use uuid::Uuid;
use validator::Validate;

/// Unpadded base64url length of the current history continuation token.
pub const CURSOR_TEXT_LENGTH: usize = 66;

/// Requested history audience. The host resolves and authorizes this selection.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum HistoryAudience {
    /// Operations belonging to the authenticated actor.
    #[default]
    Mine,
    /// Operations across actors, subject to current cross-operator authority.
    All,
}

/// Filters and continuation supplied by an operator browsing retained history.
#[derive(Debug, Deserialize, Validate)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
pub struct ControlHistoryPageRequest {
    /// Requested audience, with the authenticated actor's own history as default.
    pub audience: Option<HistoryAudience>,
    /// Include only unresolved operations when true.
    pub unresolved_only: Option<bool>,
    /// Exact operation state. This is mutually exclusive with unresolved-only filtering.
    #[cfg_attr(test, schemars(with = "Option<StateSchema>"))]
    pub state: Option<ControlOperationState>,
    /// Exact southward channel identifier.
    pub channel_id: Option<i32>,
    /// Exact southward device identifier.
    pub device_id: Option<i32>,
    /// Exact physical authority identifier.
    #[cfg_attr(test, schemars(with = "Option<String>"))]
    pub authority_id: Option<PhysicalAuthorityId>,
    /// Inclusive lower bound on operation creation time.
    #[cfg_attr(test, schemars(with = "Option<String>"))]
    pub from: Option<DateTime<Utc>>,
    /// Exclusive upper bound on operation creation time.
    #[cfg_attr(test, schemars(with = "Option<String>"))]
    pub until: Option<DateTime<Utc>>,
    /// Opaque continuation issued for the same effective filter and authority.
    #[cfg_attr(test, schemars(with = "Option<CursorSchema>"))]
    pub cursor: Option<String>,
    /// Maximum number of matching operations requested in this page.
    pub limit: Option<u32>,
}

/// Retained operation metadata suitable for bounded history discovery.
#[derive(Debug, Serialize)]
#[cfg_attr(test, derive(schemars::JsonSchema), schemars(deny_unknown_fields))]
pub struct ControlHistoryRecord {
    /// Permanent insertion sequence, encoded as unsigned decimal text.
    #[serde(serialize_with = "super::query::serialize_count")]
    #[cfg_attr(test, schemars(schema_with = "super::schema::count_schema"))]
    pub record_sequence: u64,
    /// Durable operation identifier used by the independent details route.
    #[cfg_attr(test, schemars(with = "String"))]
    pub operation_id: Uuid,
    /// Actor recorded when the operation was registered.
    pub principal: String,
    /// Original operation scope.
    pub scope: String,
    /// Source channel identifier.
    pub channel_id: i32,
    /// Source device identifier.
    pub device_id: i32,
    /// Physical authority established when the operation was registered.
    #[cfg_attr(test, schemars(with = "String"))]
    pub authority_id: PhysicalAuthorityId,
    /// Currently retained operation state.
    #[cfg_attr(test, schemars(with = "StateSchema"))]
    pub state: ControlOperationState,
    /// Registration UTC time.
    #[cfg_attr(test, schemars(with = "String"))]
    pub created_at: DateTime<Utc>,
    /// UTC time of the most recent durable change.
    #[cfg_attr(test, schemars(with = "String"))]
    pub updated_at: DateTime<Utc>,
}

/// One newest-first slice of the authorized operation history.
#[derive(Debug, Serialize)]
#[cfg_attr(test, derive(schemars::JsonSchema), schemars(deny_unknown_fields))]
pub struct ControlHistoryPageView {
    /// Matching operations in descending sequence order.
    pub items: Vec<ControlHistoryRecord>,
    /// Opaque continuation when another matching row exists within this window.
    #[cfg_attr(test, schemars(with = "Option<CursorSchema>"))]
    pub next_cursor: Option<String>,
}

#[cfg(test)]
pub(super) struct StateSchema;

#[cfg(test)]
impl JsonSchema for StateSchema {
    fn schema_name() -> Cow<'static, str> {
        "ControlHistoryState".into()
    }

    fn json_schema(_: &mut SchemaGenerator) -> Schema {
        let states: Vec<_> = ControlOperationState::ALL
            .iter()
            .map(|state| state.as_str())
            .collect();
        schemars::json_schema!({"type":"string", "enum": states})
    }
}

#[cfg(test)]
struct CursorSchema;

#[cfg(test)]
impl JsonSchema for CursorSchema {
    fn schema_name() -> Cow<'static, str> {
        "ControlHistoryCursorText".into()
    }

    fn json_schema(_: &mut SchemaGenerator) -> Schema {
        schemars::json_schema!({
            "type":"string", "pattern":"^[A-Za-z0-9_-]+$",
            "minLength": CURSOR_TEXT_LENGTH, "maxLength": CURSOR_TEXT_LENGTH,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::{
        ControlHistoryPageRequest, ControlHistoryPageView, ControlHistoryRecord,
        ControlOperationState, DateTime, HistoryAudience, CURSOR_TEXT_LENGTH,
    };
    use crate::management::schema;
    use std::{env, error::Error, path::Path};

    #[test]
    fn control_history_page_schema_and_wire_match() -> Result<(), Box<dyn Error>> {
        let request: ControlHistoryPageRequest = serde_json::from_str(
            r#"{"audience":"all","device_id":42,"state":"serviceAccepted","limit":2}"#,
        )?;
        assert_eq!(request.audience, Some(HistoryAudience::All));
        assert_eq!(request.device_id, Some(42));
        assert_eq!(request.state, Some(ControlOperationState::ServiceAccepted));
        for invalid in [
            r#"{"beforeSequence":"42"}"#,
            r#"{"principal":"user:1"}"#,
            r#"{"authority_id":"00000000-0000-0000-0000-000000000000"}"#,
        ] {
            assert!(serde_json::from_str::<ControlHistoryPageRequest>(invalid).is_err());
        }
        let response = serde_json::to_value(ControlHistoryPageView {
            items: vec![ControlHistoryRecord {
                record_sequence: 9_007_199_254_740_993,
                operation_id: "e9e40fa1-27c2-4161-ae14-34038ccd899e".parse()?,
                principal: "user:7".into(),
                scope: "point:write".into(),
                channel_id: 12,
                device_id: 42,
                authority_id: "0adf2a7e-f209-4c87-91ef-36362fc65a53".parse()?,
                state: ControlOperationState::ServiceAccepted,
                created_at: DateTime::UNIX_EPOCH,
                updated_at: DateTime::UNIX_EPOCH,
            }],
            next_cursor: Some("a".repeat(CURSOR_TEXT_LENGTH)),
        })?;
        assert_eq!(response["items"][0]["record_sequence"], "9007199254740993");
        assert_eq!(response["items"][0]["state"], "serviceAccepted");
        let (input, output) = schema::roots::<ControlHistoryPageRequest, ControlHistoryPageView>()?;
        assert_eq!(input["additionalProperties"], false);
        assert_eq!(output["additionalProperties"], false);
        if let Some(directory) = env::var_os("NG_GATEWAY_CONTROL_HISTORY_PAGE_SCHEMA_OUTPUT") {
            schema::write(Path::new(&directory), &input, &output, &response)?;
        }
        Ok(())
    }
}
