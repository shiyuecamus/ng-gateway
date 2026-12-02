//! Installed subscription reads and the northward configuration store.

use crate::{
    domain::app_sub::{
        AppSubInfo, AppSubPageQuery, AppSubSelection, AppSubUpdate, ChannelDeviceTree, NewAppSub,
    },
    error::{storage::StorageError, NGResult, StorageResult},
};
use async_trait::async_trait;
use ng_gateway_models::query::PageWindowError;
use ng_gateway_runtime::{admission::DataLease, allocation::Shared};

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
    Decode(#[from] serde_json::Error),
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

    /// Read the subscription selector's saved channels and their related devices.
    async fn device_tree(&self) -> StorageResult<Vec<ChannelDeviceTree>>;
}

/// Prepare routing from the same durable selection before its mutation.
pub type AppSubPreparation<'a> = dyn for<'s> FnMut(AppSubSelection<'s>) -> NGResult<()> + Send + 'a;

/// Store subscription changes and provide the effective selection for activation.
#[async_trait]
pub trait AppSubStore: Send + Sync {
    /// Create the subscription after the owning service accepts its selection.
    async fn create(&self, sub: NewAppSub, prepare: &mut AppSubPreparation<'_>) -> NGResult<()>;

    /// Apply a partial update while the preparation callback sees the original row.
    async fn update(
        &self,
        input: AppSubUpdate,
        prepare: &mut AppSubPreparation<'_>,
    ) -> NGResult<()>;

    /// Delete the subscription and return its owning application after commit.
    async fn delete(&self, id: i32, check: &(dyn Fn() -> NGResult<()> + Sync)) -> NGResult<i32>;

    /// Read the first stored subscription for the application being activated.
    async fn find_by_app_id(&self, app_id: i32) -> StorageResult<Option<AppSubInfo>>;
}
