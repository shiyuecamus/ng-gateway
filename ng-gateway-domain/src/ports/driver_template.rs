//! Read the complete persisted driver schema for management template operations.

use crate::error::StorageResult;
use async_trait::async_trait;
use serde_json::Value;

/// Template identity and unmodified schema saved with an installed registration.
pub struct DriverTemplateSource {
    /// Protocol type recorded in the original driver row.
    pub driver_type: String,
    /// Version embedded in an exported template.
    pub version: String,
    /// Boot contract embedded in an exported template.
    pub boot_contract: String,
    /// Exact persisted JSON supplied to template parsing.
    pub metadata: Value,
}

/// Installed driver templates queried by their saved IDs.
#[async_trait]
pub trait DriverTemplateReader: Send + Sync {
    /// Decode the complete registration before projecting its schema.
    async fn template_source(&self, id: i32) -> StorageResult<Option<DriverTemplateSource>>;

    /// Read a channel's complete registration and retain the original lookup order.
    async fn channel_template(&self, id: i32) -> StorageResult<DriverTemplateSource>;

    /// Resolve an installed device before reading its channel's template source.
    async fn device_template(&self, id: i32) -> StorageResult<DriverTemplateSource>;
}
