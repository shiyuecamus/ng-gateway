//! Durable restart recovery required before the host can admit control execution.

use crate::error::NGResult;
use async_trait::async_trait;
use chrono::{DateTime, Utc};
use ng_gateway_runtime::{admission::DataLease, allocation::Shared};

/// Control records transitioned in the startup transaction.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct RecoverySummary {
    /// Registered operations cancelled without a physical send grant.
    pub cancelled: u64,
    /// Registered operations whose original deadline has passed.
    pub expired: u64,
    /// Possibly sent operations retaining their physical claims.
    pub indeterminate: u64,
}

/// Start control management from the installed store's durable records.
#[async_trait]
pub trait ControlRecoveryStore: Send + Sync {
    /// Fence unresolved dispatches and retire work that never acquired a send grant.
    async fn recover_after_restart(
        &self,
        now: DateTime<Utc>,
        receiving: &Shared<DataLease>,
    ) -> NGResult<RecoverySummary>;
}
