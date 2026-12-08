//! Northward application management request and response roots.

use super::{
    connection::{ConfigurationStateView, ConnectionStateView, DecimalU64, RetryPolicyView},
    query::{self, PageQueryError},
};
use chrono::{DateTime, Utc};
use ng_gateway_models::query::PageWindow;
use serde::{Deserialize, Serialize};
use serde_aux::prelude::deserialize_option_number_from_string;
use serde_json::Value;
use serde_with::{serde_as, DisplayFromStr};
use validator::Validate;

/// Application filters accepted by the numbered route.
#[serde_as]
#[derive(Debug, Deserialize, Validate)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
pub struct AppPageRequest {
    /// Application name substring filter.
    pub name: Option<String>,
    /// Exact owning plugin identifier.
    #[serde(default, deserialize_with = "deserialize_option_number_from_string")]
    #[cfg_attr(test, schemars(schema_with = "super::schema::numeric_filter_schema"))]
    pub plugin_id: Option<i32>,
    /// Exact persisted status filter.
    #[serde(default, deserialize_with = "deserialize_option_number_from_string")]
    #[cfg_attr(test, schemars(schema_with = "super::schema::numeric_filter_schema"))]
    pub status: Option<i32>,
    /// One-based page number expressed in the query string.
    pub page: Option<String>,
    /// Maximum rows per page expressed in the query string.
    pub page_size: Option<String>,
    /// Inclusive lower bound for application creation time.
    #[serde_as(as = "Option<DisplayFromStr>")]
    #[cfg_attr(test, schemars(with = "Option<String>"))]
    pub start_time: Option<DateTime<Utc>>,
    /// Inclusive upper bound for application creation time.
    #[serde_as(as = "Option<DisplayFromStr>")]
    #[cfg_attr(test, schemars(with = "Option<String>"))]
    pub end_time: Option<DateTime<Utc>>,
}

impl AppPageRequest {
    /// Apply numbered page defaults and validate explicit decimal values.
    pub fn window(&self) -> Result<PageWindow, PageQueryError> {
        query::window(self.page.as_deref(), self.page_size.as_deref())
    }
}

/// Delete an application at the revision the operator inspected.
#[derive(Debug, Deserialize, Validate)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
pub struct AppDeleteRequest {
    /// Exact desired revision carried as decimal text by the query.
    #[validate(length(min = 1, max = 19))]
    #[cfg_attr(test, schemars(length(min = 1, max = 19)))]
    pub expected_revision: String,
}

/// Acknowledgment after the application and its dependent records are deleted.
#[derive(Debug, Serialize)]
#[serde(transparent)]
#[cfg_attr(test, derive(schemars::JsonSchema), schemars(rename = "AppDeleteView"))]
pub struct AppDeleteView(pub bool);

/// Persisted northward delivery limits after native validation and inheritance.
#[derive(Debug, Serialize)]
#[cfg_attr(test, derive(schemars::JsonSchema), schemars(deny_unknown_fields))]
pub struct AppQueuePolicyView {
    /// Ordinary queue item capacity.
    pub capacity: u32,
    /// Original numeric discard or block behavior.
    #[cfg_attr(test, schemars(range(min = 0, max = 1)))]
    pub drop_policy: i16,
    /// Maximum queue block duration in milliseconds.
    pub block_duration: DecimalU64,
    /// Whether queues may buffer while disconnected.
    pub buffer_enabled: bool,
    /// Maximum disconnected buffer items.
    pub buffer_capacity: u32,
    /// Disconnected buffer expiration time in milliseconds.
    pub buffer_expire_ms: DecimalU64,
    /// Maximum retained point identities.
    pub latest_capacity: u32,
    /// Byte limit for retained latest point state.
    pub latest_max_bytes: DecimalU64,
    /// Maximum ordinary deliveries awaiting confirmation.
    pub delivery_max_in_flight: u32,
    /// Encoded byte limit for one ordinary delivery.
    pub delivery_max_payload_bytes: DecimalU64,
    /// Ordinary admission and completion timeout in milliseconds.
    pub delivery_timeout_ms: DecimalU64,
    /// Delay before retrying a delivery in milliseconds.
    pub delivery_retry_ms: DecimalU64,
    /// Maximum retained RPC and write replies.
    pub reply_capacity: u32,
    /// Independent byte limit for replies and their encoding.
    pub reply_max_bytes: DecimalU64,
    /// Maximum concurrent reply deliveries.
    pub reply_max_in_flight: u32,
}

