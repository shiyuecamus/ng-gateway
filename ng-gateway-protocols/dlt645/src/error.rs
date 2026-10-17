//! Native failures preserve wire facts without transport or gateway dependencies.

/// A rejected original field, resource bound or peer response.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum Error {
    /// A structural or semantic field has an invalid original value.
    #[error("invalid DL/T645 {field}: {value}")]
    Field { field: &'static str, value: u64 },
    /// Complete input cannot meet the required original shape.
    #[error("truncated DL/T645 {field}: need {needed}, have {available}")]
    Truncated {
        field: &'static str,
        needed: usize,
        available: usize,
    },
    /// A resource budget was exceeded before retaining or emitting bytes.
    #[error("DL/T645 {resource} exceeds {limit}")]
    Capacity {
        resource: &'static str,
        limit: usize,
    },
    /// The original checksum is invalid.
    #[error("DL/T645 checksum mismatch")]
    Checksum,
    /// The actual error information word is a bit mask, not an invented enumeration.
    #[error("DL/T645 peer error information word 0x{raw:02x}")]
    Exception { raw: u8 },
    /// Caller-provided original time has expired.
    #[error("DL/T645 original deadline elapsed")]
    Deadline,
    /// A version-specific service is outside the admitted implementation.
    #[error("unsupported DL/T645 {service}")]
    Unsupported { service: &'static str },
}
