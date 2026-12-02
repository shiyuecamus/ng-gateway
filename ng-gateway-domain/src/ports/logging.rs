use crate::{
    domain::system_settings::{LogLevel, TtlRange},
    error::{NGResult, StorageResult},
    settings::LoggingOutput,
};
use async_trait::async_trait;

/// Manage the original logger installed during host startup.
pub trait HostLogging: Send + Sync {
    /// Read the level before scoped overrides are applied.
    fn baseline(&self) -> LogLevel;

    /// Change the baseline level used by the installed filter.
    fn set_level(&self, level: LogLevel);

    /// Replace the file output of the installed subscriber in place.
    fn reload_output(&self, output: &LoggingOutput) -> NGResult<()>;
}

/// Resources with independent logging overrides.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LogOverrideScope {
    /// Baseline for resources without their own override.
    Global,
    /// One southward channel.
    Channel(i32),
    /// One northward application.
    App(i32),
}

/// Look up resources that can own logging overrides in the installed repository.
#[async_trait]
pub trait ScopedLogTargets: Send + Sync {
    /// Read whether the application exists, preserving errors from its stored record.
    async fn app_exists(&self, id: i32) -> StorageResult<bool>;

    /// Read whether the channel exists, preserving errors from its stored record.
    async fn channel_exists(&self, id: i32) -> StorageResult<bool>;
}

/// Active lease timing exposed by the installed logging control.
pub struct ActiveLogOverride {
    /// Requested level for the scope.
    pub level: LogLevel,
    /// Requested lease duration in milliseconds.
    pub ttl_ms: u64,
    /// Lease expiry as Unix milliseconds.
    pub expires_at_ms: i64,
}

/// Effective settings read from one scope of the original log controller.
pub struct LogScopeState {
    /// Effective level, including fallback to the global level.
    pub effective: LogLevel,
    /// An existing override and its expiry.
    pub active_override: Option<ActiveLogOverride>,
    /// Current TTL policy for new overrides.
    pub ttl: TtlRange,
}

/// Read and change the override leases owned by the installed log controller.
pub trait ScopedLogging: Send + Sync {
    /// Read the selected scope's effective level, active lease, and TTL policy.
    fn scope_state(&self, scope: LogOverrideScope) -> LogScopeState;

    /// Validate the supplied TTL before replacing the existing lease.
    fn set_override(
        &self,
        scope: LogOverrideScope,
        level: LogLevel,
        ttl_ms: Option<u64>,
    ) -> NGResult<()>;

    /// Clear the current override and recompute the scope's effective level.
    fn clear_override(&self, scope: LogOverrideScope);
}
