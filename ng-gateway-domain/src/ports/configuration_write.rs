//! Ordinary configuration writes executed on the installation's durable topology.

use super::{
    channel_restoration::PendingRevision,
    topology::{ChannelInput, ChannelTopologyInput},
};
use crate::{
    domain::{
        commissioning::{
            limits::{Assessed, EditLimits},
            Authority,
        },
        configuration::{
            edit::{Approved, Basis, Review, RuntimeBinding},
            ConfigurationChange,
        },
        control::ControlCapacity,
    },
    error::{NGError, NGResult},
    web::input::RequestOrigin,
};
use async_trait::async_trait;
use ng_gateway_runtime::{
    admission::{ByteBudget, DataLease},
    allocation::Shared,
};
use std::{
    collections::{BTreeMap, BTreeSet},
    io::ErrorKind as StdErrorKind,
};
use tokio_util::sync::CancellationToken;

/// Preview is a draft-only transaction. A publication always requires an existing approval.
pub enum EditPhase {
    Propose {
        authority: Authority,
        basis: Basis,
        limits: EditLimits,
        budget: ByteBudget,
    },
    Confirm(Box<Approved>),
}

impl EditPhase {
    pub fn authority(&self) -> Authority {
        match self {
            Self::Propose { authority, .. } => *authority,
            Self::Confirm(value) => value.authority,
        }
    }
    pub fn basis(&self) -> &Basis {
        match self {
            Self::Propose { basis, .. } => basis,
            Self::Confirm(value) => &value.basis,
        }
    }
}

/// A preview cannot be interpreted as permission to activate a topology.
pub enum Evaluation {
    Reviewed(Assessed<Review>),
    Committed(CommittedConfiguration),
}

/// Inputs the writer rechecks after acquiring the original SQLite fence.
pub struct ConfigurationWrite<'a> {
    /// Complete admitted change.
    pub change: ConfigurationChange,
    pub phase: EditPhase,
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
    /// Move the original request and process stop authority into the durable CAS.
    fn binding(&self, channel: i32, driver: i32) -> NGResult<RuntimeBinding>;
    fn commit_authority(&self) -> ConfigurationCommitAuthority;
    /// Claim the runtime gate for a newly inserted channel without waiting.
    fn claim_channel(&mut self, channel_id: i32) -> NGResult<()>;

    /// Validate one staged channel with its already compiled resources.
    fn validate(&mut self, topology: ChannelTopologyInput, created: bool) -> NGResult<()>;

    /// Recheck the original caller and cancellation before committing.
    fn before_commit(&self) -> NGResult<()>;

    /// Retire the uncommitted validation before rolling back a failed mutation.
    fn discard_validation(&mut self);
}

/// The writer rechecks the original request at admission and immediately before commit.
pub struct ConfigurationCommitAuthority {
    pub request: Shared<dyn RequestOrigin>,
    pub stopping: CancellationToken,
}

impl ConfigurationCommitAuthority {
    pub fn check(&self) -> NGResult<()> {
        self.request.check().map_err(|error| match error.kind() {
            StdErrorKind::TimedOut => NGError::IoError(error),
            _ => NGError::InvalidStateError("configuration coordinator is shutting down".into()),
        })?;
        if self.stopping.is_cancelled() {
            return Err(NGError::InvalidStateError(
                "configuration coordinator is shutting down".into(),
            ));
        }
        Ok(())
    }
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

    /// Project and validate a full configuration for either draft capture or guarded publication.
    async fn evaluate(
        &self,
        input: ConfigurationWrite<'_>,
        runtime: &mut dyn ConfigurationRuntime,
    ) -> NGResult<Evaluation>;
}
