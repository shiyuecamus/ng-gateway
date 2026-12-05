//! Definitions of installed observations and their public inventory.

use crate::enums::common::OsType;
use serde_json::Value;
pub mod preview;

use serde::Serialize;

/// Exact installed runtime namespace; numeric IDs in different planes never alias.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CapabilityTarget {
    /// One installed southward channel instance.
    Channel(i32),
    /// One installed northward application instance.
    App(i32),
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
