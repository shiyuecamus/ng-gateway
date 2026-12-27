//! Channel page request and response roots.

use super::{
    connection::{ConfigurationStateView, ConnectionStateView, DecimalU64, RetryPolicyView},
    query::{self, PageQueryError, SortDirection},
};
use chrono::{DateTime, Utc};
use ng_gateway_models::{change::Patch, query::PageWindow};
#[cfg(test)]
use schemars::{JsonSchema, Schema, SchemaGenerator};
use serde::{Deserialize, Serialize, Serializer};
use serde_aux::prelude::deserialize_option_number_from_string;
use serde_json::Value;
#[cfg(test)]
use std::borrow::Cow;
use std::fmt::{Display, Formatter, Result as FmtResult};
use validator::Validate;

/// Channel filters and sort keys accepted by the numbered route.
#[derive(Debug, Deserialize, Validate)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
pub struct ChannelPageRequest {
    /// Channel name substring filter.
    pub name: Option<String>,
    /// Exact persisted status filter.
    #[serde(default, deserialize_with = "deserialize_option_number_from_string")]
    #[cfg_attr(test, schemars(schema_with = "super::schema::numeric_filter_schema"))]
    pub status: Option<i32>,
    /// One-based page number expressed in the query string.
    pub page: Option<String>,
    /// Maximum rows per page expressed in the query string.
    pub page_size: Option<String>,
    /// Requested sort key, interpreted against the channel whitelist.
    pub sort_by: Option<String>,
    /// Direction when the requested sort key is recognized.
    pub sort_order: Option<SortDirection>,
}

impl ChannelPageRequest {
    /// Apply numbered page defaults and validate explicit decimal values.
    pub fn window(&self) -> Result<PageWindow, PageQueryError> {
        query::window(self.page.as_deref(), self.page_size.as_deref())
    }
}

/// Channel configuration apply state and lossless revision identifiers.
#[derive(Debug, Serialize)]
#[cfg_attr(test, derive(schemars::JsonSchema), schemars(deny_unknown_fields))]
pub struct ChannelConfigurationView<Text = String> {
    /// Owning channel identifier.
    pub channel_id: i32,
    /// Desired revision as lossless decimal text.
    pub desired_revision: Text,
    /// Most recently applied revision, when present.
    pub applied_revision: Option<Text>,
    /// Application state for the desired revision.
    pub state: ConfigurationStateView,
    /// Failure summary for the desired revision, when present.
    pub last_error: Option<Text>,
    /// UTC time of the last configuration state update.
    #[cfg_attr(test, schemars(with = "String"))]
    pub updated_at: DateTime<Utc>,
}

/// SHA-256 content identity, serialized as lowercase hexadecimal.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Sha256Digest(pub [u8; 32]);

impl Display for Sha256Digest {
    fn fmt(&self, output: &mut Formatter<'_>) -> FmtResult {
        for byte in self.0 {
            write!(output, "{byte:02x}")?;
        }
        Ok(())
    }
}

impl Serialize for Sha256Digest {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_str(self)
    }
}

#[cfg(test)]
impl JsonSchema for Sha256Digest {
    fn schema_name() -> Cow<'static, str> {
        "Sha256Digest".into()
    }

    fn json_schema(_: &mut SchemaGenerator) -> Schema {
        schemars::json_schema!({"type": "string", "pattern": "^[0-9a-f]{64}$"})
    }
}

/// Engineering publication belonging to the displayed desired revision.
#[derive(Debug, Serialize)]
#[cfg_attr(test, derive(schemars::JsonSchema), schemars(deny_unknown_fields))]
pub struct ChannelPublicationView<Text = String> {
    /// Owning channel identifier.
    pub channel_id: i32,
    /// Desired revision as lossless decimal text.
    pub desired_revision: Text,
    /// Revision the publication replaced, when present.
    pub base_revision: Option<Text>,
    /// Identity of the original source bytes.
    pub source_digest: Sha256Digest,
    /// Identity of the reviewed preview bytes.
    pub preview_digest: Sha256Digest,
    /// Actor that committed the publication.
    pub published_by: Text,
    /// UTC time when publication committed.
    #[cfg_attr(test, schemars(with = "String"))]
    pub created_at: DateTime<Utc>,
}

