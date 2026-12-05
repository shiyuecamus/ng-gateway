//! Installed plugin reads that lend the original native projection until decoding completes.

use crate::{
    domain::plugin::{PluginArtifact, PluginPageQuery},
    enums::common::{OsArch, OsType, SourceType},
    error::{storage::StorageError, StorageResult},
    web::input::RequestInput,
};
use async_trait::async_trait;
use chrono::{DateTime, Utc};
use ng_gateway_models::query::PageWindowError;
use serde_json::{Error as JsonError, Value};
use std::ops::ControlFlow;

/// Select the persisted plugin projection and its original ordering.
pub enum PluginRead {
    /// Count and select the filtered page.
    Page(PluginPageQuery),
    /// Select the complete list in ascending id order.
    List,
    /// Read one complete row or report authoritative absence.
    Detail(i32),
}

/// Preserve native storage errors separately from capacity and invalid paging.
#[derive(Debug, thiserror::Error)]
pub enum PluginReadError {
    /// Original query, acquisition or field error.
    #[error(transparent)]
    Storage(#[from] StorageError),
    /// Actual receiving or native parameter backing exceeded the original domain.
    #[error("plugin receiving capacity exhausted")]
    Capacity,
    /// The observed count cannot be represented by the page metadata.
    #[error(transparent)]
    PageCount(#[from] PageWindowError),
}

/// Required SQL NULL is deferred until every original field has attempted decoding.
pub struct PluginPrefix<'a> {
    /// Required persisted identity; SQL NULL remains deferred.
    pub id: Option<i32>,
    /// Required borrowed plugin name; SQL NULL remains deferred.
    pub name: Option<&'a str>,
    /// Optional borrowed description; SQL NULL is a valid absent description.
    pub description: Option<&'a str>,
    /// Required borrowed protocol kind; SQL NULL remains deferred.
    pub plugin_type: Option<&'a str>,
    /// Required source enum, decoded through the original ActiveEnum adapter.
    pub source: Option<SourceType>,
    /// Required borrowed plugin version; SQL NULL remains deferred.
    pub version: Option<&'a str>,
    /// Required borrowed boot contract; SQL NULL remains deferred.
    pub boot_contract: Option<&'a str>,
    /// Required borrowed SDK version; SQL NULL remains deferred.
    pub sdk_version: Option<&'a str>,
    /// Required operating-system enum, with its original decoder.
    pub os_type: Option<OsType>,
    /// Required architecture enum, with its original decoder.
    pub os_arch: Option<OsArch>,
    /// Required persisted artifact byte size; SQL NULL remains deferred.
    pub size: Option<i64>,
    /// Required borrowed artifact path; SQL NULL remains deferred.
    pub path: Option<&'a str>,
    /// Required borrowed checksum; SQL NULL remains deferred.
    pub checksum: Option<&'a str>,
}

/// Fully resolved PluginInfo fields after all original native decoding attempts.
/// Borrowed text remains valid while the snapshot owns its selected SQLite row.
pub struct PluginFields<'a> {
    /// Original resolved id field.
    pub id: i32,
    /// Original resolved name field.
    pub name: &'a str,
    /// Original resolved description field.
    pub description: Option<&'a str>,
    /// Original resolved plugin type field.
    pub plugin_type: &'a str,
    /// Original resolved source field.
    pub source: SourceType,
    /// Original resolved version field.
    pub version: &'a str,
    /// Original resolved boot contract field.
    pub boot_contract: &'a str,
    /// Original resolved sdk version field.
    pub sdk_version: &'a str,
    /// Original resolved os type field.
    pub os_type: OsType,
    /// Original resolved os arch field.
    pub os_arch: OsArch,
    /// Original resolved size field.
    pub size: i64,
    /// Original resolved path field.
    pub path: &'a str,
    /// Original resolved checksum field.
    pub checksum: &'a str,
    /// Native Value already materialized under the receiving Scope.
    pub metadata: Value,
    /// Original nullable creation timestamp.
    pub created_at: Option<DateTime<Utc>>,
    /// Original nullable update timestamp.
    pub updated_at: Option<DateTime<Utc>>,
}

/// Original wire metadata for valid plugin pages.
#[derive(Clone, Copy)]
pub struct PageBounds {
    /// Count read before the separate row query.
    pub total: u64,
    /// Number of pages at the requested size.
    pub pages: u32,
    /// Positive one-based page.
    pub page: u32,
    /// Positive size; never used to preallocate receiving storage.
    pub page_size: u32,
}

/// Borrow each decoding stage from the original installed native row.
pub trait PluginRowView {
    /// Attempt fixed and text fields before reading metadata.
    fn prefix(&self) -> Result<PluginPrefix<'_>, PluginReadError>;
    /// Borrow metadata after its SQL type check and defer a required NULL.
    fn metadata_json(&self) -> Result<Option<&[u8]>, PluginReadError>;
    /// Preserve the original metadata-column diagnostic.
    fn metadata_error(&self, error: JsonError) -> StorageError;
    /// Read both dates and resolve required NULL in declaration order.
    fn finish<'row>(
        &'row self,
        prefix: PluginPrefix<'row>,
        metadata: Option<Value>,
    ) -> Result<PluginFields<'row>, PluginReadError>;
}

/// A complete set of selected rows and its captured page metadata.
pub trait PluginRows {
    /// Return the original page metadata, when this is a page query.
    fn pagination(&self) -> Option<PageBounds>;
    /// Borrow rows until the caller requests a break.
    fn visit(&self, decode: &mut dyn FnMut(&dyn PluginRowView) -> ControlFlow<()>);
}

/// Read from the installation's exact SQLite pool.
#[async_trait(?Send)]
pub trait PluginReader: Send + Sync {
    /// Call the receiver once for every present selection, including an empty page or list.
    async fn read(
        &self,
        selection: PluginRead,
        receiving: &RequestInput<()>,
        consume: &mut dyn for<'rows> FnMut(&'rows dyn PluginRows),
    ) -> Result<bool, PluginReadError>;
}

/// Read persisted native identities and metadata from this installation.
#[async_trait]
pub trait PluginArtifactReader: Send + Sync {
    /// Read the complete saved identity for one registration.
    async fn artifact(&self, id: i32) -> StorageResult<Option<PluginArtifact>>;

    /// Read validated metadata using the complete persisted row decoder.
    async fn metadata(&self, id: i32) -> StorageResult<Option<Value>>;

    /// Read this platform's registrations in ascending persisted id order.
    async fn platform_artifacts(
        &self,
        os_type: OsType,
        os_arch: OsArch,
    ) -> StorageResult<Vec<PluginArtifact>>;
}
