//! Role page request and response roots.

use super::query::{self, PageQueryError};
use chrono::{DateTime, Utc};
use ng_gateway_models::query::PageWindow;
use serde::{Deserialize, Serialize};
use serde_aux::prelude::deserialize_option_number_from_string;
use serde_json::Value;
use serde_with::{serde_as, DisplayFromStr};
use validator::Validate;

/// A decoded role page query. Omitted page fields select the shared defaults.
#[serde_as]
#[derive(Debug, Deserialize, Validate)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
pub struct RolePageRequest {
    /// Role name filter.
    pub name: Option<String>,
    /// Role code filter.
    pub code: Option<String>,
    /// Exact role status filter.
    #[serde(default, deserialize_with = "deserialize_option_number_from_string")]
    #[cfg_attr(test, schemars(schema_with = "super::schema::numeric_filter_schema"))]
    pub status: Option<i32>,
    /// One-based page number expressed in the query string.
    pub page: Option<String>,
    /// Maximum number of rows expressed in the query string.
    pub page_size: Option<String>,
    /// Inclusive lower bound for creation time.
    #[serde_as(as = "Option<DisplayFromStr>")]
    #[cfg_attr(test, schemars(with = "Option<String>"))]
    pub start_time: Option<DateTime<Utc>>,
    /// Inclusive upper bound for creation time.
    #[serde_as(as = "Option<DisplayFromStr>")]
    #[cfg_attr(test, schemars(with = "Option<String>"))]
    pub end_time: Option<DateTime<Utc>>,
}

impl RolePageRequest {
    /// Parse the explicit paging fields and validate them with the shared window.
    pub fn window(&self) -> Result<PageWindow, PageQueryError> {
        query::window(self.page.as_deref(), self.page_size.as_deref())
    }
}

/// One complete role in the role page response.
#[derive(Debug, Serialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
#[cfg_attr(test, schemars(deny_unknown_fields))]
pub struct RolePageRecord {
    /// Role identifier.
    pub id: i32,
    /// Display name.
    pub name: String,
    /// Role code.
    pub code: String,
    /// Configured display order.
    pub sort: Option<i32>,
    /// Original numeric role type.
    pub r#type: i16,
    /// Original numeric role status.
    pub status: i16,
    /// Original, optional role metadata.
    #[cfg_attr(test, schemars(with = "super::schema::JsonValue"))]
    pub additional_info: Option<Value>,
    /// Creation time.
    #[cfg_attr(test, schemars(with = "Option<String>"))]
    pub created_at: Option<DateTime<Utc>>,
    /// Last update time.
    #[cfg_attr(test, schemars(with = "Option<String>"))]
    pub updated_at: Option<DateTime<Utc>>,
}

/// The `data` payload of a successful role page response.
#[derive(Debug, Serialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
#[cfg_attr(test, schemars(deny_unknown_fields))]
pub struct RolePageView {
    /// Complete rows in the selected window.
    pub records: Vec<RolePageRecord>,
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
    use super::{PageQueryError, RolePageRecord, RolePageRequest, RolePageView};
    use crate::management::schema;
    use ng_gateway_models::query::PageWindowError;
    use serde_json::{json, Value};
    use std::{env, error::Error, path::Path};

    #[test]
    fn role_page_schema_and_wire_match() -> Result<(), Box<dyn Error>> {
        let request: RolePageRequest = serde_json::from_str("{}")?;
        assert_eq!(request.window()?.page(), 1);
        assert_eq!(request.window()?.page_size(), 50);
        assert!(serde_json::from_str::<RolePageRequest>(r#"{"pageSize":"5"}"#).is_err());
        let large: RolePageRequest = serde_json::from_str(r#"{"page_size":"501"}"#)?;
        assert_eq!(
            large.window(),
            Err(PageQueryError::Range(PageWindowError::Size))
        );
        let response = serde_json::to_value(RolePageView {
            records: vec![RolePageRecord {
                id: 42,
                name: "Operations".into(),
                code: "operations".into(),
                sort: None,
                r#type: 1,
                status: 0,
                additional_info: Some(json!({"site": "north"})),
                created_at: Some("2026-10-31T01:02:03.123456789Z".parse()?),
                updated_at: None,
            }],
            total: u64::MAX,
            pages: 1,
            page: 1,
            page_size: 50,
        })?;
        assert_eq!(response["total"], "18446744073709551615");
        assert_eq!(
            response["records"][0]["created_at"],
            "2026-10-31T01:02:03.123456789Z"
        );
        assert!(response["records"][0]
            .get("updated_at")
            .is_some_and(Value::is_null));
        let (input, output) = schema::roots::<RolePageRequest, RolePageView>()?;
        assert_eq!(input["additionalProperties"], false);
        assert!(input["properties"]["pageSize"].is_null());
        assert_eq!(output["additionalProperties"], false);
        assert_eq!(
            output["$defs"]["RolePageRecord"]["additionalProperties"],
            false
        );
        assert_eq!(output["properties"]["total"]["type"], "string");
        if let Some(directory) = env::var_os("NG_GATEWAY_ROLE_PAGE_SCHEMA_OUTPUT") {
            schema::write(Path::new(&directory), &input, &output, &response)?;
        }
        Ok(())
    }
}
