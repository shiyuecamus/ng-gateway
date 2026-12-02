use crate::error::StorageResult;
use async_trait::async_trait;
use chrono::{DateTime, Utc};
use ng_gateway_runtime::{admission::DataLease, allocation::Shared};

/// A selected public asset, independent of the other stored image.
#[derive(Debug, Clone, Copy)]
pub enum BrandingAssetKind {
    /// Application logo.
    Logo,
    /// Browser icon.
    Favicon,
}

/// Metadata borrowed for the duration of its receiving callback.
pub struct BrandingMetadataView<'a> {
    /// Title stored in the branding singleton.
    pub title: &'a str,
    /// Original timestamp maintained by the installed storage owner.
    pub updated_at: Option<DateTime<Utc>>,
}

/// One asset borrowed from the same row as its media type and timestamp.
pub struct BrandingAssetView<'a> {
    /// Bytes of the selected image.
    pub bytes: &'a [u8],
    /// Media type of these bytes.
    pub mime: &'a str,
    /// Timestamp read from the same selected row.
    pub updated_at: Option<DateTime<Utc>>,
}

/// Read branding through the installed store and consume borrowed fields on the caller.
#[async_trait(?Send)]
pub trait BrandingReader: Send + Sync {
    /// Deliver the metadata row once if it exists, without selecting image data.
    async fn metadata(
        &self,
        receive: &mut dyn for<'a> FnMut(BrandingMetadataView<'a>),
    ) -> StorageResult<()>;

    /// Deliver only the chosen image once while the storage row is retained.
    async fn asset(
        &self,
        kind: BrandingAssetKind,
        receive: &mut dyn for<'a> FnMut(BrandingAssetView<'a>),
    ) -> StorageResult<()>;
}

/// Store admitted branding changes in the installed singleton.
#[async_trait]
pub trait BrandingWriter: Send + Sync {
    /// Move the title into storage with its original request receipt.
    async fn update_title(&self, title: String, owner: &Shared<DataLease>) -> StorageResult<()>;

    /// Replace the logo MIME and bytes within one mutation.
    async fn update_logo(
        &self,
        mime: String,
        bytes: Vec<u8>,
        owner: &Shared<DataLease>,
    ) -> StorageResult<()>;

    /// Replace the favicon MIME and bytes within one mutation.
    async fn update_favicon(
        &self,
        mime: String,
        bytes: Vec<u8>,
        owner: &Shared<DataLease>,
    ) -> StorageResult<()>;
}
