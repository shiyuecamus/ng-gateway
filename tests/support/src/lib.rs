//! Shared fixtures for first-party Gateway tests.

pub mod control_context;
pub mod identity;
pub mod native_budget;
#[cfg(feature = "sqlite")]
pub mod sqlite;
#[cfg(feature = "sqlite")]
pub mod sqlite_rows;
