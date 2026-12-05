//! Persist northward plugin registrations in the installed catalogue.

use crate::{
    domain::plugin::NewPlugin,
    error::{NGResult, StorageResult},
    ports::artifact_publication::ArtifactPublication,
};
use async_trait::async_trait;

/// Catalogue writes and duplicate checks for the installed plugin store.
#[async_trait]
pub trait PluginRegistrationStore: ArtifactPublication {
    /// Recover only this exact file and immutable digest after an inconclusive writer response.
    async fn registered_artifact(&self, path: &str, checksum: &str) -> StorageResult<Option<i32>>;
    /// Check the installation's existing plugin type and version before publishing a file.
    async fn has_version(&self, plugin_type: &str, version: &str) -> StorageResult<bool>;

    /// Insert the registration after its artifact has been published.
    async fn register(&self, plugin: NewPlugin) -> NGResult<i32>;

    /// Atomically remove a custom, unreferenced registration and return its owned artifact path.
    async fn remove(&self, id: i32) -> NGResult<String>;
}
