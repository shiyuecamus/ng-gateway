//! Borrowed user profile observations from the installed identity store.

use crate::{
    domain::user::UserPageQuery, enums::common::Status, error::storage::StorageError,
    web::input::InputRetention,
};
use async_trait::async_trait;
use chrono::{DateTime, Utc};
use ng_gateway_models::query::PageWindowError;
use serde_json::{Error as JsonError, Value};

/// Original profile receiving and storage failure categories.
#[derive(Debug, thiserror::Error)]
pub enum UserProfileReadError {
    #[error(transparent)]
    Storage(#[from] StorageError),
    #[error("user receiving capacity exhausted")]
    Capacity,
    #[error(transparent)]
    PageCount(#[from] PageWindowError),
}

/// Decode additional JSON within the caller's original data domain.
#[derive(Debug, thiserror::Error)]
pub enum UserProfileJsonError {
    #[error("user JSON receiving capacity exhausted")]
    Capacity,
    #[error(transparent)]
    Decode(#[from] JsonError),
}

/// Optional additional information remains bounded by the original receiving lease.
pub type UserProfileJsonDecoder<'a> = dyn FnMut(&[u8]) -> Result<Value, UserProfileJsonError> + 'a;

/// Resolved fields whose borrowed text remains attached to the snapshot.
pub struct UserProfileFields<'a> {
    /// Original id field.
    pub id: i32,
    /// Original username field.
    pub username: &'a str,
    /// Original nickname field.
    pub nickname: &'a str,
    /// Original avatar field.
    pub avatar: Option<&'a str>,
    /// Original phone field.
    pub phone: Option<&'a str>,
    /// Original email field.
    pub email: Option<&'a str>,
    /// Original status field.
    pub status: Status,
    /// SQL NULL stays None; JSON null stays Some(Value::Null).
    pub additional_info: Option<Value>,
    /// Original nullable creation date.
    pub created_at: Option<DateTime<Utc>>,
    /// Original nullable update date.
    pub updated_at: Option<DateTime<Utc>>,
}

/// Metadata from the count and its validated window.
#[derive(Clone, Copy)]
pub struct UserProfilePageBounds {
    /// Total matching records in the same database snapshot as the page rows.
    pub total: u64,
    /// Number of pages at the requested size.
    pub pages: u32,
    /// Positive one-based page.
    pub page: u32,
    /// Maximum rows per page.
    pub page_size: u32,
}
/// Canonical selections on the installed user reader.
pub enum UserProfileRead {
    /// Read the original list without adding an order.
    List,
    /// Count and fetch a requested page.
    Page(UserPageQuery),
    /// Read one selected profile, if present.
    Detail(i32),
}

/// A read view over complete original identity records.
pub trait UserProfileRows {
    /// Metadata from the original count, present for a paged selection.
    fn pagination(&self) -> Option<UserProfilePageBounds>;

    /// Decode one row in its original order with the admitted additional JSON parser.
    fn fields_at(
        &self,
        index: usize,
        decode: &mut UserProfileJsonDecoder<'_>,
    ) -> Option<Result<UserProfileFields<'_>, UserProfileReadError>>;
}

/// Exact persisted identity fields used for a new profile or an update.
pub struct UserIdentityCheck<'a> {
    /// A new username. Existing usernames cannot be changed by profile updates.
    pub username: Option<&'a str>,
    /// An assigned email address. An omitted or cleared email has no uniqueness check.
    pub email: Option<&'a str>,
    /// An assigned phone number. An omitted or cleared phone has no uniqueness check.
    pub phone: Option<&'a str>,
    /// Exclude the existing user when updating their own profile.
    pub excluded: Option<i32>,
}

/// Read current user information and identity facts through the installed store.
#[async_trait(?Send)]
pub trait UserProfileReader: Send + Sync {
    /// Check the selected identity fields in the installation's physical pool.
    async fn identity_conflicts(
        &self,
        selection: UserIdentityCheck<'_>,
    ) -> Result<bool, StorageError>;

    /// Consume the selected records with the original receiving capability.
    /// Only an absent detail returns None.
    async fn read(
        &self,
        selection: UserProfileRead,
        retention: &InputRetention,
        consume: &mut dyn for<'row> FnMut(Option<&'row dyn UserProfileRows>),
    ) -> Result<(), UserProfileReadError>;

    /// Check user existence without reading any unrelated profile fields.
    async fn exists(
        &self,
        id: i32,
        retention: &InputRetention,
    ) -> Result<bool, UserProfileReadError>;
}