/// Connection timeouts and retry parameters applied to a channel.
#[derive(Debug, Serialize)]
#[cfg_attr(test, derive(schemars::JsonSchema), schemars(deny_unknown_fields))]
pub struct ChannelConnectionPolicyView {
    /// Connection establishment timeout in milliseconds.
    pub connect_timeout_ms: DecimalU64,
    /// Connection read timeout in milliseconds.
    pub read_timeout_ms: DecimalU64,
    /// Connection write timeout in milliseconds.
    pub write_timeout_ms: DecimalU64,
    /// Configured reconnect retry policy.
    pub backoff: RetryPolicyView,
}

/// Complete channel observation and activation permissions for one row.
#[derive(Debug, Serialize)]
#[cfg_attr(test, derive(schemars::JsonSchema), schemars(deny_unknown_fields))]
pub struct ChannelDetailView {
    /// Activation permission projected by the authenticated host.
    pub can_activate: bool,
    /// Desired and applied configuration state when available.
    pub configuration: Option<ChannelConfigurationView>,
    /// Publication associated with the desired revision.
    pub engineering_publication: Option<ChannelPublicationView>,
    /// Channel identifier.
    pub id: i32,
    /// Display name.
    pub name: String,
    /// Configured driver identifier.
    pub driver_id: i32,
    /// Configured driver type with its version suffix.
    pub driver_type: String,
    /// Original numeric collection mode.
    #[cfg_attr(test, schemars(extend("enum" = [0, 1])))]
    pub collection_type: i16,
    /// Collection period in milliseconds when configured.
    pub period: Option<u32>,
    /// Original numeric reporting mode.
    #[cfg_attr(test, schemars(extend("enum" = [0, 1])))]
    pub report_type: i16,
    /// Original numeric status.
    #[cfg_attr(test, schemars(extend("enum" = [0, 1])))]
    pub status: i16,
    /// Decoded persisted connection policy.
    pub connection_policy: ChannelConnectionPolicyView,
    /// Original driver-defined JSON configuration.
    #[cfg_attr(test, schemars(with = "super::schema::JsonValue"))]
    pub driver_config: Value,
    /// Observed runtime connection state when available.
    pub connection_state: Option<ConnectionStateView>,
    /// Installed runtime driver type when available.
    pub runtime_driver_type: Option<String>,
}

/// Channel page data and checked numbered-window metadata.
#[derive(Debug, Serialize)]
#[cfg_attr(test, derive(schemars::JsonSchema), schemars(deny_unknown_fields))]
pub struct ChannelPageView {
    /// Complete records in the selected window.
    pub records: Vec<ChannelDetailView>,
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

/// Explicit nullable period used by a complete channel replacement.
#[derive(Debug, Clone, Copy, Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
#[serde(transparent)]
pub struct ChannelPeriod(pub Option<u32>);

/// Reconnect settings supplied when replacing the channel configuration.
#[derive(Debug, Clone, Copy, Default, Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
pub struct ChannelRetryPolicyRequest {
    /// Maximum retry count. Null allows retries without an attempt limit.
    #[serde(default)]
    pub max_attempts: Option<u32>,
    /// Initial elapsed time before the next try, as decimal milliseconds.
    #[serde(default)]
    #[cfg_attr(test, schemars(with = "DecimalU64"))]
    pub initial_interval_ms: Patch<DecimalU64>,
    /// Upper delay between tries, as decimal milliseconds.
    #[serde(default)]
    #[cfg_attr(test, schemars(with = "DecimalU64"))]
    pub max_interval_ms: Patch<DecimalU64>,
    /// Fractional randomization factor.
    #[serde(default)]
    #[cfg_attr(test, schemars(with = "f64"))]
    pub randomization_factor: Patch<f64>,
    /// Exponential backoff multiplier.
    #[serde(default)]
    #[cfg_attr(test, schemars(with = "f64"))]
    pub multiplier: Patch<f64>,
    /// Optional retry time limit, as decimal milliseconds.
    #[serde(default)]
    pub max_elapsed_time_ms: Option<DecimalU64>,
}

/// Connection policy supplied by an operator. Omitted fields use SDK defaults.
#[derive(Debug, Clone, Copy, Default, Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
pub struct ChannelConnectionPolicyRequest {
    /// Connection establishment timeout, as decimal milliseconds.
    #[serde(default)]
    #[cfg_attr(test, schemars(with = "DecimalU64"))]
    pub connect_timeout_ms: Patch<DecimalU64>,
    /// Read timeout, as decimal milliseconds.
    #[serde(default)]
    #[cfg_attr(test, schemars(with = "DecimalU64"))]
    pub read_timeout_ms: Patch<DecimalU64>,
    /// Write timeout, as decimal milliseconds.
    #[serde(default)]
    #[cfg_attr(test, schemars(with = "DecimalU64"))]
    pub write_timeout_ms: Patch<DecimalU64>,
    /// Optional reconnect settings.
    #[serde(default)]
    pub backoff: ChannelRetryPolicyRequest,
}

/// Path to a single channel.
#[derive(Deserialize, Validate)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
pub struct ChannelDetailRequest {
    /// Channel identifier.
    pub id: i32,
}

/// Sorting for the full channel selection.
#[derive(Deserialize, Validate)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
pub struct ChannelListRequest {
    /// Field used to order channel rows.
    pub sort_by: Option<String>,
    /// Ordering direction.
    pub sort_order: Option<SortDirection>,
}

/// Channels in selected order, including their configuration and runtime state.
#[derive(Debug, Serialize)]
#[cfg_attr(
    test,
    derive(schemars::JsonSchema),
    schemars(rename = "ChannelListView")
)]
#[serde(transparent)]
pub struct ChannelListView(pub Vec<ChannelDetailView>);

