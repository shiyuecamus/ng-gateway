//! Host-authorized observational capability inventory and exact runtime responses.

use crate::{authentication::AuthenticatedPrincipal, domain::configuration::ConfigurationRevision};
use async_trait::async_trait;
use bytes::Bytes;
use ng_gateway_error::NGResult;
use serde::Serialize;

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
    pub platforms: Vec<crate::enums::common::OsType>,
    /// Exact registered request schema.
    pub request_schema: serde_json::Value,
    /// Exact registered response schema.
    pub response_schema: serde_json::Value,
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
/// Admission precedes body allocation and retains the same deadline through dispatch.
#[async_trait]
pub trait CapabilityInvocation: Send {
    /// Complete JSON body boundary of the registered contract.
    fn max_request_bytes(&self) -> usize;
    /// Absolute lifetime including body ingestion and native queues.
    fn deadline(&self) -> std::time::Instant;
    /// Consume once; dropping this admitted intent cancels observation.
    async fn execute(self: Box<Self>, request: Bytes) -> NGResult<CapabilityResult>;
}
/// One host-captured runtime binding for a bounded sequence of observations.
#[async_trait]
pub trait CapabilityBinding: Send + Sync {
    /// Exact installed configuration captured before the first query.
    fn configuration_revision(&self) -> u64;
    /// Recheck runtime, session, deadline and every selected permission before retaining evidence.
    async fn verify(&self) -> NGResult<crate::authentication::AuthorizationDecision>;
    /// Synchronous instance/session/deadline fence for a caller-owned database transaction.
    fn check_runtime(&self) -> NGResult<()>;
    /// Admit a registered operation without changing the captured instance or total deadline.
    async fn admit(&self, capability_id: String) -> NGResult<Box<dyn CapabilityInvocation>>;
}

/// Native response retains operation/byte admission through the last body owner.
pub struct CapabilityResult {
    /// Exact installed configuration that produced the result.
    pub configuration_revision: u64,
    /// UTF-8 JSON matching the registered response contract.
    pub payload: Bytes,
}
/// Sole host authority for observational southward dispatch; controls remain separate.
#[async_trait]
pub trait SouthwardCapabilities: Send + Sync + 'static {
    /// Return contracts currently authorized for this principal.
    async fn inventory(
        &self,
        channel_id: i32,
        principal: AuthenticatedPrincipal,
    ) -> NGResult<CapabilityResult>;
    /// Capture one actual runtime and explicit capability set for a host-owned operation.
    async fn bind(
        &self,
        channel_id: i32,
        capability_ids: Vec<String>,
        expected_revision: ConfigurationRevision,
        principal: AuthenticatedPrincipal,
        deadline: std::time::Instant,
        cancelled: tokio_util::sync::CancellationToken,
    ) -> NGResult<Box<dyn CapabilityBinding>>;
    /// Admit before reading the HTTP body or allocating JSON.
    async fn admit(
        &self,
        channel_id: i32,
        capability_id: String,
        expected_revision: ConfigurationRevision,
        principal: AuthenticatedPrincipal,
    ) -> NGResult<Box<dyn CapabilityInvocation>>;
}
