//! Authenticated edits from management forms and whole workbooks.
//! A review binds the versions actually read by the editor to the projected result.

use super::{ConfigurationChange, ConfigurationRevision};
use crate::{
    authentication::Permission,
    domain::commissioning::{
        invalid,
        publication::{
            Confirmation, DependencyDigest, IntentDigest, PreviewId, ReviewBinding, ReviewDigest,
        },
        Authority, DraftVersion,
    },
    enums::common::{EntityType, Operation as Access},
    error::NGResult,
};
use ng_gateway_runtime::admission::ByteLease;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use uuid::{NonNilUuid, Uuid};

/// Closing an unsubmitted preview requires the exact issuing form's identities.
/// No change identifier or authority to publish is implied.
#[derive(Debug, Clone, Copy)]
pub struct Discard {
    pub draft_id: NonNilUuid,
    pub preview_id: PreviewId,
    pub request_id: NonNilUuid,
}

/// Versions captured when the editing view loaded. Never replaced on submission.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Basis {
    pub request_id: Uuid,
    pub channels: BTreeMap<i32, ConfigurationRevision>,
}

impl Basis {
    /// No destination may be omitted for an existing configuration.
    pub fn validate(&self, change: &ConfigurationChange) -> NGResult<()> {
        if self.request_id.is_nil()
            || self.channels.len() > 128
            || self.channels.keys().any(|id| *id <= 0)
            || self.channels.is_empty() != matches!(change, ConfigurationChange::CreateChannel(_))
        {
            return Err(invalid(
                "expected the original revision of every edited channel",
            ));
        }
        Ok(())
    }
}

/// Immutable snapshot of the information the operator reviewed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Review {
    pub version: DraftVersion,
    pub preview_id: PreviewId,
    pub digest: ReviewDigest,
    pub expires_ms: i64,
    pub impact: Impact,
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize, Eq, PartialEq)]
#[serde(transparent)]
pub struct EditDigest(pub [u8; 32]);

#[derive(Debug, Clone, Serialize, Deserialize, Eq, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct Impact {
    pub action: Operation,
    pub channels: Vec<Channel>,
    pub controls: u32,
    pub retired_grants: u32,
    pub stale_feedback: u32,
    pub applications: Vec<i32>,
    pub reconnect_channels: Vec<i32>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Eq, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct Channel {
    pub channel_id: i32,
    pub name: String,
    pub expected: Option<ConfigurationRevision>,
    pub applied: Option<ConfigurationRevision>,
    pub target: ConfigurationRevision,
    pub activation: Activation,
    /// Enabled readable targets enrolled in this revision. No observation is implied.
    pub verification_points: u32,
    pub devices: Changes,
    pub points: Changes,
    pub actions: Changes,
}

#[derive(Debug, Default, Clone, Copy, Serialize, Deserialize, Eq, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct Changes {
    pub added: u32,
    pub changed: u32,
    pub removed: u32,
    pub retained: u32,
}

/// An edit cannot enable an online service by implication.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, Eq, PartialEq)]
#[serde(rename_all = "snake_case")]
pub enum Activation {
    Disabled,
    Start,
    Reconnect,
    InSession,
    Removed,
}

/// One permission-scoped configuration action, independent of any device operation.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, Eq, PartialEq)]
#[serde(rename_all = "snake_case")]
pub enum Operation {
    CreateChannel,
    UpdateChannel,
    SetChannelStatus,
    DeleteChannel,
    CreateDevices,
    ImportDevicePoints,
    UpdateDevices,
    SetDeviceStatus,
    DeleteDevices,
    CreatePoints,
    UpdatePoints,
    DeletePoints,
    CreateActions,
    UpdateActions,
    DeleteActions,
}

impl Operation {
    /// Admission to the shared confirmation/readback URL only. Each submission
    /// and receipt also checks its concrete stored resource operation.
    pub fn change_entry() -> Permission {
        Permission::Any(vec![
            Permission::Scope("engineering:publish".into()),
            Self::CreateChannel.permission(),
            Self::UpdateChannel.permission(),
            Self::DeleteChannel.permission(),
            Self::CreateDevices.permission(),
            Self::UpdateDevices.permission(),
            Self::DeleteDevices.permission(),
            Self::CreatePoints.permission(),
            Self::UpdatePoints.permission(),
            Self::DeletePoints.permission(),
            Self::CreateActions.permission(),
            Self::UpdateActions.permission(),
            Self::DeleteActions.permission(),
        ])
    }