/// Initial channel configuration. Enabling a channel also requires activation authority.
#[derive(Debug, Deserialize, Validate)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
pub struct ChannelCreateRequest {
    /// Channel name.
    pub name: String,
    /// Selected installed driver.
    pub driver_id: i32,
    /// Numeric active collection or passive reporting mode.
    #[validate(range(min = 0, max = 1))]
    pub collection_type: i16,
    /// Polling period in milliseconds.
    pub period: Option<u32>,
    /// Numeric report-on-change or report-always mode.
    #[validate(range(min = 0, max = 1))]
    pub report_type: i16,
    /// Connection timeouts and reconnect policy.
    pub connection_policy: ChannelConnectionPolicyRequest,
    /// Configuration interpreted by the selected driver.
    #[cfg_attr(test, schemars(with = "super::schema::JsonValue"))]
    pub driver_config: Value,
    /// Initial state. Zero enables collection and one disables it. Omission enables it.
    #[serde(default)]
    #[validate(range(min = 0, max = 1))]
    pub status: i16,
}

/// Replace the configured channel and connection policy at the existing update route.
#[derive(Debug, Deserialize, Validate)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
pub struct ChannelUpdateRequest {
    /// Existing channel identifier.
    pub id: i32,
    /// Channel name.
    pub name: String,
    /// Selected installed driver.
    pub driver_id: i32,
    /// Numeric active collection or passive reporting mode.
    #[validate(range(min = 0, max = 1))]
    pub collection_type: i16,
    /// Polling period. Null clears it when using passive reporting.
    #[serde(deserialize_with = "ChannelPeriod::deserialize")]
    pub period: ChannelPeriod,
    /// Numeric report-on-change or report-always mode.
    #[validate(range(min = 0, max = 1))]
    pub report_type: i16,
    /// Complete connection policy including its retry defaults.
    pub connection_policy: ChannelConnectionPolicyRequest,
    /// Explicit replacement fields for the selected driver.
    #[cfg_attr(test, schemars(with = "super::schema::JsonValue"))]
    pub driver_config: Value,
    /// Unchanged top-level fields of the exact original driver configuration.
    /// Empty requests a full replacement. A key cannot be supplied and retained.
    pub retained_driver_fields: Vec<String>,
}

#[cfg(test)]
mod tests {
    use super::{
        ChannelConfigurationView, ChannelConnectionPolicyView, ChannelCreateRequest,
        ChannelDetailRequest, ChannelDetailView, ChannelListRequest, ChannelListView,
        ChannelPageRequest, ChannelPageView, ChannelPublicationView, ChannelUpdateRequest,
        Sha256Digest,
    };
    use crate::management::{
        commissioning::{wire::edit_review, EditReviewView},
        connection::{fixtures, ConfigurationStateView, DecimalU64},
        query::SortDirection,
        schema,
    };
    use ::validator::Validate;
    use chrono::DateTime;
    use ng_gateway_models::change::Patch;
    use serde_json::{json, Value};
    use std::{env, error::Error, path::Path};

