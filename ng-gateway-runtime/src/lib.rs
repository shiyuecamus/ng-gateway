//! Shared resource ownership for host adapters and native I/O implementations.
//!
//! Budget ownership migration: construct `ByteBudget::try_new(total_bytes)` and
//! move/clone that canonical owned value. A standard `Arc<ByteBudget>` and the
//! old infallible constructor are removed. Total quota includes the root's
//! measured control; a still-live root has a nonzero baseline. Tests preserving
//! an old payload allowance must explicitly include that control in setup,
//! while real configured production totals are never silently increased.
#![forbid(unsafe_code)]

pub mod admission;
pub mod allocation;
pub mod cancellation;
pub mod cpu;
pub mod execution;
pub mod pulse;

pub mod supervision;
