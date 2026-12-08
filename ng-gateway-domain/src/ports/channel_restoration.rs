//! Durable configuration revisions staged for channel recovery.

use super::topology::{ChannelInput, ChannelTopologyInput};
use crate::{error::NGResult, lifecycle::StartupContext};
use async_trait::async_trait;
use ng_gateway_runtime::allocation::Buffer;
use tokio_util::sync::CancellationToken;

/// A persisted desired revision whose applied history is retained.
pub struct PendingRevision {
    /// Channel owning the revision.
    pub channel_id: i32,
    /// Exact desired revision staged for restoration.
    pub revision: u64,
}

/// Stage startup recovery and exact-revision reactivation in the installed writer.
#[async_trait]
pub trait ChannelRestoration: Send + Sync {
    /// Commit pending activation before returning the ordered restart work.
    async fn prepare_startup(&self, context: &StartupContext) -> NGResult<Buffer<PendingRevision>>;

    /// Read the channel needed for material preparation before entering the recovery writer.
    async fn material_input(&self, channel_id: i32) -> NGResult<ChannelInput>;

    /// Validate the staged channel and commit its exact activation revision.
    async fn prepare_reactivation(
        &self,
        channel_id: i32,
        expected: u64,
        runtime: &mut dyn ReactivationRuntime,
    ) -> NGResult<()>;
}

/// Runtime validation called at the original points inside the recovery writer.
pub trait ReactivationRuntime: Send {
    /// The original coordinator fence may revoke an unstarted activation write.
    fn stop_signal(&self) -> CancellationToken;
    /// Validate the staged topology and retain the prepared activation.
    fn validate(&mut self, topology: ChannelTopologyInput) -> NGResult<()>;

    /// Retire validation before the writer rolls back a failed recovery.
    fn discard_validation(&mut self);

    /// Recheck the original stop fence after staging the durable transition.
    fn check_stopping(&self) -> NGResult<()>;
}