    fn connection_policy_schema(input: &mut Value) -> Result<(), Box<dyn Error>> {
        schema::allow_positional(
            &mut input["$defs"]["ChannelConnectionPolicyRequest"],
            &[
                "connect_timeout_ms",
                "read_timeout_ms",
                "write_timeout_ms",
                "backoff",
            ],
            0,
        )?;
        schema::allow_positional(
            &mut input["$defs"]["ChannelRetryPolicyRequest"],
            &[
                "max_attempts",
                "initial_interval_ms",
                "max_interval_ms",
                "randomization_factor",
                "multiplier",
                "max_elapsed_time_ms",
            ],
            0,
        )?;
        Ok(())
    }
    fn sample_channel() -> ChannelDetailView {
        ChannelDetailView {
            can_activate: true,
            configuration: Some(ChannelConfigurationView {
                channel_id: 1,
                desired_revision: "9007199254740993".into(),
                applied_revision: None,
                state: ConfigurationStateView::Failed,
                last_error: Some("link interrupted".into()),
                updated_at: DateTime::UNIX_EPOCH,
            }),
            engineering_publication: Some(ChannelPublicationView {
                channel_id: 1,
                desired_revision: "9007199254740993".into(),
                base_revision: Some("9007199254740992".into()),
                source_digest: Sha256Digest([171; 32]),
                preview_digest: Sha256Digest([1; 32]),
                published_by: "operator".into(),
                created_at: DateTime::UNIX_EPOCH,
            }),
            id: 1,
            name: "Boiler".into(),
            driver_id: 2,
            driver_type: "modbus:0.0.1".into(),
            collection_type: 1,
            period: Some(5_000),
            report_type: 0,
            status: 1,
            connection_policy: ChannelConnectionPolicyView {
                connect_timeout_ms: DecimalU64(9_007_199_254_740_993),
                read_timeout_ms: DecimalU64(10_000),
                write_timeout_ms: DecimalU64(10_000),
                backoff: fixtures::retry(),
            },
            driver_config: json!({"target":[null, {"host":"boiler.local"}]}),
            connection_state: Some(fixtures::state()),
            runtime_driver_type: Some("modbus".into()),
        }
    }
    #[test]
    fn channel_detail_schema_and_wire_match() -> Result<(), Box<dyn Error>> {
        let (input, output) = schema::roots::<ChannelDetailRequest, ChannelDetailView>()?;
        let response = serde_json::to_value(sample_channel())?;
        if let Some(directory) = env::var_os("NG_GATEWAY_CHANNEL_DETAIL_SCHEMA_OUTPUT") {
            schema::write(Path::new(&directory), &input, &output, &response)?;
        }
        Ok(())
    }
    #[test]
    fn channel_list_schema_and_wire_match() -> Result<(), Box<dyn Error>> {
        let (input, output) = schema::roots::<ChannelListRequest, ChannelListView>()?;
        let response = serde_json::to_value(ChannelListView(vec![sample_channel()]))?;
        if let Some(directory) = env::var_os("NG_GATEWAY_CHANNEL_LIST_SCHEMA_OUTPUT") {
            schema::write(Path::new(&directory), &input, &output, &response)?;
        }
        Ok(())
    }
    #[test]
    fn channel_create_schema_and_wire_match() -> Result<(), Box<dyn Error>> {
        let body = serde_json::json!({"name":"Field","driver_id":1,"collection_type":1,"period":1000,"report_type":0,
            "connection_policy":{"connect_timeout_ms":"2500"},"driver_config":{"byteOrder":0}});
        let initial: ChannelCreateRequest = serde_json::from_value(body.clone())?;
        assert_eq!(initial.status, 0);
        for state in [0, 1] {
            let mut body = body.clone();
            body["status"] = serde_json::json!(state);
            let request: ChannelCreateRequest = serde_json::from_value(body)?;
            Validate::validate(&request)?;
            assert_eq!(request.status, state);
        }
        let (mut input, mut output) = schema::roots::<ChannelCreateRequest, EditReviewView>()?;
        output["title"] = json!("ChannelCreateView");
        let fields = [
            "name",
            "driver_id",
            "collection_type",
            "period",
            "report_type",
            "connection_policy",
            "driver_config",
            "status",
        ];
        schema::allow_positional(&mut input, &fields, 7)?;
        connection_policy_schema(&mut input)?;
        if let Some(directory) = env::var_os("NG_GATEWAY_CHANNEL_CREATE_SCHEMA_OUTPUT") {
            schema::write(
                Path::new(&directory),
                &input,
                &output,
                &serde_json::to_value(edit_review())?,
            )?;
        }
        Ok(())
    }

