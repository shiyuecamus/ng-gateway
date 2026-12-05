//! Installed subscription reads and the northward configuration store.

use crate::{
    domain::app_sub::{
        AppSubInfo, AppSubPageQuery, DeviceDirectoryQuery, SubscriptionApp, SubscriptionChange,
        SubscriptionPreimage,
    },
    error::{storage::StorageError, NGResult, StorageResult},
};
use async_trait::async_trait;
use ng_gateway_models::query::PageWindowError;
use ng_gateway_runtime::{admission::DataLease, allocation::Shared};
use serde_json::Error as JsonError;
use std::time::Instant;

/// Select one complete subscription projection.
pub enum AppSubRead {
    /// Read all subscriptions in their original order.
    List,
    /// Read the count and rows for one validated window.
    Page(AppSubPageQuery),
}

/// Preserve the original storage, capacity, or page metadata failure.
#[derive(Debug, thiserror::Error)]
pub enum AppSubReadError {
    /// Original query, acquisition, or native field error.
    #[error(transparent)]
    Storage(#[from] StorageError),
    /// The original receiving domain refused backing.
    #[error("subscription receiving capacity exhausted")]
    Capacity,
    /// The observed count cannot be represented by the page metadata.
    #[error(transparent)]
    PageCount(#[from] PageWindowError),
}

/// Failure from decoding stored device IDs in the original receiving domain.
#[derive(Debug, thiserror::Error)]
pub enum AppSubJsonError {
    /// The original receiving domain refused JSON working or retained storage.
    #[error("subscription JSON receiving capacity exhausted")]
    Capacity,
    /// Original serde failure for the repository's native column diagnostic.
    #[error(transparent)]
    Decode(#[from] JsonError),
}

/// Decode stored subscription IDs using the caller's receiving domain.
pub type AppSubIdsDecoder<'a> = dyn FnMut(&[u8]) -> Result<Vec<i32>, AppSubJsonError> + 'a;

/// Original subscription page metadata.
#[derive(Clone, Copy)]
pub struct AppSubPageBounds {
    /// Count read before the separate row query.
    pub total: u64,
    /// Number of pages at the requested size.
    pub pages: u32,
    /// Positive one-based page.
    pub page: u32,
    /// Positive page size.
    pub page_size: u32,
}

/// Read selected subscriptions while their original rows are retained.
pub trait AppSubRows {
    /// Return the metadata for a paged selection.
    fn pagination(&self) -> Option<AppSubPageBounds>;

    /// Decode one row in storage order, borrowing JSON only for the registered decoder.
    fn fields_at(
        &self,
        index: usize,
        decode_ids: &mut AppSubIdsDecoder<'_>,
    ) -> Option<Result<AppSubInfo, AppSubReadError>>;
}

/// Read subscriptions from the already installed repository.
#[async_trait(?Send)]
pub trait AppSubReader: Send + Sync {
    /// Deliver the complete result exactly once on success, including an empty result.
    async fn read(
        &self,
        selection: AppSubRead,
        receiving: &Shared<DataLease>,
        consume: &mut dyn for<'rows> FnMut(&'rows dyn AppSubRows),
    ) -> Result<(), AppSubReadError>;

    /// Visit the bounded ID/name projection. The callback only admits and copies this row.
    /// Return the last emitted ID if another row exists in the same statement snapshot.
    async fn device_directory(
        &self,
        query: DeviceDirectoryQuery,
        receiving: &DataLease,
        visit: &mut dyn for<'row> FnMut(i32, &'row str) -> Result<(), AppSubReadError>,
    ) -> Result<Option<i32>, AppSubReadError>;
}

/// Read a configuration preimage and commit a prepared mutation through the installation writer.
#[async_trait]
pub trait AppSubStore: Send + Sync {
    /// Observe the specific owning app before preparing a new route.
    async fn owner(&self, app_id: i32) -> NGResult<SubscriptionApp>;

    /// Borrow one SQLite read transaction for the saved selection and owning app revision.
    async fn preimage(
        &self,
        id: i32,
        receiving: &Shared<DataLease>,
    ) -> NGResult<SubscriptionPreimage>;

    /// Recheck the expected selection under the writer and return the committed owning app ID.
    async fn commit(
        &self,
        change: SubscriptionChange,
        receiving: Shared<DataLease>,
        deadline: Option<Instant>,
    ) -> NGResult<i32>;

    /// Read the first stored subscription for the application being activated.
    async fn find_by_app_id(&self, app_id: i32) -> StorageResult<Option<AppSubInfo>>;
}
