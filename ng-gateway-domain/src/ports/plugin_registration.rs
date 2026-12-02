//! Persist northward plugin registrations in the installed catalogue.

use crate::{domain::plugin::NewPlugin, error::StorageResult};
use async_trait::async_trait;

/// Catalogue writes and duplicate checks for the installed plugin store.
#[async_trait]
pub trait PluginRegistrationStore: Send + Sync {
    /// Check the installation's existing plugin type and version before publishing a file.
    async fn has_version(&self, plugin_type: &str, version: &str) -> StorageResult<bool>;

    /// Insert the registration after its artifact has been published.
    async fn register(&self, plugin: NewPlugin) -> StorageResult<i32>;

    /// Remove the registration after the runtime accepts retirement.
    async fn remove(&self, id: i32) -> StorageResult<()>;
}