    #[test]
    fn channel_update_schema_and_wire_match() -> Result<(), Box<dyn Error>> {
        let request = json!({"id": 7, "name": "line", "driver_id": 3, "collection_type": 0,
            "period": null, "report_type": 0, "connection_policy": {"read_timeout_ms": "9007199254740993",
                "backoff": {"max_attempts": 0, "max_elapsed_time_ms": "18446744073709551615"}},
            "driver_config": {"connection": {"kind": "tcp"}},"retained_driver_fields":["reportSources"]});
        let typed: ChannelUpdateRequest = serde_json::from_value(request.clone())?;
        assert!(typed.period.0.is_none());
        assert_eq!(typed.retained_driver_fields, ["reportSources"]);
        let mut absent = request.clone();
        absent
            .as_object_mut()
            .ok_or("missing fields")?
            .remove("retained_driver_fields");
        assert!(serde_json::from_value::<ChannelUpdateRequest>(absent).is_err());
        assert_eq!(
            typed.connection_policy.read_timeout_ms,
            Patch::Set(DecimalU64(9_007_199_254_740_993))
        );
        assert_eq!(typed.connection_policy.write_timeout_ms, Patch::Keep);
        assert_eq!(
            typed.connection_policy.backoff.max_elapsed_time_ms,
            Some(DecimalU64(u64::MAX))
        );
        let default: ChannelUpdateRequest =
            serde_json::from_value(json!([7, "line", 3, 1, 20, 0, [], {}, []]))?;
        assert_eq!(default.period.0, Some(20));
        assert_eq!(default.connection_policy.read_timeout_ms, Patch::Keep);
        let mut omitted = request.clone();
        omitted
            .as_object_mut()
            .ok_or("missing request fields")?
            .remove("period");
        assert!(serde_json::from_value::<ChannelUpdateRequest>(omitted).is_err());
        let mut invalid = request.clone();
        invalid["connection_policy"]["read_timeout_ms"] = json!(9_007_199_254_740_993_u64);
        assert!(serde_json::from_value::<ChannelUpdateRequest>(invalid).is_err());
        let mut obsolete = request;
        obsolete["connection_policy"]["readTimeoutMs"] = json!("10");
        assert!(serde_json::from_value::<ChannelUpdateRequest>(obsolete).is_err());
        let (mut input, mut output) = schema::roots::<ChannelUpdateRequest, EditReviewView>()?;
        output["title"] = json!("ChannelUpdateView");
        let fields = [
            "id",
            "name",
            "driver_id",
            "collection_type",
            "period",
            "report_type",
            "connection_policy",
            "driver_config",
            "retained_driver_fields",
        ];
        schema::allow_positional(&mut input, &fields, fields.len())?;
        connection_policy_schema(&mut input)?;
        if let Some(directory) = env::var_os("NG_GATEWAY_CHANNEL_UPDATE_SCHEMA_OUTPUT") {
            let response = serde_json::to_value(edit_review())?;
            assert_eq!(
                response["channels"][0]["expected"],
                json!("9007199254740993")
            );
            schema::write(Path::new(&directory), &input, &output, &response)?;
        }
        Ok(())
    }

    #[test]
    fn channel_page_schema_and_wire_match() -> Result<(), Box<dyn Error>> {
        let request: ChannelPageRequest =
            serde_json::from_str(r#"{"status":"1","sort_by":"name","sort_order":"asc"}"#)?;
        assert_eq!(request.status, Some(1));
        assert_eq!(request.sort_order, Some(SortDirection::Asc));
        assert_eq!(request.window()?.page_size(), 50);
        for invalid in [
            r#"{"sortBy":"name"}"#,
            r#"{"start_time":"2026-11-01T00:00:00Z"}"#,
            r#"{"can_activate":true}"#,
        ] {
            assert!(serde_json::from_str::<ChannelPageRequest>(invalid).is_err());
        }
        let response = serde_json::to_value(ChannelPageView {
            records: vec![sample_channel()],
            total: u64::MAX,
            pages: 1,
            page: 1,
            page_size: 50,
        })?;
        let row = &response["records"][0];
        assert_eq!(
            row["engineering_publication"]["source_digest"],
            "ab".repeat(32)
        );
        assert_eq!(row["configuration"]["desired_revision"], "9007199254740993");
        assert_eq!(row["connection_state"]["attempt"], "18446744073709551615");
        let (input, output) = schema::roots::<ChannelPageRequest, ChannelPageView>()?;
        assert_eq!(input["additionalProperties"], false);
        assert!(input["properties"]["start_time"].is_null());
        assert_eq!(output["$defs"]["DecimalU64"]["type"], "string");
        if let Some(directory) = env::var_os("NG_GATEWAY_CHANNEL_PAGE_SCHEMA_OUTPUT") {
            schema::write(Path::new(&directory), &input, &output, &response)?;
        }
        Ok(())
    }
}
