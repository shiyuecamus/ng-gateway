//! Original application activation witnesses shared by actual component owners.

use ng_gateway_error::{lifecycle::StartupInterrupted, NGResult};
use ng_gateway_runtime::cancellation::Cancellation;
use std::time::Instant;

/// Activation cannot create a fresh cancellation source or extend its deadline.
#[derive(Clone)]
pub struct StartupContext {
    /// The original process startup deadline, created once before activation.
    pub deadline: Instant,
    /// Canonical runtime cancellation, shared with the process owner.
    pub cancellation: Cancellation,
}

impl StartupContext {
    /// Check admission and publication against the same original witnesses.
    pub fn check(&self) -> NGResult<()> {
        if self.cancellation.is_cancelled() {
            return Err(StartupInterrupted::Cancelled.into());
        }
        if Instant::now() >= self.deadline {
            return Err(StartupInterrupted::Deadline {
                deadline: self.deadline,
            }
            .into());
        }
        Ok(())
    }
}

/// Confirmation concerns database users, independently of historical work errors.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum DatabaseUse {
    /// Real listener/request and stream owners cannot access the database again.
    Retired,
    /// A real database user has not confirmed retirement.
    Unconfirmed,
}

/// Cleanup can preserve a prior error after its database users have truly exited.
pub struct RetirementReport {
    /// Original component failure remains a failure on every repeated wait.
    pub result: NGResult<()>,
    /// This witness never follows merely from an error or a cancellation request.
    pub database_use: DatabaseUse,
}

impl From<NGResult<()>> for RetirementReport {
    fn from(result: NGResult<()>) -> Self {
        let database_use = if result.is_ok() {
            DatabaseUse::Retired
        } else {
            DatabaseUse::Unconfirmed
        };
        Self {
            result,
            database_use,
        }
    }
}
