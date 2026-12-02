//! Management contracts for the original log directory, cleanup and ZIP download.

use serde::{Deserialize, Serialize};
use serde_with::{serde_as, DisplayFromStr};

/// A directory read does not take a JSON body.
#[derive(Clone, Copy, Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
pub struct SystemLogsRequest;

/// One admitted application log file.
#[serde_as]
#[derive(Debug, Serialize)]
#[cfg_attr(test, derive(schemars::JsonSchema), schemars(deny_unknown_fields))]
pub struct LogFileView {
    /// Basename in the configured log directory.
    pub name: String,
    /// Exact file bytes.
    #[serde(serialize_with = "super::query::serialize_count")]
    #[cfg_attr(test, schemars(schema_with = "super::schema::count_schema"))]
    pub size: u64,
    /// Exact filesystem modification time in Unix milliseconds.
    #[serde_as(as = "DisplayFromStr")]
    #[cfg_attr(test, schemars(schema_with = "super::schema::size_schema"))]
    pub modified_at: i64,
}

/// Current files in the configured directory.
#[derive(Debug, Serialize)]
#[cfg_attr(test, derive(schemars::JsonSchema), schemars(deny_unknown_fields))]
pub struct SystemLogsView {
    /// Files ordered by modification time and basename.
    pub files: Vec<LogFileView>,
}

/// Request a cleanup according to the installed settings.
#[derive(Clone, Copy, Debug, Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
pub struct SystemLogCleanupRequest {
    /// List the cleanup plan without removing files when true.
    #[serde(default)]
    pub dry_run: bool,
}

/// The retained result of a log cleanup request.
#[derive(Debug, Serialize)]
#[cfg_attr(test, derive(schemars::JsonSchema), schemars(deny_unknown_fields))]
pub struct SystemLogCleanupView {
    /// Files selected by the original cleanup policy.
    pub deleted: Vec<LogFileView>,
    /// Exact sum of removed or selected file bytes.
    #[serde(serialize_with = "super::query::serialize_count")]
    #[cfg_attr(test, schemars(schema_with = "super::schema::count_schema"))]
    pub freed_bytes: u64,
    /// Basenames protected from cleanup while they may still be active.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    #[cfg_attr(test, schemars(length(min = 1)))]
    pub protected_active: Vec<String>,
}

/// Select log files for the streamed ZIP response.
#[derive(Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
pub struct SystemLogDownloadRequest {
    /// Selected basenames, limited and validated by the log directory owner.
    pub files: Vec<String>,
}

#[cfg(test)]
mod tests {
    use super::{
        LogFileView, SystemLogCleanupRequest, SystemLogCleanupView, SystemLogDownloadRequest,
        SystemLogsRequest, SystemLogsView,
    };
    use crate::management::schema;
    use serde_json::json;
    use std::{env, error::Error, fs, path::Path};

    fn file() -> LogFileView {
        LogFileView {
            name: "test.log.1".into(),
            size: u64::MAX,
            modified_at: i64::MIN,
        }
    }

    #[test]
    fn file_list_matches_wire() -> Result<(), Box<dyn Error>> {
        let _: SystemLogsRequest = serde_json::from_value(json!(null))?;
        let response = serde_json::to_value(SystemLogsView {
            files: vec![file()],
        })?;
        assert_eq!(response["files"][0]["size"], "18446744073709551615");
        assert_eq!(response["files"][0]["modified_at"], "-9223372036854775808");
        assert!(response["files"][0].get("modifiedAt").is_none());
        let (input, output) = schema::roots::<SystemLogsRequest, SystemLogsView>()?;
        if let Some(directory) = env::var_os("NG_GATEWAY_SYSTEM_LOGS_LIST_SCHEMA_OUTPUT") {
            schema::write(Path::new(&directory), &input, &output, &response)?;
        }
        Ok(())
    }

    #[test]
    fn cleanup_matches_wire() -> Result<(), Box<dyn Error>> {
        let preview: SystemLogCleanupRequest = serde_json::from_value(json!({"dry_run": true}))?;
        let default: SystemLogCleanupRequest = serde_json::from_value(json!({}))?;
        let positional: SystemLogCleanupRequest = serde_json::from_value(json!([true]))?;
        assert!(preview.dry_run && positional.dry_run);
        assert!(!default.dry_run);
        assert!(
            serde_json::from_value::<SystemLogCleanupRequest>(json!({"dryRun": true})).is_err()
        );
        let view = SystemLogCleanupView {
            deleted: vec![file()],
            freed_bytes: u64::MAX,
            protected_active: vec!["current.log".into()],
        };
        let response = serde_json::to_value(&view)?;
        assert_eq!(response["freed_bytes"], "18446744073709551615");
        assert_eq!(response["protected_active"], json!(["current.log"]));
        let empty = serde_json::to_value(SystemLogCleanupView {
            protected_active: Vec::new(),
            ..view
        })?;
        assert!(empty.get("protected_active").is_none());
        let (mut input, output) = schema::roots::<SystemLogCleanupRequest, SystemLogCleanupView>()?;
        schema::allow_positional(&mut input, &["dry_run"], 0)?;
        if let Some(directory) = env::var_os("NG_GATEWAY_SYSTEM_LOGS_CLEANUP_SCHEMA_OUTPUT") {
            schema::write(Path::new(&directory), &input, &output, &response)?;
        }
        Ok(())
    }

    #[test]
    fn download_matches_wire() -> Result<(), Box<dyn Error>> {
        let body = json!({"files": ["test.log.1"]});
        let request: SystemLogDownloadRequest = serde_json::from_value(body)?;
        assert_eq!(request.files, ["test.log.1"]);
        let positional: SystemLogDownloadRequest = serde_json::from_value(json!([["test.log.1"]]))?;
        assert_eq!(positional.files, request.files);
        assert!(serde_json::from_value::<SystemLogDownloadRequest>(json!({"files":null})).is_err());
        let mut input = schema::request::<SystemLogDownloadRequest>()?;
        schema::allow_positional(&mut input, &["files"], 1)?;
        if let Some(directory) = env::var_os("NG_GATEWAY_SYSTEM_LOGS_DOWNLOAD_SCHEMA_OUTPUT") {
            let directory = Path::new(&directory);
            fs::create_dir(directory)?;
            fs::write(
                directory.join("input.schema.json"),
                serde_json::to_vec_pretty(&input)?,
            )?;
        }
        Ok(())
    }
}