    pub fn permission(self) -> Permission {
        let (entity, operation, scope) = match self {
            Self::CreateChannel => (EntityType::Channel, Access::Create, "channel:create"),
            Self::UpdateChannel | Self::SetChannelStatus | Self::ImportDevicePoints => {
                (EntityType::Channel, Access::Write, "channel:write")
            }
            Self::DeleteChannel => (EntityType::Channel, Access::Delete, "channel:delete"),
            Self::CreateDevices => (EntityType::Device, Access::Create, "device:create"),
            Self::UpdateDevices | Self::SetDeviceStatus => {
                (EntityType::Device, Access::Write, "device:write")
            }
            Self::DeleteDevices => (EntityType::Device, Access::Delete, "device:delete"),
            Self::CreatePoints => (EntityType::Point, Access::Create, "point:create"),
            Self::UpdatePoints => (EntityType::Point, Access::Write, "point:write"),
            Self::DeletePoints => (EntityType::Point, Access::Delete, "point:delete"),
            Self::CreateActions => (EntityType::Action, Access::Create, "action:create"),
            Self::UpdateActions => (EntityType::Action, Access::Write, "action:write"),
            Self::DeleteActions => (EntityType::Action, Access::Delete, "action:delete"),
        };
        Permission::operation(entity, operation, scope)
    }
}

impl From<&ConfigurationChange> for Operation {
    fn from(change: &ConfigurationChange) -> Self {
        match change {
            ConfigurationChange::CreateChannel(_) => Self::CreateChannel,
            ConfigurationChange::UpdateChannel(_) => Self::UpdateChannel,
            ConfigurationChange::SetChannelStatus(_) => Self::SetChannelStatus,
            ConfigurationChange::DeleteChannel(_) => Self::DeleteChannel,
            ConfigurationChange::CreateDevices(_) => Self::CreateDevices,
            ConfigurationChange::ImportDevicePoints(_) => Self::ImportDevicePoints,
            ConfigurationChange::UpdateDevices(_) => Self::UpdateDevices,
            ConfigurationChange::SetDeviceStatus(_) => Self::SetDeviceStatus,
            ConfigurationChange::DeleteDevices(_) => Self::DeleteDevices,
            ConfigurationChange::CreatePoints(_) => Self::CreatePoints,
            ConfigurationChange::UpdatePoints(_) => Self::UpdatePoints,
            ConfigurationChange::DeletePoints(_) => Self::DeletePoints,
            ConfigurationChange::CreateActions(_) => Self::CreateActions,
            ConfigurationChange::UpdateActions(_) => Self::UpdateActions,
            ConfigurationChange::DeleteActions(_) => Self::DeleteActions,
        }
    }
}

/// A confirmed proposal retains its already decoded command until the actual writer retires.
pub struct Approved {
    /// Aggregate resident and archived engineering bytes.
    pub max_source_bytes: usize,
    pub authority: Authority,
    pub review: Review,
    pub confirmation: Confirmation,
    pub edit_digest: EditDigest,
    pub intent_digest: IntentDigest,
    pub dependencies: DependencyDigest,
    pub basis: Basis,
    pub storage: ByteLease,
}

impl Review {
    /// Reject a stale or mis-scoped choice before reserving the topology. Checked again in SQL.
    pub fn check(&self, approval: &Confirmation, now_ms: i64) -> NGResult<()> {
        ReviewBinding {
            version: self.version,
            preview: self.preview_id,
            digest: self.digest,
            expires_ms: self.expires_ms,
            reconnect: &self.impact.reconnect_channels,
        }
        .check(approval, now_ms)?;
        Ok(())
    }
}

/// The live binding that will be reviewed again before taking the commit fence.
#[derive(Debug, Clone, Copy, Serialize, PartialEq, Eq)]
pub struct RuntimeBinding {
    pub driver_digest: [u8; 32],
    pub generation: Option<(u64, u64, u64)>,
    pub extend_reads: bool,
}

/// A command stored by the server, never deserialized directly from a client.
#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Intent {
    pub basis: Basis,
    pub change: ConfigurationChange,
}

/// Verified content retrieved under the original account. The credit survives queueing.
pub struct Pending {
    /// Host installation ceiling, captured from local settings.
    pub max_source_bytes: usize,
    pub intent: Intent,
    pub review: Review,
    pub digest: EditDigest,
    pub dependencies: DependencyDigest,
    pub storage: ByteLease,
}

/// The only configuration-change command that may enter the publication queue.
#[derive(Serialize)]
pub struct Submission {
    pub change: ConfigurationChange,
    #[serde(skip)]
    pub approval: Box<Approved>,
}

impl Pending {
    /// Build a single-use write after the original change and preview are matched.
    pub fn approve(
        self,
        authority: Authority,
        confirmation: Confirmation,
        intent_digest: IntentDigest,
        now_ms: i64,
    ) -> NGResult<Submission> {
        self.review.check(&confirmation, now_ms)?;
        Ok(Submission {
            change: self.intent.change,
            approval: Box::new(Approved {
                max_source_bytes: self.max_source_bytes,
                authority,
                confirmation,
                intent_digest,
                basis: self.intent.basis,
                review: self.review,
                edit_digest: self.digest,
                storage: self.storage,
                dependencies: self.dependencies,
            }),
        })
    }
}
