//! Action observations use the installed store and original receiving capability.

use crate::{
    domain::{
        action::{ActionInfo, ActionPageQuery},
        common::SortParams,
    },
    error::{storage::StorageError, StorageResult},
    web::input::{InputRetention, RequestInput},
};
use async_trait::async_trait;
use ng_gateway_models::query::PageWindowError;

/// Choose a complete management projection before opening storage.
pub enum ActionRead {
    /// Count and read a validated page.
    Page(ActionPageQuery),
    /// Read every action in its stored list order.
    List,
    /// Observe one action when present.
    Detail(i32),
    /// Read actions for the selected device, including an empty result.
    ByDevice {
        /// Exact requested device identity.
        device_id: i32,
        /// Preserve the by-device sort and tie order.
        sort: SortParams,
    },
}

/// Read failures keep the original storage cause and receiving classification.
#[derive(Debug, thiserror::Error)]
pub enum ActionReadError {
    /// Original query, acquisition or field error.
    #[error(transparent)]
    Storage(#[from] StorageError),
    /// Actual receiving or native parameter backing exceeded the original domain.
    #[error("action receiving capacity exhausted")]
    Capacity,
    /// The observed count cannot be represented by the page metadata.
    #[error(transparent)]
    PageCount(#[from] PageWindowError),
}

/// Page metadata from the count that precedes the row selection.
#[derive(Clone, Copy)]
pub struct ActionPageBounds {
    /// Original total count.
    pub total: u64,
    /// Number of pages at the requested size.
    pub pages: u32,
    /// Positive one-based page.
    pub page: u32,
    /// Positive page size.
    pub page_size: u32,
}

/// Borrow complete retained rows for synchronous receiving.
pub trait ActionRows {
    /// Return metadata for a paged selection.
    fn pagination(&self) -> Option<ActionPageBounds>;

    /// Decode one selected row and transfer its owned backing to the read's original retention.
    /// Keep that retention alive while consuming the returned data.
    fn fields_at(&self, index: usize) -> Option<Result<ActionInfo, ActionReadError>>;
}

/// Read current actions through the installed repository.
#[async_trait(?Send)]
pub trait ActionReader: Send + Sync {
    /// Check the exact configured command, excluding the row being updated when supplied.
    async fn command_exists(
        &self,
        device_id: i32,
        command: &str,
        excluded: Option<i32>,
    ) -> StorageResult<bool>;

    /// Receive ordered IDs for the requested device in the original request's storage domain.
    async fn ids_by_device(
        &self,
        request: RequestInput<i32>,
    ) -> Result<RequestInput<Vec<i32>>, ActionReadError>;

    /// Deliver one complete selection on success. Only an absent detail yields None.
    async fn read(
        &self,
        selection: ActionRead,
        retention: &InputRetention,
        consume: &mut dyn for<'rows> FnMut(Option<&'rows dyn ActionRows>),
    ) -> Result<(), ActionReadError>;
}
