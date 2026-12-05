//! Observe and change bounded resources through their original runtime owners.

use crate::{
    authentication::AuthenticatedSessionLease,
    domain::{
        resource_quota::{
            app_configuration::AppConfigurationQuotaSnapshot,
            auth_admission::AuthAdmissionQuotaSnapshot,
            authorization_policy::AuthorizationPolicyQuotaSnapshot,
            capability_admission::CapabilityAdmissionQuotaSnapshot,
            control_admission::ControlAdmissionQuotaSnapshot,
            engineering_admission::EngineeringAdmissionQuotaSnapshot,
            engineering_publication::{
                EngineeringPublicationQuotaSnapshot, EngineeringPublicationUsage,
            },
            engineering_validator::EngineeringValidatorQuotaSnapshot,
            ethernet_capture::EthernetCaptureQuotaSnapshot,
            login_admission::LoginAdmissionQuotaSnapshot,
            native_libraries::NativeLibraryQuotaSnapshot,
            northward_app_queue::NorthwardAppQueueSnapshot,
            northward_queue::{NorthwardEventQueueLimit, NorthwardEventQueueQuotaSnapshot},
            session_admission::{ActiveSessionQuotaSample, SessionAdmissionQuotaSnapshot},
            southward_configuration::SouthwardConfigurationQuotaSnapshot,
            southward_materials::SouthwardMaterialQuotaSnapshot,
            southward_retained_state::{
                ChannelRetainedStateQuotaSnapshot, SouthwardRetainedStateQuotaSnapshot,
            },
            web_http_ingress::{HttpIngressQuotaSnapshot, QuotaManagementSnapshot},
            web_template_transport::WebTemplateTransportQuotaSnapshot,
            web_template_workbook::WebTemplateWorkbookQuotaSnapshot,
            web_tls::WebTlsQuotaSnapshot,
            web_ui_preparation::WebUiPreparationQuotaSnapshot,
            web_ui_response::WebUiResponseQuotaSnapshot,
            websocket_admission::WebSocketAdmissionQuotaSnapshot,
            websocket_traffic::WebSocketTrafficQuotaSnapshot,
            ExtensionStoreQuotaSnapshot, GatewayQuotaSnapshot, NorthwardEventsQuotaSnapshot,
            ProcessRssObservation, QuotaAmount, QuotaPolicyWitness,
        },
        system_settings::RuntimeSettingKey,
    },
    error::{auth::AuthError, NGResult},
    settings::{
        ControlAdmissionQuotaLimits, ExtensionStoreSettings, NorthwardEventQuotaLimits,
        SouthwardRetainedStateLimits,
    },
    web::input::RequestInput,
};
use async_trait::async_trait;
use ng_gateway_sdk::northward::model::QueuePolicy;
use std::sync::Arc;
use tokio::sync::watch;
use uuid::Uuid;
use watch::Receiver;

/// A captured grant checked again by the actual publisher after the old work drains.
#[derive(Clone)]
pub struct QuotaPublicationGrant {
    session: Arc<AuthenticatedSessionLease>,
    revisions: Receiver<i64>,
    revision: i64,
}

impl QuotaPublicationGrant {
    /// Bind the exact session and current authorization revision to one operation.
    pub fn new(
        session: Arc<AuthenticatedSessionLease>,
        revisions: Receiver<i64>,
        revision: i64,
    ) -> Self {
        Self {
            session,
            revisions,
            revision,
        }
    }

    /// Check the original grant at the file, drain, and owner publication boundaries.
    pub fn check(&self) -> NGResult<()> {
        if self.session.cancellation.is_cancelled() {
            return Err(AuthError::InvalidSession.into());
        }
        if *self.revisions.borrow() != self.revision {
            return Err(AuthError::Forbidden.into());
        }
        Ok(())
    }
}

/// The original authority, request, and selected file identity for runtime publication.
pub struct QuotaApplyContext {
    /// Keep the real request alive through asynchronous drain and publication.
    pub request: RequestInput<()>,
    /// Current authorization must still validate when the owner applies a new policy.
    pub grant: QuotaPublicationGrant,
    /// Exact selected TOML bytes already synchronized by the original writer.
    pub confirmed_source_hash: String,
}