/// Complete persisted application and its observed connection in list, page and detail responses.
#[derive(Debug, Serialize)]
#[cfg_attr(test, derive(schemars::JsonSchema), schemars(deny_unknown_fields))]
pub struct AppPageRecord {
    /// Application identifier.
    pub id: i32,
    /// Configured plugin identifier.
    pub plugin_id: i32,
    /// Exact installed plugin type identifier.
    pub plugin_type: String,
    /// Application display name.
    pub name: String,
    /// Optional application description.
    pub description: Option<String>,
    /// Original plugin-defined JSON configuration.
    #[cfg_attr(test, schemars(with = "super::schema::JsonValue"))]
    pub config: Value,
    /// Decoded persisted retry policy.
    pub retry_policy: RetryPolicyView,
    /// Decoded persisted queue policy.
    pub queue_policy: AppQueuePolicyView,
    /// Original numeric status.
    pub status: i16,
    /// UTC time when the application was created.
    #[cfg_attr(test, schemars(with = "String"))]
    pub created_at: DateTime<Utc>,
    /// UTC time when the application was last updated.
    #[cfg_attr(test, schemars(with = "String"))]
    pub updated_at: DateTime<Utc>,
    /// Desired revision as lossless decimal text.
    pub desired_revision: String,
    /// Last successfully applied revision, when present.
    pub applied_revision: Option<String>,
    /// Application state for the desired revision.
    pub configuration_state: ConfigurationStateView,
    /// Optional failure summary for the desired revision.
    pub activation_error: Option<String>,
    /// UTC time of the last configuration state update.
    #[cfg_attr(test, schemars(with = "String"))]
    pub configuration_updated_at: DateTime<Utc>,
    /// Observed runtime connection state when available.
    pub connection_state: Option<ConnectionStateView>,
}

/// Northward application page data and checked numbered-window metadata.
#[derive(Debug, Serialize)]
#[cfg_attr(test, derive(schemars::JsonSchema), schemars(deny_unknown_fields))]
pub struct AppPageView {
    /// Complete records in the selected window.
    pub records: Vec<AppPageRecord>,
    /// Matching record count as unsigned decimal text.
    #[serde(serialize_with = "query::serialize_count")]
    #[cfg_attr(test, schemars(schema_with = "super::schema::count_schema"))]
    pub total: u64,
    /// Matching page count at the selected size.
    pub pages: u32,
    /// One-based selected page.
    pub page: u32,
    /// Maximum records in the selected window.
    pub page_size: u32,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::management::{connection::fixtures, schema};
    use serde_json::json;
    use std::{env, error::Error, path::Path};

