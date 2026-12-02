//! Host authority and admitted lifetime for native and local observations.

use crate::{
    authentication::AuthenticatedPrincipal,
    domain::{capability::CapabilityTarget, configuration::ConfigurationRevision},
    error::NGResult,
};
use async_trait::async_trait;
use bytes::Bytes;
use std::sync::Arc;

/// Server-captured ingress authority, carried without renewing the request lifetime.
#[derive(Clone)]
pub struct Observation {
    /// Principal authenticated by the original host ingress.
    pub principal: AuthenticatedPrincipal,
    /// Monotonic arrival before authentication, repository and body waits.
    pub received_at: std::time::Instant,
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

/// Original authority and admission survive every local or native response consumer.
#[async_trait]
pub trait ObservationPublication: Send + Sync + 'static {
    /// Original work/response admission and absolute lifetime.
    fn context(&self) -> &ng_gateway_sdk::capability::Context;
    /// The original host domain for native jobs, parsing and HTTP output.
    fn host_budget(&self) -> &ng_gateway_runtime::admission::ByteBudget;
    /// Synchronous runtime/session/policy/deadline fence before another publication step.
    fn check(&self) -> NGResult<()>;
    /// Refresh authorization against the actual host authority before a new consumer starts.
    async fn verify(&self) -> NGResult<()>;
    /// Wake a blocked consumer when original authority or lifetime can no longer be used.
    fn revoked(
        self: Arc<Self>,
    ) -> NGResult<ng_gateway_runtime::admission::future::AdmittedFuture<'static, ()>>;
    /// Admit registration in the existing host task registry without renewing authority or lifetime.
    fn spawn_blocking(
        self: Arc<Self>,
        work: ng_gateway_runtime::admission::blocking::BlockingWork,
    ) -> NGResult<ng_gateway_runtime::admission::future::AdmittedFuture<'static, NGResult<()>>>;
}

/// Installed native observations additionally bind an actual configuration revision.
pub trait CapabilityPublication: ObservationPublication {
    /// Exact installed configuration that produced this result.
    fn configuration_revision(&self) -> u64;
}

/// Sealed response retains its original admission and authority through all byte aliases.
pub struct ObservationResponse {
    payload: Bytes,
    publication: Arc<dyn ObservationPublication>,
}
impl ObservationResponse {
    /// Accept only the already admitted reply produced by this exact publication context.
    pub fn new(
        reply: ng_gateway_sdk::capability::Reply,
        publication: Arc<dyn ObservationPublication>,
    ) -> NGResult<Self> {
        publication.check()?;
        let reply = publication.context().retain(reply)?;
        let payload = Bytes::from_owner(PublishedBacking {
            payload: Bytes::from(reply),
            _publication: Arc::clone(&publication),
        });
        Ok(Self {
            payload,
            publication,
        })
    }
    /// Borrow the exact captured authority; callers cannot substitute another publication.
    pub fn publication(&self) -> &Arc<dyn ObservationPublication> {
        &self.publication
    }
}
impl AsRef<[u8]> for ObservationResponse {
    fn as_ref(&self) -> &[u8] {
        &self.payload
    }
}
impl From<ObservationResponse> for Bytes {
    fn from(result: ObservationResponse) -> Self {
        result.payload
    }
}
struct PublishedBacking {
    payload: Bytes,
    _publication: Arc<dyn ObservationPublication>,
}

/// A native result adds its actual installed revision to the same sealed response owner.
pub struct CapabilityResult {
    /// Exact installed configuration that produced the result.
    pub configuration_revision: u64,
    response: ObservationResponse,
}
impl CapabilityResult {
    /// Capture native identity before handing the admitted output to its common consumer owner.
    pub fn new(
        reply: ng_gateway_sdk::capability::Reply,
        publication: Arc<dyn CapabilityPublication>,
    ) -> NGResult<Self> {
        let configuration_revision = publication.configuration_revision();
        Ok(Self {
            configuration_revision,
            response: ObservationResponse::new(reply, publication)?,
        })
    }
    /// Borrow the exact authority retained by this native response.
    pub fn publication(&self) -> &Arc<dyn ObservationPublication> {
        self.response.publication()
    }
}
impl AsRef<[u8]> for CapabilityResult {
    fn as_ref(&self) -> &[u8] {
        self.response.as_ref()
    }
}
impl From<CapabilityResult> for ObservationResponse {
    fn from(result: CapabilityResult) -> Self {
        result.response
    }
}
impl From<CapabilityResult> for Bytes {
    fn from(result: CapabilityResult) -> Self {
        result.response.into()
    }
}
impl AsRef<[u8]> for PublishedBacking {
    fn as_ref(&self) -> &[u8] {
        &self.payload
    }
}
/// Sole host authority for registered channel/app observations; controls remain separate.
#[async_trait]
pub trait Capabilities: Send + Sync + 'static {
    /// Admit local certificate facts without inventing an installed runtime or revision.
    async fn admit_certificate_preview(
        &self,
        observation: Observation,
    ) -> NGResult<Arc<dyn ObservationPublication>>;
    /// Return contracts currently authorized for this principal.
    async fn inventory(
        &self,
        target: CapabilityTarget,
        observation: Observation,
    ) -> NGResult<CapabilityResult>;
    /// Capture one actual runtime and explicit capability set for a host-owned operation.
    async fn bind(
        &self,
        target: CapabilityTarget,
        capability_ids: Vec<String>,
        expected_revision: ConfigurationRevision,
        principal: AuthenticatedPrincipal,
        deadline: std::time::Instant,
        cancelled: tokio_util::sync::CancellationToken,
    ) -> NGResult<Box<dyn CapabilityBinding>>;
    /// Admit before reading the HTTP body or allocating JSON.
    async fn admit(
        &self,
        target: CapabilityTarget,
        capability_id: String,
        expected_revision: ConfigurationRevision,
        observation: Observation,
    ) -> NGResult<Box<dyn CapabilityInvocation>>;
}
