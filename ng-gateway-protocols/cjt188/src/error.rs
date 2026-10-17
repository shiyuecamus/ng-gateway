//! Original native failures without gateway, clock or transport ownership.

/// An original field, shape, resource bound or request lifecycle was rejected.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum Error {
    /// Exact offending native field value.
    #[error("invalid CJ/T188 {field}: {value}")]
    Field { field: &'static str, value: u64 },
    /// Complete required original shape is absent.
    #[error("truncated CJ/T188 {field}: need {needed}, have {available}")]
    Truncated {
        field: &'static str,
        needed: usize,
        available: usize,
    },
    /// Original checksum failed.
    #[error("CJ/T188 checksum mismatch")]
    Checksum,
    /// A configured bound was exceeded before retaining bytes.
    #[error("CJ/T188 {resource} exceeds {limit}")]
    Capacity {
        resource: &'static str,
        limit: usize,
    },
    /// A service or native profile has not been admitted.
    #[error("unsupported CJ/T188 {feature}")]
    Unsupported { feature: &'static str },
    /// Peer supplied its complete original status under the original sequence.
    #[error("CJ/T188 peer status 0x{status:04x}")]
    Rejected { status: u16 },
    /// Caller-provided original time has expired.
    #[error("CJ/T188 original deadline elapsed")]
    Deadline,
}
