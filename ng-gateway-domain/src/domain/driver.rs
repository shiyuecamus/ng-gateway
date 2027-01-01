use crate::enums::common::{OsArch, OsType, SourceType};
use chrono::{DateTime, Utc};
use ng_gateway_models::query::PageWindow;
use ng_gateway_sdk::sdk;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use validator::Validate;

/// Validated driver artifact filters and a numbered window for persistence.
pub struct DriverPageQuery {
    /// Optional artifact name substring.
    pub name: Option<String>,
    /// Optional artifact type substring.
    pub driver_type: Option<String>,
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

#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DriverInfo {
    pub id: i32,
    pub name: String,
    pub description: Option<String>,
    pub driver_type: String,
    pub source: SourceType,
    pub version: String,
    pub boot_contract: String,
    pub sdk_version: String,
    pub os_type: OsType,
    pub os_arch: OsArch,
    pub size: i64,
    pub path: String,
    pub checksum: String,
    pub metadata: Value,
    pub created_at: Option<DateTime<Utc>>,
    pub updated_at: Option<DateTime<Utc>>,
}

#[derive(Clone, Debug, PartialEq, Validate, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct NewDriver {
    pub name: String,
    pub description: Option<String>,
    pub driver_type: String,
    pub source: SourceType,
    pub version: String,
    pub boot_contract: String,
    pub sdk_version: String,
    pub os_type: OsType,
    pub os_arch: OsArch,
    pub size: i64,
    pub path: String,
    pub checksum: String,
    pub metadata: Value,
}

#[derive(Clone, Debug, PartialEq, Validate, Deserialize)]
pub struct UpdateDriver {
    pub id: i32,
    pub name: String,
    pub description: Option<Option<String>>,
    pub driver_type: String,
    pub source: SourceType,
    pub version: String,
    pub boot_contract: String,
    pub sdk_version: String,
    pub os_type: OsType,
    pub os_arch: OsArch,
    pub size: i64,
    pub path: String,
    pub checksum: String,
    pub metadata: Value,
}

#[derive(Debug, Clone, Deserialize, Validate)]
#[serde(rename_all = "camelCase")]
pub struct PathEntityId {
    pub entity: String,
    pub id: i32,
}

#[derive(Debug, Clone, Deserialize, Validate)]
#[serde(rename_all = "camelCase")]
pub struct TemplateQuery {
    pub locale: Option<String>,
}

/// A persisted driver selected for startup before the host validates its native identity.
pub struct StartupDriver {
    /// Persisted id used for registry publication and diagnostics.
    pub id: i32,
    /// File path recorded by the installation.
    pub path: String,
    /// Source policy used by native admission.
    pub source: SourceType,
    /// Recorded identity for the host to check immediately before loading.
    pub identity: DriverArtifactIdentity,
}

/// Immutable artifact identity used by engineering verification and the loaded-library witness.
/// A DB identity alone does not prove that the running factory came from these bytes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct DriverArtifactIdentity {
    pub checksum: String,
    pub driver_type: String,
    pub version: String,
    pub boot_contract: String,
    pub sdk_version: String,
    pub os_type: OsType,
    pub os_arch: OsArch,
    pub size: i64,
}

#[derive(Debug, thiserror::Error)]
#[error("invalid driver artifact identity: {0}")]
pub struct DriverArtifactIdentityError(pub &'static str);

impl DriverArtifactIdentity {
    /// Reject missing or malformed identities before they can authorize a physical route.
    pub fn validate(&self) -> Result<(), DriverArtifactIdentityError> {
        if self.checksum.len() != 64
            || !self
                .checksum
                .bytes()
                .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
        {
            return Err(DriverArtifactIdentityError(
                "checksum must be a lowercase SHA-256 digest",
            ));
        }
        if self.driver_type.is_empty()
            || self.driver_type.len() > 128
            || !self.driver_type.bytes().all(|byte| {
                byte.is_ascii_lowercase() || byte.is_ascii_digit() || matches!(byte, b'-' | b'_')
            })
        {
            return Err(DriverArtifactIdentityError(
                "driver type must be a canonical identifier",
            ));
        }
        for value in [&self.version, &self.sdk_version] {
            if value.is_empty()
                || value.len() > 128
                || value.chars().any(char::is_whitespace)
                || value.chars().any(char::is_control)
            {
                return Err(DriverArtifactIdentityError(
                    "version must be a nonempty bounded identifier",
                ));
            }
        }
        if self.boot_contract != sdk::SDK_BOOT_CONTRACT
            || self.size <= 0
            || self.os_type == OsType::Unknown
            || self.os_arch == OsArch::Unknown
        {
            return Err(DriverArtifactIdentityError(
                "boot contract, binary size and platform must be valid",
            ));
        }
        Ok(())
    }
}
