//! Errors at the wire and resource boundaries.

/// A malformed value, exhausted quota, or unsupported transport feature.
#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum ProtocolError {
    /// The caller's cancellation checkpoint fenced further construction.
    #[error("protocol operation cancelled")]
    Cancelled,
    /// The caller's absolute deadline checkpoint fenced further construction.
    #[error("protocol operation deadline exceeded")]
    DeadlineExceeded,
    /// The input ended within an element or its enclosing definite length.
    #[error("truncated input at byte {offset}")]
    Truncated { offset: usize },
    /// A tag uses a forbidden or overflowing representation.
    #[error("invalid BER tag at byte {offset}")]
    InvalidTag { offset: usize },
    /// A length is invalid or cannot be represented on this target.
    #[error("invalid BER length at byte {offset}")]
    InvalidLength { offset: usize },
    /// End-of-contents is only permitted inside indefinite constructed values.
    #[error("unexpected end-of-contents at byte {offset}")]
    UnexpectedEndOfContents { offset: usize },
    /// There are unconsumed bytes after the expected element.
    #[error("trailing input at byte {offset}")]
    TrailingData { offset: usize },
    /// A primitive or protocol field has an invalid value.
    #[error("invalid value: {0}")]
    InvalidValue(&'static str),
    /// Configuration cannot establish the requested resource boundary.
    #[error("invalid limit configuration: {0}")]
    InvalidConfiguration(&'static str),
    /// A cumulative or per-message quota was exhausted.
    #[error("{resource} exceeds limit {limit}")]
    LimitExceeded {
        resource: &'static str,
        limit: usize,
    },
    /// Fallible allocation failed after its quota was checked.
    #[error("allocation failed")]
    AllocationFailed,
    /// Processing cannot continue after an earlier error.
    #[error("decoder or writer is poisoned; discard it")]
    Poisoned,
    /// COTP has a valid identifier outside this supported class-0 subset.
    #[error("unsupported COTP TPDU {0:#04x}")]
    UnsupportedTpdu(u8),
    /// A transport frame violates this profile.
    #[error("invalid transport frame: {0}")]
    InvalidTransport(&'static str),
    /// Session syntax or parameter constraints violate X.225.
    #[error("invalid session SPDU: {0}")]
    InvalidSession(&'static str),
    /// This SPDU needs a functional unit outside the supported session subset.
    #[error("unsupported session SPDU {0:#04x}")]
    UnsupportedSpdu(u8),
    /// A recognized feature cannot be fulfilled by the selected session subset.
    #[error("unsupported session feature: {0}")]
    UnsupportedSession(&'static str),
    /// A local service request is not legal in the current session state.
    #[error("invalid session operation: {0}")]
    InvalidSessionState(&'static str),
    /// A presentation or ACSE schema field violates its negotiated syntax.
    #[error("invalid {layer} value: {reason}")]
    InvalidSchema {
        layer: &'static str,
        reason: &'static str,
    },
    /// A valid feature is outside the explicitly implemented association subset.
    #[error("unsupported {layer} feature: {feature}")]
    UnsupportedAssociation {
        layer: &'static str,
        feature: &'static str,
    },
    /// A recognized MMS service or data representation is outside this kernel.
    #[error("unsupported MMS {kind} tag {tag}")]
    UnsupportedMms { kind: &'static str, tag: u32 },
    /// A recognized type has no implemented owned value representation.
    #[error("unsupported MMS value model: {0}")]
    UnsupportedValueModel(&'static str),
    /// A decoded MMS field or service correlation is invalid.
    #[error("invalid MMS value: {0}")]
    InvalidMms(&'static str),
    /// Explicit monotonic input time moved backwards.
    #[error("session time moved backwards")]
    NonMonotonicTime,
    /// The requested deadline cannot be represented without wrapping.
    #[error("session deadline overflow")]
    DeadlineOverflow,
}

impl ProtocolError {
    /// Preserve the original MMS service role and unsupported wire tag in diagnostics.
    pub(crate) const fn unsupported_mms(kind: &'static str, tag: u32) -> Self {
        Self::UnsupportedMms { kind, tag }
    }
}
