use crate::enums::common::{OsArch, OsType, SourceType};
use chrono::{DateTime, Utc};
use ng_gateway_models::query::PageWindow;
use serde::{Deserialize, Serialize};
use validator::Validate;

/// Validated plugin artifact filters and a numbered window for persistence.
pub struct PluginPageQuery {
    /// Optional artifact name substring.
    pub name: Option<String>,
    /// Optional artifact type substring.
    pub plugin_type: Option<String>,
    /// Exact previously validated artifact source code.
    pub source: Option<i16>,
    /// Exact artifact version.
    pub version: Option<String>,
    /// Exact SDK version.
    pub sdk_version: Option<String>,
    /// Exact previously validated operating system code.
    pub os_type: Option<i16>,
    /// Exact previously validated CPU architecture code.
    pub os_arch: Option<i16>,
    /// Validated one-based window.
    pub window: PageWindow,
}

/// Info view for northward plugin
#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PluginInfo {
    pub id: i32,
    pub name: String,
    pub description: Option<String>,
    pub plugin_type: String,
    pub source: SourceType,
    pub version: String,
    pub boot_contract: String,
    pub sdk_version: String,
    pub os_type: OsType,
    pub os_arch: OsArch,
    pub size: i64,
    pub path: String,
    pub checksum: String,
    pub metadata: serde_json::Value,
    pub created_at: Option<DateTime<Utc>>,
    pub updated_at: Option<DateTime<Utc>>,
}

/// Persisted identity used to verify a northward native image before registration.
#[derive(Clone, Debug)]
pub struct PluginArtifact {
    /// Installation-local identifier expected during registration.
    pub id: i32,
    /// Northward protocol identifier.
    pub plugin_type: String,
    /// Stored source authority for the artifact.
    pub source: SourceType,
    /// Exact plugin version.
    pub version: String,
    /// Exact native boot contract.
    pub boot_contract: String,
    /// SDK version declared by the original artifact.
    pub sdk_version: String,
    /// Target operating system.
    pub os_type: OsType,
    /// Target architecture.
    pub os_arch: OsArch,
    /// Exact persisted artifact length.
    pub size: i64,
    /// Installed path used when restoring the native registration.
    pub path: String,
    /// Exact content digest from the original catalogue row.
    pub checksum: String,
}

/// New northward plugin for insertion or seeding
#[derive(Clone, Debug, PartialEq, Validate, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct NewPlugin {
    /// Plugin display name
    pub name: String,
    /// Optional description
    pub description: Option<String>,
    /// Plugin type identifier (e.g., "thingsboard")
    pub plugin_type: String,
    /// Plugin source (built-in or custom)
    pub source: SourceType,
    /// Version string
    pub version: String,
    /// Exact boot contract.
    pub boot_contract: String,
    /// SDK version string
    pub sdk_version: String,
    /// Operating system type
    pub os_type: OsType,
    /// CPU architecture
    pub os_arch: OsArch,
    /// File size in bytes (0 for built-in)
    pub size: i64,
    /// Library path or special scheme (e.g., "builtin:thingsboard")
    pub path: String,
    /// Checksum for library verification (empty for built-in)
    pub checksum: String,
    /// Arbitrary plugin metadata in JSON
    pub metadata: serde_json::Value,
}
