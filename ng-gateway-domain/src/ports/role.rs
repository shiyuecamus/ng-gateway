//! Role projections borrowed from the original installed storage owner.

use crate::{
    domain::role::RolePageQuery,
    enums::{common::Status, role::RoleType},
    error::{storage::StorageError, StorageResult},
};
use async_trait::async_trait;
use chrono::{DateTime, Utc};
use ng_gateway_models::query::PageWindowError;
use ng_gateway_runtime::{admission::DataLease, allocation::Shared};
use serde_json::{Error as JsonError, Value};

/// Select the complete role projection used by a management consumer.
pub enum RoleSelection {
    /// Read every role in the original result order.
    List,
    /// Read the count and roles in the requested filtered window.
    Page(RolePageQuery),
    /// Read the optional role with this identifier.
    Detail(i32),
    /// Read every enabled role canonically assigned to this user identifier.
    Assigned(i32),
}

/// Preserve the original storage cause, receiving refusal, or invalid page count.
#[derive(Debug, thiserror::Error)]
pub enum RoleReadError {
    /// Original query, acquisition, or field decode failure.
    #[error(transparent)]
    Storage(#[from] StorageError),
    /// The original receiving domain refused required backing.
    #[error("role receiving capacity exhausted")]
    Capacity,
    /// The observed count cannot be represented by the page metadata.
    #[error(transparent)]
    PageCount(#[from] PageWindowError),
}

/// Failure from parsing JSON within the caller's receiving domain.
#[derive(Debug, thiserror::Error)]
pub enum RoleJsonError {
    /// The receiving domain refused JSON working or retained storage.
    #[error("role JSON receiving capacity exhausted")]
    Capacity,
    /// Original serde decode failure to attach to the storage column.
    #[error(transparent)]
    Decode(#[from] JsonError),
}

/// Complete decoded role fields, with text borrowed from the retained row.
pub struct RoleFields<'a> {
    /// Role identity.
    pub id: i32,
    /// Required role name.
    pub name: &'a str,
    /// Required role code.
    pub code: &'a str,
    /// Optional ordering value.
    pub sort: Option<i32>,
    /// Role type decoded from the stored value.
    pub role_type: RoleType,
    /// Role status decoded from the stored value.
    pub status: Status,
    /// SQL NULL stays None and JSON null stays Some(Value::Null).
    pub additional_info: Option<Value>,
    /// Optional creation timestamp.
    pub created_at: Option<DateTime<Utc>>,
    /// Optional update timestamp.
    pub updated_at: Option<DateTime<Utc>>,
}

/// Metadata from the count and its validated window.
#[derive(Clone, Copy)]
pub struct RolePageBounds {
    /// Total matching records in the same database snapshot as the page rows.
    pub total: u64,
    /// Number of pages at the requested size.
    pub pages: u32,
    /// Positive one-based page.
    pub page: u32,
    /// Maximum rows per page.
    pub page_size: u32,
}

/// Read from a retained storage snapshot in the original result order.
pub trait RoleRows {
    /// Return metadata for the paginated selection.
    fn pagination(&self) -> Option<RolePageBounds>;

    /// Resolve one row, invoking the admitted parser only for non-NULL additional info.
    fn fields_at(
        &self,
        index: usize,
        parse_json: &mut dyn FnMut(&[u8]) -> Result<Value, RoleJsonError>,
    ) -> Option<Result<RoleFields<'_>, RoleReadError>>;
}

/// Authoritative role reads from an installed repository.
#[async_trait(?Send)]
pub trait RoleReader: Send + Sync {
    /// Deliver the retained snapshot once when the whole query succeeds.
    /// Only an absent detail delivers None. Empty list, page, and assigned selections deliver rows.
    async fn read(
        &self,
        selection: RoleSelection,
        receiving: &Shared<DataLease>,
        consume: &mut dyn for<'rows> FnMut(Option<&'rows dyn RoleRows>),
    ) -> Result<(), RoleReadError>;
}

/// Select the role-code uniqueness check for one admitted write request.
pub enum RoleCodeProbe<'a> {
    /// Compare a new code against all persisted roles.
    Create(&'a str),
    /// Compare an edited code against every other role.
    Update {
        /// Exclude the row being edited.
        id: i32,
        /// Check this exact code with the installed store's comparison semantics.
        code: &'a str,
    },
}

/// Check persisted role codes without granting permission to change a role.
#[async_trait(?Send)]
pub trait RoleCodeConflicts: Send + Sync {
    /// Report an existing code conflict, retaining the original storage cause.
    async fn conflicts(&self, probe: RoleCodeProbe<'_>) -> StorageResult<bool>;
}
