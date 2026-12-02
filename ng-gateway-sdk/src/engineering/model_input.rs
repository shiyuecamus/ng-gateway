//! Verified model source with exact original bytes and parser bounds.

use super::{DeclarationSource, Original};
use crate::ffi::abi::{NgNsdParseLimits, NgSclParseLimits};

/// The installed host verified this original for its particular parser and provenance.
pub struct ModelInput {
    pub source: Original,
    pub bounds: ModelBounds,
    pub declarations: DeclarationSource,
}

/// Bounds belong to the exact original parser role assigned by the host.
#[derive(Clone, Copy)]
pub enum ModelBounds {
    Scl {
        normalization_limit: usize,
        limits: NgSclParseLimits,
    },
    Nsd(NgNsdParseLimits),
    Mms {
        max_bytes: usize,
    },
}

impl ModelBounds {
    /// The actual host's complete graph allowance for this source role.
    pub fn max_model_bytes(self) -> u64 {
        match self {
            Self::Scl { limits, .. } => limits.max_model_bytes,
            Self::Nsd(limits) => limits.max_bytes,
            Self::Mms { max_bytes } => max_bytes as u64,
        }
    }
}
