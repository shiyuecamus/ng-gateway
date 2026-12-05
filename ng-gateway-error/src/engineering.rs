//! Shared error returned when validating or encoding declared engineering evidence.

use serde_json::Error;
/// Invalid declarations cannot become a source capability or runtime certificate.
#[derive(Debug, thiserror::Error)]
pub enum DeclarationError {
    /// One documentary field or immutable-source relationship is invalid.
    #[error("invalid IED declaration: {0}")]
    Invalid(&'static str),
    /// Encoding the complete bounded documentary value failed.
    #[error("IED declaration encoding failed: {0}")]
    Encoding(#[from] Error),
}
