//! Protocol-native failures. Runtime and business errors belong in the adapter.

/// A rejected wire field or bounded native operation.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum Error {
    /// A native address failed syntax or range qualification.
    #[error("invalid S7 address: {0}")]
    Address(String),
    /// The wire value is invalid rather than silently rounded or truncated.
    #[error("invalid S7 value: {0}")]
    Value(&'static str),
    /// Preserve even vendor-specific header rejection codes.
    #[error("S7 peer rejected request: 0x{code:04x}")]
    Rejected {
        /// Original header error word.
        code: u16,
    },
    /// Complete objects must not be confused with a stream needing more bytes.
    #[error("truncated {field}: need {needed}, have {available}")]
    Truncated {
        /// Native object or field.
        field: &'static str,
        /// Bytes needed for this object.
        needed: usize,
        /// Bytes in this object, excluding any following frame.
        available: usize,
    },
    /// Preserve the offending native field rather than inventing a peer default.
    #[error("invalid S7 {field}: {value}")]
    Field {
        /// Protocol field name.
        field: &'static str,
        /// Raw native value.
        value: u64,
    },
    /// Native range checks happen before allocation or transmission.
    #[error("S7 {resource} exceeds its limit {limit}")]
    Capacity {
        /// Bounded owner.
        resource: &'static str,
        /// Its explicit limit.
        limit: usize,
    },
    /// A recognized service is outside the exact admitted implementation profile.
    #[error("unsupported S7 {field}: {value}")]
    Unsupported {
        /// Protocol feature.
        field: &'static str,
        /// Original value.
        value: u64,
    },
    /// Raw TSAP syntax must not masquerade as an invalid rack or slot.
    #[error("invalid TSAP syntax")]
    Tsap,
    /// Original monotonic deadlines cannot be extended by subsequent fragments.
    #[error("S7 {operation} deadline elapsed")]
    Deadline {
        /// The owner whose original deadline expired.
        operation: &'static str,
    },
    /// A failed native owner cannot be silently restarted on the same association.
    #[error("S7 {owner} has failed")]
    Failed {
        /// Protocol owner.
        owner: &'static str,
    },
}
