//! Shared fixtures for first-party Gateway tests.

pub mod control_context;
pub mod identity;
pub mod native_budget;
pub mod native_logging;
#[cfg(unix)]
pub mod peer;
#[cfg(feature = "sqlite")]
pub mod sqlite;
#[cfg(feature = "sqlite")]
pub mod sqlite_rows;
