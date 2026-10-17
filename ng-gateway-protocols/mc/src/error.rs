//! Original native MC failures; runtime and gateway failures stay in the adapter.

/// Rejected native fields and explicit resource bounds.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum Error {
    /// A complete native object is shorter than its required declared shape.
    #[error("truncated MC {field}: need {needed}, have {available}")]
    Truncated {
        field: &'static str,
        needed: usize,
        available: usize,
    },
    /// Original offending field value is retained.
    #[error("invalid MC {field}: {value}")]
    Field { field: &'static str, value: u64 },
    /// Resource limits are checked before allocating or emitting bytes.
    #[error("MC {resource} exceeds {limit}")]
    Capacity {
        resource: &'static str,
        limit: usize,
    },
    /// Native syntax or a declared implementation profile is unsupported.
    #[error("unsupported MC {feature}")]
    Unsupported { feature: &'static str },
    /// Original end code and optional legacy abnormal code are distinct facts.
    #[error("MC end code 0x{code:04x}, abnormal {abnormal:?}")]
    Rejected { code: u16, abnormal: Option<u8> },
    /// One original association/deadline owns the work.
    #[error("MC {operation} deadline elapsed")]
    Deadline { operation: &'static str },
}
