//! Definitions of installed observations and their public inventory.

use crate::enums::common::OsType;
use ng_gateway_models::identity::{AppId, AppRevision, ChannelId, ConfigurationRevision};
use serde_json::Value;
pub mod preview;

use serde::Serialize;

/// Exact installed runtime namespace; numeric IDs in different planes never alias.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CapabilityTarget {
    /// One installed southward channel instance.
    Channel(ChannelId),
    /// One installed northward application instance.
    App(AppId),
}

/// Only the revision from the selected runtime namespace may authorize a call.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CapabilityInstallation {
    /// A channel at its selected configuration.
    Channel(ChannelId, ConfigurationRevision),
    /// A northward application at its own revision.
    App(AppId, AppRevision),
}

impl From<CapabilityInstallation> for CapabilityTarget {
    fn from(value: CapabilityInstallation) -> Self {
        match value {
            CapabilityInstallation::Channel(id, _) => Self::Channel(id),
            CapabilityInstallation::App(id, _) => Self::App(id),
        }
    }
}

impl CapabilityInstallation {
    /// Compare the installed revision only after selecting the corresponding resource.
    pub fn matches(self, installed: u64) -> bool {
        match self {
            Self::Channel(_, revision) => u64::from(revision) == installed,
            Self::App(_, revision) => u64::from(revision) == installed,
        }
    }
}

/// Public projection of one static, driver-owned observational contract.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CapabilityDefinition {
    /// Complete identifier with no alias.
    pub id: String,
    /// Host scope enforced before native invocation.
    pub permission_scope: String,
    /// Equivalent canonical resource grant, when the driver explicitly declares one.
    pub resource_permission: Option<CapabilityResourcePermission>,
    /// Actual supported platforms, independently of the current host filter.
    pub platforms: Vec<OsType>,
    /// Exact registered request schema.
    pub request_schema: Value,
    /// Exact registered response schema.
    pub response_schema: Value,
    /// Serialized input boundary.
    pub max_request_bytes: usize,
    /// Encoded response boundary.
    pub max_response_bytes: usize,
    /// Total lifetime, including every host/native queue.
    pub timeout_ms: u64,
    /// Live operations require a ready association.
    pub requires_ready: bool,
}
/// Explicit resource namespace carried by a registered observation contract.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CapabilityResourcePermission {
    pub resource: String,
    pub operation: String,
}
/// Registry belongs to the actual installed runtime, independent of desired/applied status.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CapabilityInventory {
    /// Lossless decimal revision of this exact installed instance.
    pub configuration_revision: String,
    /// Only registered operations authorized for this principal and platform.
    pub definitions: Vec<CapabilityDefinition>,
}
