//! Explicit per-application execution scopes. A data subscription alone carries no write authority.

use super::feedback::{Binding, Rule};
use ng_gateway_models::identity::{
    ActionId, AppId, AppRevision, ChannelId, ConfigurationRevision, DeviceId, PointId,
};
use serde::{Deserialize, Serialize};

/// The two independent ID spaces can contain the same numerical ID.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Subject {
    /// Direct point write.
    Point,
    /// Execute the one named action.
    Action,
}

impl Subject {
    /// Stable installation representation.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Point => "point",
            Self::Action => "action",
        }
    }
}

/// A physical control coordinate carries its own discriminator.
/// A read point and a command can legitimately have the same numeric database ID.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ControlObject {
    /// Persisted logical point.
    Point(PointId),
    /// Persisted command or Method.
    Action(ActionId),
}

impl ControlObject {
    /// The raw pair exists only at a storage or protocol projection.
    pub fn coordinate(self) -> (Subject, i32) {
        match self {
            Self::Point(point) => (Subject::Point, point.into()),
            Self::Action(action) => (Subject::Action, action.into()),
        }
    }
}

/// Exact fixed-size application permission compiled into a channel activation.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct Grant {
    /// Stable device.
    pub device_id: DeviceId,
    /// Point or command identity.
    pub target: ControlObject,
    /// Exact consuming application.
    pub app_id: AppId,
    /// Changes of endpoint or app configuration require a fresh grant.
    pub app_revision: AppRevision,
}

/// Operator-selected target and exact installed application revision.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
pub struct Address {
    /// Reviewed channel.
    pub channel_id: ChannelId,
    /// Reviewed device in this channel.
    pub device_id: DeviceId,
    /// Type and identity are indivisible.
    pub target: ControlObject,
}

/// Current subscriptions and explicit grants for one concrete target.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Consumer {
    /// Stable application ID.
    pub id: AppId,
    /// Operator-visible application name.
    pub name: String,
    /// Reviewed application revision.
    pub revision: AppRevision,
    /// A grant never enables data access or starts the application.
    pub granted: bool,
}

/// An immutable view used for readback and compare-and-swap.
#[derive(Debug, Clone, PartialEq)]
pub struct Access {
    /// Target binding.
    pub address: Address,
    /// Currently installed topology.
    pub revision: ConfigurationRevision,
    /// Label of the effective write or action binding.
    pub name: String,
    /// Exact authorized choices for the bound device.
    pub applications: Vec<Consumer>,
    /// Original point identities and rules bound by this confirmation.
    pub feedback: Vec<Binding>,
    /// Invalidating a dependency blocks further controls until explicitly re-confirmed.
    pub feedback_stale: bool,
    /// Review proof over the installed target, app revisions and prior grants.
    pub digest: [u8; 32],
}

/// Replace the complete application set for one reviewed point or action.
#[derive(Debug, Serialize)]
pub struct SetAccess {
    /// Exact target.
    pub address: Address,
    /// Original reviewed identity.
    pub expected: [u8; 32],
    /// Sorted explicit grant set. An empty set revokes every grant.
    pub applications: Vec<AppId>,
    /// Omission preserves all current bindings. An explicit empty list removes them.
    pub feedback: Option<Vec<Rule>>,
    /// Audit explanation supplied by the operator.
    pub reason: String,
}

impl SetAccess {
    /// Maximum explicit grants in a single reviewed replacement.
    pub const MAX_APPLICATIONS: usize = 128;
}
