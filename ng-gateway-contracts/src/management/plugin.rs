//! Plugin page request and response roots.

use super::{
    artifact::{self, OsArch, OsType, SourceType},
    query::{self, PageQueryError},
};
use chrono::{DateTime, Utc};
use ng_gateway_models::query::PageWindow;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use validator::Validate;

/// A decoded plugin page query. Omitted page fields select the shared defaults.
#[derive(Debug, Deserialize, Validate)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
pub struct PluginPageRequest {
    /// Artifact display name substring filter.
    pub name: Option<String>,
    /// Artifact type substring filter.
    pub plugin_type: Option<String>,
    /// Exact artifact source filter.
    pub source: Option<SourceType>,
    /// Exact artifact version filter.
    pub version: Option<String>,
    /// Exact SDK version filter.
    pub sdk_version: Option<String>,
    /// Exact artifact operating system filter.
    pub os_type: Option<OsType>,
    /// Exact artifact CPU architecture filter.
    pub os_arch: Option<OsArch>,
    /// One-based page number expressed in the query string.
    pub page: Option<String>,
    /// Maximum number of rows expressed in the query string.
    pub page_size: Option<String>,
}

impl PluginPageRequest {
    /// Parse the explicit paging fields and validate them with the shared window.
    pub fn window(&self) -> Result<PageWindow, PageQueryError> {
        query::window(self.page.as_deref(), self.page_size.as_deref())
    }
}

/// One complete plugin artifact in the management list.
#[derive(Debug, Serialize)]
#[cfg_attr(test, derive(schemars::JsonSchema), schemars(deny_unknown_fields))]
pub struct PluginPageRecord {
    /// Artifact identifier.
    pub id: i32,
    /// Artifact display name.
    pub name: String,
    /// Optional artifact description.
    pub description: Option<String>,
    /// Exact artifact type identifier.
    pub plugin_type: String,
    /// Original numeric artifact source.
    #[cfg_attr(test, schemars(with = "SourceType"))]
    pub source: i16,
    /// Artifact version.
    pub version: String,
    /// Exact ABI boot contract.
    pub boot_contract: String,
    /// SDK version recorded at installation.
    pub sdk_version: String,
    /// Original numeric operating system.
    #[cfg_attr(test, schemars(with = "OsType"))]
    pub os_type: i16,
    /// Original numeric architecture.
    #[cfg_attr(test, schemars(with = "OsArch"))]
    pub os_arch: i16,
    /// Persisted size in bytes, encoded as a signed decimal string.
    #[serde(serialize_with = "artifact::serialize_size")]
    #[cfg_attr(test, schemars(schema_with = "super::schema::size_schema"))]
    pub size: i64,
    /// Catalog location of the artifact.
    pub path: String,
    /// Artifact checksum.
    pub checksum: String,
    /// Original artifact metadata.
    #[cfg_attr(test, schemars(with = "super::schema::JsonValue"))]
    pub metadata: Value,
    /// Creation time.
    #[cfg_attr(test, schemars(with = "Option<String>"))]
    pub created_at: Option<DateTime<Utc>>,
    /// Last update time.
    #[cfg_attr(test, schemars(with = "Option<String>"))]
    pub updated_at: Option<DateTime<Utc>>,
}

/// The `data` payload of a successful plugin page response.
#[derive(Debug, Serialize)]
#[cfg_attr(test, derive(schemars::JsonSchema), schemars(deny_unknown_fields))]
pub struct PluginPageView {
    /// Complete rows in the selected window.
    pub records: Vec<PluginPageRecord>,
    /// Total matching rows, encoded as an unsigned decimal string.
    #[serde(serialize_with = "query::serialize_count")]
    #[cfg_attr(test, schemars(schema_with = "super::schema::count_schema"))]
    pub total: u64,
    /// Total pages at the selected size.
    pub pages: u32,
    /// One-based selected page.
    pub page: u32,
    /// Selected page size.
    pub page_size: u32,
}

#[cfg(test)]
mod tests {
    use super::{OsArch, OsType, PluginPageRecord, PluginPageRequest, PluginPageView, SourceType};
    use crate::management::schema;
    use serde_json::json;
    use std::{env, error::Error, path::Path};

    #[test]
    fn plugin_page_schema_and_wire_match() -> Result<(), Box<dyn Error>> {
        let request: PluginPageRequest =
            serde_json::from_str(r#"{"source":0,"os_type":2,"os_arch":1}"#)?;
        assert_eq!(request.source, Some(SourceType::BuiltIn));
        assert_eq!(request.os_type, Some(OsType::Mac));
        assert_eq!(request.os_arch, Some(OsArch::Arm64));
        assert_eq!(request.window()?.page(), 1);
        assert_eq!(request.window()?.page_size(), 50);
        for query in [
            r#"{"pluginType":"fixture"}"#,
            r#"{"os_type":4}"#,
            r#"{"source":-1}"#,
            r#"{"start_time":"2026-11-01T00:00:00Z"}"#,
        ] {
            assert!(serde_json::from_str::<PluginPageRequest>(query).is_err());
        }
        let mut view = PluginPageView {
            records: vec![PluginPageRecord {
                id: 7,
                name: "Fixture".into(),
                description: None,
                plugin_type: "fixture".into(),
                source: SourceType::BuiltIn as i16,
                version: "1.0.0".into(),
                boot_contract: "boot".into(),
                sdk_version: "0.0.0-boot".into(),
                os_type: OsType::Mac as i16,
                os_arch: OsArch::Arm64 as i16,
                size: i64::MAX,
                path: "fixture".into(),
                checksum: "a".repeat(64),
                metadata: json!({"configurations":[5,null]}),
                created_at: Some("2026-11-01T00:00:00.123456789Z".parse()?),
                updated_at: None,
            }],
            total: u64::MAX,
            pages: 1,
            page: 1,
            page_size: 50,
        };
        let response = serde_json::to_value(&view)?;
        assert_eq!(response["total"], "18446744073709551615");
        assert_eq!(response["records"][0]["size"], "9223372036854775807");
        view.records[0].size = i64::MIN;
        assert_eq!(
            serde_json::to_value(&view)?["records"][0]["size"],
            "-9223372036854775808"
        );
        let (input, output) = schema::roots::<PluginPageRequest, PluginPageView>()?;
        assert_eq!(input["additionalProperties"], false);
        assert!(input["properties"]["pluginType"].is_null());
        assert_eq!(output["additionalProperties"], false);
        assert_eq!(
            output["$defs"]["PluginPageRecord"]["properties"]["size"]["type"],
            "string"
        );
        if let Some(directory) = env::var_os("NG_GATEWAY_PLUGIN_PAGE_SCHEMA_OUTPUT") {
            schema::write(Path::new(&directory), &input, &output, &response)?;
        }
        Ok(())
    }
}
