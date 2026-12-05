//! Installed app reads with synchronous borrowing of the original native rows.

use crate::{
    domain::{app::AppPageQuery, configuration::ConfigurationState},
    enums::common::Status,
    error::storage::StorageError,
    web::input::RequestInput,
};
use async_trait::async_trait;
use chrono::{DateTime, Utc};
use ng_gateway_models::query::PageWindowError;
use serde_json::Error as JsonError;
use std::ops::ControlFlow;

/// Select the complete persisted application projection.
pub enum AppRead {
    /// Original paged, filtered, id-ordered selection.
    Page(AppPageQuery),
    /// Complete unordered selection.
    List,
    /// The requested application, or authoritative absence.
    Detail(i32),
}

/// Preserve the original native error ordering at the application read boundary.
#[derive(Debug, thiserror::Error)]
pub enum AppReadError {
    /// Original query, acquisition or field failure.
    #[error(transparent)]
    Storage(#[from] StorageError),
    /// The original domain refused native or receiving storage.
    #[error("app receiving capacity exhausted")]
    Capacity,
    /// The observed count cannot be represented by the page metadata.
    #[error(transparent)]
    PageCount(#[from] PageWindowError),
}

/// The persisted JSON fields read at distinct positions in the application projection.
#[derive(Clone, Copy)]
pub enum AppJson {
    /// Retried-send policy.
    RetryPolicy,
    /// Delivery queue policy.
    QueuePolicy,
    /// Plugin configuration.
    Config,
}

/// Immediate fixed/text fields read only after both policies have parsed and validated.
pub struct AppHead<'a> {
    /// App identity.
    pub id: i32,
    /// Persisted plugin identity.
    pub plugin_id: i32,
    /// Required LEFT JOIN projection; an orphan remains an immediate NULL error.
    pub plugin_type: &'a str,
    /// Required display name.
    pub name: &'a str,
    /// Original nullable description.
    pub description: Option<&'a str>,
}

/// Fields read in original order only after config has decoded.
pub struct AppTail<'a> {
    /// Original persisted app status.
    pub status: Status,
    /// Required creation date.
    pub created_at: DateTime<Utc>,
    /// Required update date.
    pub updated_at: DateTime<Utc>,
    /// Original SQL CAST lossless text, without added revision validation.
    pub desired_revision: &'a str,
    /// Original nullable SQL CAST lossless text.
    pub applied_revision: Option<&'a str>,
    /// Original ActiveEnum decoder result.
    pub configuration_state: ConfigurationState,
    /// Original optional activation diagnostic.
    pub activation_error: Option<&'a str>,
    /// Required configuration timestamp.
    pub configuration_updated_at: DateTime<Utc>,
}

/// Original wire metadata for valid app pages.
#[derive(Clone, Copy)]
pub struct PageBounds {
    /// Count read before the separate row query.
    pub total: u64,
    /// Ceiling page count in the supported integer range.
    pub pages: u32,
    /// Positive one-based page.
    pub page: u32,
    /// Positive size; never used to preallocate receiving storage.
    pub page_size: u32,
}

/// Read one original row at the caller's explicit decode boundary.
pub trait AppRowView {
    /// Borrow a required JSON column, preserving immediate NULL and native type errors.
    fn json(&self, column: AppJson) -> Result<&[u8], AppReadError>;
    /// Preserve the storage adapter's column-aware diagnostic for a JSON byte slice.
    fn json_error(&self, column: AppJson, error: JsonError) -> StorageError;
    /// Preserve the storage adapter's diagnostic for decoding a JSON value into a policy.
    fn policy_error(&self, error: JsonError) -> StorageError;
    /// Preserve the storage adapter's diagnostic for stored policy validation.
    fn validation_error(&self, message: String) -> StorageError;
    /// Read the immediate fixed and text fields in the original order.
    fn head(&self) -> Result<AppHead<'_>, AppReadError>;
    /// Read the remaining fields and admit any input-bearing diagnostic.
    fn tail(&self) -> Result<AppTail<'_>, AppReadError>;
}

/// Visit selected rows until the caller finishes decoding or refuses a row.
pub trait AppRows {
    /// Return the observed count and page metadata for a paged selection.
    fn pagination(&self) -> Option<PageBounds>;
    /// Borrow rows until the callback requests a break.
    fn visit(&self, decode: &mut dyn FnMut(&dyn AppRowView) -> ControlFlow<()>);
}

/// SQL-backed reads from the actual installed application repository.
#[async_trait(?Send)]
pub trait AppReader: Send + Sync {
    /// Invoke the callback once, even for an empty list/page. False means only a missing detail.
    async fn read(
        &self,
        selection: AppRead,
        receiving: &RequestInput<()>,
        consume: &mut dyn for<'rows> FnMut(&'rows dyn AppRows),
    ) -> Result<bool, AppReadError>;
}
