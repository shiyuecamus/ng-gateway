//! Installed driver selections and their admitted records.

use crate::{
    domain::driver::{DriverInfo, DriverPageQuery},
    enums::common::SourceType,
    error::{storage::StorageError, NGError, StorageResult},
    web::input::RequestInput,
};
use async_trait::async_trait;
use ng_gateway_models::query::PageWindowError;
use std::ops::ControlFlow;

/// A complete installed driver projection and its original ordering.
pub enum DriverRead {
    /// Count and select a filtered page.
    Page(DriverPageQuery),
    /// Select the original id-ordered list.
    List,
    /// Select one record or report absence.
    Detail(i32),
}

/// Preserve query and field errors, data admission, and invalid result bounds.
#[derive(Debug, thiserror::Error)]
pub enum DriverReadError {
    /// Original database or storage failure.
    #[error(transparent)]
    Storage(#[from] StorageError),
    /// The original domain refused actual input or output storage.
    #[error("driver receiving capacity exhausted")]
    Capacity,
    /// The observed count cannot be represented by the page metadata.
    #[error(transparent)]
    PageCount(#[from] PageWindowError),
}

impl From<DriverReadError> for NGError {
    fn from(error: DriverReadError) -> Self {
        match error {
            DriverReadError::Storage(error) => error.into(),
            DriverReadError::Capacity => Self::DataAdmission,
            DriverReadError::PageCount(cause) => Self::InvalidStateError(cause.to_string()),
        }
    }
}

/// Metadata captured by the original driver count and page queries.
#[derive(Clone, Copy)]
pub struct DriverPageBounds {
    /// Count observed before the row query.
    pub total: u64,
    /// Number of pages at the requested size.
    pub pages: u32,
    /// Positive one-based page.
    pub page: u32,
    /// Positive page size.
    pub page_size: u32,
}

/// Borrow an installed selection until the receiver finishes accepting its rows.
pub trait DriverRows {
    /// Lend the count and page bounds when the source selected a page.
    fn pagination(&self) -> Option<DriverPageBounds>;

    /// Lend native rows in retrieval order until the receiver stops.
    fn visit(&self, inspect: &mut dyn FnMut(&dyn DriverRowView) -> ControlFlow<()>);
}

/// Read one row while the catalogue retains the native projection and its charges.
pub trait DriverRowView {
    /// Decode and transfer the complete driver record into the request receiver.
    fn record(&self) -> Result<DriverInfo, DriverReadError>;

    /// Decode the complete row before checking its installation policy.
    fn installation_source(&self) -> Result<SourceType, DriverReadError>;
}

/// Read on the installation's physical driver catalogue.
#[async_trait(?Send)]
pub trait DriverReader: Send + Sync {
    /// Check whether any configured channel references the driver ID.
    async fn is_referenced(&self, id: i32) -> StorageResult<bool>;

    /// Invoke the receiver for each present selection, including an empty page or list.
    async fn read(
        &self,
        selection: DriverRead,
        receiving: &RequestInput<()>,
        consume: &mut dyn for<'rows> FnMut(&'rows dyn DriverRows),
    ) -> Result<bool, DriverReadError>;
}