    #[test]
    fn app_page_schema_and_wire_match() -> Result<(), Box<dyn Error>> {
        let request: AppPageRequest = serde_json::from_str(
            r#"{"plugin_id":"12","status":1,"start_time":"2026-11-01T00:00:00.125+03:00"}"#,
        )?;
        assert_eq!(request.plugin_id, Some(12));
        assert_eq!(request.status, Some(1));
        assert_eq!(
            request.start_time,
            Some("2026-10-31T21:00:00.125Z".parse()?)
        );
        assert_eq!(request.window()?.page(), 1);
        for invalid in [
            r#"{"pluginId":12}"#,
            r#"{"start_time":"yesterday"}"#,
            r#"{"queue_policy":{}}"#,
        ] {
            assert!(serde_json::from_str::<AppPageRequest>(invalid).is_err());
        }
        let response = serde_json::to_value(AppPageView {
            records: vec![AppPageRecord {
                id: 1,
                plugin_id: 12,
                plugin_type: "mqtt".into(),
                name: "North".into(),
                description: Some("Telemetry".into()),
                config: json!({"targets":["north",null]}),
                retry_policy: fixtures::retry(),
                queue_policy: AppQueuePolicyView {
                    capacity: 96,
                    drop_policy: 1,
                    block_duration: DecimalU64(300),
                    buffer_enabled: true,
                    buffer_capacity: 24,
                    buffer_expire_ms: DecimalU64(45_000),
                    latest_capacity: 100,
                    latest_max_bytes: DecimalU64(9_007_199_254_740_993),
                    delivery_max_in_flight: 14,
                    delivery_max_payload_bytes: DecimalU64(32_000),
                    delivery_timeout_ms: DecimalU64(500),
                    delivery_retry_ms: DecimalU64(50),
                    reply_capacity: 7,
                    reply_max_bytes: DecimalU64(u64::MAX),
                    reply_max_in_flight: 2,
                },
                status: 1,
                created_at: DateTime::UNIX_EPOCH,
                updated_at: DateTime::UNIX_EPOCH,
                desired_revision: "9007199254740993".into(),
                applied_revision: None,
                configuration_state: ConfigurationStateView::Pending,
                activation_error: None,
                configuration_updated_at: DateTime::UNIX_EPOCH,
                connection_state: Some(fixtures::state()),
            }],
            total: u64::MAX,
            pages: 1,
            page: 1,
            page_size: 50,
        })?;
        let row = &response["records"][0];
        assert_eq!(row["queue_policy"]["latest_max_bytes"], "9007199254740993");
        assert_eq!(
            row["queue_policy"]["reply_max_bytes"],
            "18446744073709551615"
        );
        assert_eq!(
            row["retry_policy"]["max_elapsed_time_ms"],
            "18446744073709551615"
        );
        assert_eq!(row["connection_state"]["backoff"]["nanos"], 999_999_999);
        let (input, output) = schema::roots::<AppPageRequest, AppPageView>()?;
        assert_eq!(input["additionalProperties"], false);
        assert!(input["properties"]["start_time"].is_object());
        assert_eq!(output["$defs"]["DecimalU64"]["type"], "string");
        if let Some(directory) = env::var_os("NG_GATEWAY_APP_PAGE_SCHEMA_OUTPUT") {
            schema::write(Path::new(&directory), &input, &output, &response)?;
        }
        Ok(())
    }

    #[test]
    fn app_delete_schema_and_wire_match() -> Result<(), Box<dyn Error>> {
        let raw = r#"{"expected_revision":"9223372036854775807"}"#;
        let request: AppDeleteRequest = serde_json::from_str(raw)?;
        request.validate()?;
        assert_eq!(request.expected_revision, "9223372036854775807");
        for invalid in [
            r#"{}"#,
            r#"{"expectedRevision":"1"}"#,
            r#"{"expected_revision":1}"#,
            r#"{"expected_revision":null}"#,
            r#"{"expected_revision":"1","id":7}"#,
        ] {
            assert!(serde_json::from_str::<AppDeleteRequest>(invalid).is_err());
        }
        for invalid in ["", "92233720368547758070"] {
            let request = AppDeleteRequest {
                expected_revision: invalid.into(),
            };
            assert!(request.validate().is_err());
        }
        let (input, output) = schema::roots::<AppDeleteRequest, AppDeleteView>()?;
        assert_eq!(input["additionalProperties"], false);
        assert_eq!(input["required"], json!(["expected_revision"]));
        let revision = &input["properties"]["expected_revision"];
        assert_eq!(revision["type"], "string");
        assert_eq!(revision["minLength"], 1);
        assert_eq!(revision["maxLength"], 19);
        let response = serde_json::to_value(AppDeleteView(true))?;
        assert_eq!(response, true);
        if let Some(directory) = env::var_os("NG_GATEWAY_APP_DELETE_SCHEMA_OUTPUT") {
            schema::write(Path::new(&directory), &input, &output, &response)?;
        }
        Ok(())
    }
}
