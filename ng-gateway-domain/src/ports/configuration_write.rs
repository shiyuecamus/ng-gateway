//! Ordinary configuration writes executed on the installation's durable topology.

use super::{
    channel_restoration::PendingRevision,
    topology::{ChannelInput, ChannelTopologyInput},
};
use crate::{
    domain::{configuration::ConfigurationChange, control::ControlCapacity},
    error::NGResult,
};
use async_trait::async_trait;
use ng_gateway_runtime::{admission::DataLease, allocation::Shared};
use std::collections::{BTreeMap, BTreeSet};

/// Inputs the writer rechecks after acquiring the original SQLite fence.
pub struct ConfigurationWrite<'a> {
    /// Complete admitted change.
    pub change: ConfigurationChange,
    /// Channels fenced by the runtime before entering the writer.
    pub original_channels: &'a BTreeSet<i32>,
    /// Durable capacity for the control route mutations in this change.
    pub control_capacity: &'a ControlCapacity,
    /// Original request domain for receiving control authority data.
    pub receiving: &'a Shared<DataLease>,
}

/// The committed footprint that the runtime must activate or retire.
pub struct CommittedConfiguration {
    /// Desired revisions in the same order as validation.
    pub revisions: Vec<PendingRevision>,
    /// Channels deleted by the committed change.
    pub deleted: Vec<i32>,
    /// All channels whose previous ingress must now be revoked.
    pub affected: Vec<i32>,
}

/// Synchronous runtime work at the established points inside the SQLite writer.
pub trait ConfigurationRuntime: Send {
    /// Claim the runtime gate for a newly inserted channel without waiting.
    fn claim_channel(&mut self, channel_id: i32) -> NGResult<()>;

    /// Validate one staged channel with its already compiled resources.
    fn validate(&mut self, topology: ChannelTopologyInput, created: bool) -> NGResult<()>;

    /// Recheck the original caller and cancellation before committing.
    fn before_commit(&self) -> NGResult<()>;

    /// Retire the uncommitted validation before rolling back a failed mutation.
    fn discard_validation(&mut self);
}

/// Resolve and commit ordinary configuration changes on the installed store.
#[async_trait]
pub trait ConfigurationWriter: Send + Sync {
    /// Resolve the current channel footprint before taking runtime gates.
    async fn affected_channels(&self, change: &ConfigurationChange) -> NGResult<BTreeSet<i32>>;

    /// Build the ordered channel inputs for material compilation before opening the writer.
    async fn material_inputs(
        &self,
        change: &ConfigurationChange,
        related: &BTreeSet<i32>,
    ) -> NGResult<BTreeMap<i32, ChannelInput>>;

    /// Commit the whole change, including route fencing and desired revisions.
    async fn commit(
        &self,
        input: ConfigurationWrite<'_>,
        runtime: &mut dyn ConfigurationRuntime,
    ) -> NGResult<CommittedConfiguration>;
}
