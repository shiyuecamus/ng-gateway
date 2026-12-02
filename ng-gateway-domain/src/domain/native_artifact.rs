//! Host-owned native artifact metadata and admission values.

use ng_gateway_models::artifact_platform::{BinaryArch, BinaryOsType};
use ng_gateway_sdk::ui_schema::{DriverSchemas, PluginConfigSchemas};
use serde::{Deserialize, Serialize};
use tokio::sync::Semaphore;

/// The direction served by a native artifact.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum PluginKind {
    /// A southward device driver.
    Southward,
    /// A northward application plugin.
    Northward,
}

/// Explicit startup policy shared by discovery, registration and both directions.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NativeImageLimits {
    /// Maximum distinct top-level artifact digests, including mapping reservations.
    pub max_images: usize,
    /// Sum of admitted artifact lengths; excludes dependent images and native allocations.
    pub max_total_bytes: u64,
    /// Maximum file length of one admitted artifact.
    pub max_image_bytes: u64,
    /// Maximum concurrent blocking hash, snapshot and native initialization jobs.
    pub max_concurrent_loads: usize,
}

impl NativeImageLimits {
    /// Reject invalid policies before creating any process-owned resource.
    pub fn validate(&self) -> Result<(), NativeImageError> {
        if self.max_images == 0
            || self.max_concurrent_loads == 0
            || self.max_concurrent_loads > self.max_images
            || self.max_concurrent_loads > Semaphore::MAX_PERMITS
            || self.max_image_bytes == 0
            || self.max_image_bytes > self.max_total_bytes
            || self.max_image_bytes > i64::MAX as u64
        {
            return Err(NativeImageError::Configuration(
                "invalid native image/load admission limits".into(),
            ));
        }
        Ok(())
    }
}

/// Typed failure before or during a retained native image operation.
#[derive(Clone, Debug, thiserror::Error)]
pub enum NativeImageError {
    /// The original process domain refused actual native-path or worker storage.
    #[error("native image original-domain resource refusal: {0:?}")]
    Resource(std::io::ErrorKind),
    /// Startup policy or platform does not support the requested operation.
    #[error("native image configuration: {0}")]
    Configuration(String),
    /// The process has no remaining artifact or blocking-job capacity.
    #[error("native image limit: {0}")]
    Limit(String),
    /// Persisted identity, mapped origin or immutable runtime binding differs.
    #[error("native image identity: {0}")]
    Identity(String),
    /// The binary format or architecture is incompatible with the current host.
    #[error("native image platform mismatch: {0}")]
    PlatformMismatch(String),
    /// Reading or managing the host-owned artifact snapshot failed.
    #[error("native image IO: {0}")]
    Io(String),
    /// The platform native loader rejected the snapshot.
    #[error("native image load: {0}")]
    Load(String),
    /// A verified artifact failed to initialize its one logical runtime.
    #[error("native image initialization: {0}")]
    Initialization(String),
    /// The retained owner cannot establish a successful completion.
    #[error("native image owner: {0}")]
    Owner(String),
}

impl From<std::io::Error> for NativeImageError {
    fn from(error: std::io::Error) -> Self {
        Self::Io(error.to_string())
    }
}

/// Summary information about a driver library discovered via FFI symbols.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DriverProbeInfo {
    pub driver_type: String,
    pub name: String,
    pub description: Option<String>,
    pub version: String,
    pub boot_contract: String,
    pub sdk_version: String,
    /// Exact source and compilation provenance matched to the host.
    pub build_id: String,
    pub metadata: DriverSchemas,
    /// File size in bytes of the probed driver library.
    pub size: i64,
    /// SHA-256 checksum (hex, lowercase).
    pub checksum: String,
    /// Detected OS type from the binary header.
    pub os_type: BinaryOsType,
    /// Detected CPU architecture from the binary header.
    pub os_arch: BinaryArch,
}

/// Summary information about a northward library discovered via FFI symbols.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct NorthwardProbeInfo {
    pub plugin_type: String,
    pub name: String,
    pub description: Option<String>,
    pub version: String,
    pub boot_contract: String,
    pub sdk_version: String,
    /// Exact source and compilation provenance matched to the host.
    pub build_id: String,
    pub metadata: PluginConfigSchemas,
    /// File size in bytes of the probed library.
    pub size: i64,
    /// SHA-256 checksum (hex, lowercase).
    pub checksum: String,
    /// Detected OS type from the binary header.
    pub os_type: BinaryOsType,
    /// Detected CPU architecture from the binary header.
    pub os_arch: BinaryArch,
}
