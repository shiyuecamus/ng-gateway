//! Point-write outcome categories used by the host and field drivers.

use serde::{Deserialize, Serialize};

/// Stable outcome categories for a point-write request.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
pub enum WritePointErrorKind {
    /// The original write target does not exist.
    NotFound,
    /// The target does not support writing its value.
    NotWritable,
    /// The calling principal has no authority to write this target.
    AccessDenied,
    TypeMismatch,
    OutOfRange,
    /// The target's current configuration cannot admit control.
    InvalidState,
    NotConnected,
    // ===== Queueing/serialization =====
    QueueTimeout,
    /// Rejected before execution because an admission budget is exhausted.
    ResourceExhausted,
    /// Rejected because the payload is invalid or exceeds a single-request limit.
    InvalidRequest,
    // ===== Driver execution =====
    DriverError,
}
