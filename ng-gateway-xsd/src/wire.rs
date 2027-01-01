//! Private, single-request host/worker protocol. Only a matching marker and
//! exit status constitute a verdict. Resource exits never carry a verdict.

/// The first argument selects the worker before host CLI or service setup.
pub const MODE: &str = "--iec-xsd-v1";
/// Exact stdout of a completed, valid assessment.
pub const VALID: &[u8] = b"V";
/// Exact stdout of a completed, invalid assessment.
pub const REJECTED: &[u8] = b"R";
/// The instance did not satisfy the selected schema.
pub const INVALID: i32 = 3;
/// A request would have exceeded the worker's live allocation limit.
pub const HEAP: i32 = 80;
/// The native allocator failed within its budget.
pub const NATIVE_MEMORY: i32 = 81;
/// A required diagnostic would exceed the shared output budget.
pub const DIAGNOSTICS: i32 = 82;
/// A request, its pinned schema or a pipe was unusable.
pub const UNAVAILABLE: i32 = 83;
/// Largest admitted raw or normalized document.
pub const MAX_INPUT_BYTES: usize = 64 * 1024 * 1024;
/// Largest live allocation ceiling, in bytes.
pub const MAX_HEAP_BYTES: u64 = 2 * 1024 * 1024 * 1024;
/// Largest combined protocol and diagnostics allowance.
pub const MAX_DIAGNOSTIC_BYTES: usize = 1024 * 1024;