impl QuotaApplyContext {
    /// Fence effects using the original accepted input and the same live grant.
    pub fn check(&self) -> NGResult<()> {
        self.request.check()?;
        self.grant.check()
    }
}

/// Administrative resource policies and observations under the original runtime.
#[async_trait]
pub trait RuntimeQuotas: Send + Sync + 'static {
    /// Read quotas from the installed extension store.
    fn extension_store_quota(&self) -> NGResult<ExtensionStoreQuotaSnapshot>;

    /// Publish a durable policy to the exact installed extension store and revision.
    fn publish_extension_store_quota(
        &self,
        expected_owner: Uuid,
        expected_revision: u64,
        policy: ExtensionStoreSettings,
    ) -> NGResult<u64>;

    /// Sample the original command and RPC event admission and execution owner.
    fn northward_events_quota(&self) -> NorthwardEventsQuotaSnapshot;

    /// Sample physical mailbox slots and cutover revision from the existing processor.
    fn northward_event_queue_quota(&self) -> NorthwardEventQueueQuotaSnapshot;

    /// Bounds and occupancy of the actual app configuration publication owner.
    fn northward_app_configuration_quota(&self) -> AppConfigurationQuotaSnapshot;

    /// Sample retention and mailboxes on the current installed northward application.
    fn northward_app_queue_quota(&self, app_id: i32) -> Option<NorthwardAppQueueSnapshot>;

    /// Confirm the currently installed instance of an exact stored app queue policy.
    fn northward_app_queue_policy_witness(
        &self,
        app_id: i32,
        revision: QuotaAmount,
        desired: QueuePolicy,
    ) -> Option<QuotaPolicyWitness>;

    /// Observe the original shared state and separate staging byte domains.
    fn southward_retained_state_quota(&self) -> SouthwardRetainedStateQuotaSnapshot;

    /// Sample the actual retained bytes of the selected channel's current runtime binding.
    fn channel_retained_state_quota(
        &self,
        channel_id: i32,
    ) -> Option<ChannelRetainedStateQuotaSnapshot>;

    /// Observe the original Southward configuration publication and byte reservations.
    fn southward_configuration_quota(&self) -> NGResult<SouthwardConfigurationQuotaSnapshot>;

    /// Read the original compiler, verifier and immutable material reservations.
    fn southward_materials_quota(&self) -> SouthwardMaterialQuotaSnapshot;

    /// Read the host registry that actually retains Ethernet interface and runtime bytes.
    fn ethernet_capture_quota(&self) -> NGResult<EthernetCaptureQuotaSnapshot>;

    /// Observe the bound Web owner without borrowing the HTTP server lifecycle.
    fn http_ingress_quota(&self) -> Option<HttpIngressQuotaSnapshot>;

    /// Observe original management capacity and TOML admission.
    fn quota_management_usage(&self) -> Option<QuotaManagementSnapshot>;

    /// Read the original WebSocket admission policy and measurements.
    fn websocket_admission_quota(&self) -> Option<WebSocketAdmissionQuotaSnapshot>;

    /// Read the activated WebSocket traffic owner.
    fn websocket_traffic_quota(&self) -> Option<WebSocketTrafficQuotaSnapshot>;

    /// Sample the published static UI and actual retained budget.
    fn web_ui_preparation_quota(&self) -> Option<WebUiPreparationQuotaSnapshot>;

    /// Sample the response policy of the active static UI.
    fn web_ui_response_quota(&self) -> Option<WebUiResponseQuotaSnapshot>;

    /// Observe the installed template policy and original jobs.
    fn web_template_transport_quota(&self) -> Option<WebTemplateTransportQuotaSnapshot>;

    /// Observe the decoder of the same original template service.
    fn web_template_workbook_quota(&self) -> Option<WebTemplateWorkbookQuotaSnapshot>;

    /// Observe the original TLS policy and real application quotas when enabled.
    fn web_tls_quota(&self) -> Option<WebTlsQuotaSnapshot>;

    /// Observe the original host capability count and backing.
    fn capability_admission_quota(&self) -> CapabilityAdmissionQuotaSnapshot;

    /// Read the last actual process RSS sample without triggering system I/O.
    fn process_rss_observation(&self) -> Option<ProcessRssObservation>;

    /// Sample the same original owners for the management API and Prometheus scrape.
    async fn resource_quota_snapshot(&self) -> GatewayQuotaSnapshot;

    /// Observe the actual owner of Web authentication work and native credential slots.
    fn auth_admission_quota(&self) -> AuthAdmissionQuotaSnapshot;

    /// Observe the original login limiter and bounded account table.
    fn login_admission_quota(&self) -> Option<LoginAdmissionQuotaSnapshot>;

    /// Read the original session policy and lease registry when available.
    fn session_admission_quota(&self) -> SessionAdmissionQuotaSnapshot;

    /// Read the real count charged by the SQLite issuance predicate.
    async fn active_session_usage(&self) -> Option<ActiveSessionQuotaSample>;

    /// Observe the actual original authorization graph, capacity and revision.
    fn authorization_policy_quota(&self) -> Option<AuthorizationPolicyQuotaSnapshot>;

    /// Reject a startup auth registry that cannot fit the original process capacity.
    fn validate_auth_admission_capacity(&self, max_pending: usize) -> NGResult<()>;

    /// Observe the original engineering service's actual job, cache and model domain.
    fn engineering_admission_quota(&self) -> NGResult<EngineeringAdmissionQuotaSnapshot>;

    /// Observe the installed limits and denial counters of the original publication writer.
    fn engineering_publication_quota(&self) -> EngineeringPublicationQuotaSnapshot;

    /// Read one actual durable publication count/charge from the original SQLite authority.
    async fn engineering_publication_usage(&self) -> Option<EngineeringPublicationUsage>;

    /// Review the configured validator limits and actual startup readiness.
    fn engineering_validator_quota(&self) -> EngineeringValidatorQuotaSnapshot;

    /// Observe the same retained native library owner used by both directions.
    fn native_library_quota(&self) -> NGResult<NativeLibraryQuotaSnapshot>;

    /// Observe original validation and execution admission without starting a control operation.
    fn control_admission_quota(&self) -> ControlAdmissionQuotaSnapshot;

    /// Check that the original runtime domain can accommodate a control registry expansion.
    fn validate_control_admission_capacity(
        &self,
        limits: ControlAdmissionQuotaLimits,
    ) -> NGResult<()>;

    /// Change original control admission only under the current authorized durable edit.
    async fn publish_control_admission_quota(
        &self,
        expected: QuotaPolicyWitness,
        limits: ControlAdmissionQuotaLimits,
        context: QuotaApplyContext,
    ) -> NGResult<u64>;

    /// Publish actual retained-state thresholds against the original owner version.
    fn publish_southward_retained_state_quota(
        &self,
        expected: QuotaPolicyWitness,
        limits: SouthwardRetainedStateLimits,
    ) -> NGResult<u64>;

    /// Change the original event owner only after the selected policy is durable.
    fn publish_northward_events_quota(
        &self,
        expected_owner: Uuid,
        expected_revision: u64,
        limits: NorthwardEventQuotaLimits,
    ) -> NGResult<u64>;

    /// Apply an authorized durable physical capacity after joining the old work.
    async fn publish_northward_event_queue_quota(
        &self,
        expected: QuotaPolicyWitness,
        limit: NorthwardEventQueueLimit,
        context: QuotaApplyContext,
    ) -> NGResult<u64>;

    /// Apply runtime tuning changes for collector-related settings.
    ///
    /// # Notes
    /// - Settings are already mutated/persisted before this hook is called.
    /// - Implementations should be best-effort and avoid blocking the caller for long periods.
    async fn apply_collector_runtime_tuning(
        &self,
        changed: &[RuntimeSettingKey],
        max_concurrent_collections: usize,
    ) -> NGResult<()>;
}
