pub mod authentication;
pub mod cache;
pub mod constants;
pub mod core;
pub mod domain;
pub mod entities;
pub mod enums;
mod idens;
pub mod initializer;
pub mod json_bound;
pub mod json_copy;
pub mod lifecycle;
pub mod rbac;
pub mod settings;
pub mod web;

use crate::{
    cache::NGBaseCache,
    core::metrics::GatewayStatusSnapshot,
    domain::{
        action::{NewAction, UpdateAction},
        app::{ChangeAppStatus, NewApp, UpdateApp},
        app_sub::{NewAppSub, UpdateAppSub},
        channel::{ChangeChannelStatus, NewChannel, UpdateChannel},
        device::{ChangeDeviceStatus, NewDevice, UpdateDevice},
        point::{NewPoint, UpdatePoint},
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
            northward_app_queue::{AppQueueQuotaChangeRequest, NorthwardAppQueueSnapshot},
            northward_queue::{NorthwardEventQueueLimit, NorthwardEventQueueQuotaSnapshot},
            session_admission::{ActiveSessionQuotaSample, SessionAdmissionQuotaSnapshot},
            southward_configuration::SouthwardConfigurationQuotaSnapshot,
            southward_materials::SouthwardMaterialQuotaSnapshot,
            southward_retained_state::{
                ChannelRetainedStateQuotaSnapshot, SouthwardRetainedStateQuotaSnapshot,
            },
            web_http_ingress::{
                HttpIngressQuotaSnapshot, HttpIngressQuotaSource, QuotaManagementSnapshot,
                QuotaManagementSource,
            },
            web_template_transport::{WebTemplateQuotaSource, WebTemplateTransportQuotaSnapshot},
            web_template_workbook::WebTemplateWorkbookQuotaSnapshot,
            web_tls::{WebTlsQuotaSnapshot, WebTlsQuotaSource},
            web_ui_preparation::{WebUiPreparationQuotaSnapshot, WebUiQuotaSource},
            web_ui_response::WebUiResponseQuotaSnapshot,
            websocket_admission::{WebSocketAdmissionQuotaSnapshot, WebSocketQuotaSource},
            websocket_traffic::WebSocketTrafficQuotaSnapshot,
            GatewayQuotaSnapshot, NorthwardEventsQuotaSnapshot, ProcessRssObservation, QuotaAmount,
            QuotaApplyContext, QuotaPolicyWitness, QuotaPublicationGrant,
        },
        system_settings::RuntimeSettingKey,
    },
    rbac::PermRule,
    web::{input::RequestInput, PrometheusTextPayload},
};
use actix_web::http::Method;
use async_trait::async_trait;
use downcast_rs::{impl_downcast, DowncastSync};
use ng_gateway_error::{
    init::InitContextError,
    rbac::RBACError,
    storage::{CacheError, StorageError},
    NGResult,
};
use ng_gateway_runtime::{admission::ByteBudget, allocation::Shared};
use ng_gateway_sdk::{
    northward::{model::QueuePolicy, NorthwardData},
    supervision::state::ConnectionState,
};
use sea_orm::DatabaseConnection;
use settings::{NorthwardEventQuotaLimits, Settings, SouthwardRetainedStateLimits};
use std::{path::Path, sync::Arc, time::Duration};
use tokio::sync::broadcast;
use uuid::Uuid;

// Implement downcast for core system traits
impl_downcast!(sync WebServer);
impl_downcast!(sync DbManager);
impl_downcast!(sync CacheProvider);
impl_downcast!(sync Gateway);
impl_downcast!(sync SouthwardManager);
impl_downcast!(sync NorthwardManager);
impl_downcast!(sync PermChecker);
impl_downcast!(sync ChannelRuntimeCmd);
impl_downcast!(sync DeviceRuntimeCmd);
impl_downcast!(sync PointRuntimeCmd);
impl_downcast!(sync ActionRuntimeCmd);
impl_downcast!(sync DriverRuntimeCmd);
impl_downcast!(sync PluginRuntimeCmd);
impl_downcast!(sync AppRuntimeCmd);
impl_downcast!(sync AppSubRuntimeCmd);

pub const DEFAULT_ROOT_TREE_ID: i32 = 0;

/// Database management interface for the NG Gateway platform.
///
/// This trait defines the core database operations including initialization,
/// connection management, and cleanup.
#[async_trait]
pub trait DbManager: DowncastSync + Send + Sync + 'static {
    /// Initializes the database manager with the provided settings.
    ///
    /// # Arguments
    /// * `settings` - The platform configuration settings
    /// * `original_runtime` - The original process storage admission domain
    ///
    /// # Returns
    /// An Arc-wrapped instance of the database manager
    async fn init(
        settings: &Settings,
        original_runtime: ByteBudget,
    ) -> NGResult<Arc<Self>, InitContextError>
    where
        Self: Sized;

    /// Retrieves a database connection from the connection pool.
    ///
    /// # Returns
    /// A SeaORM database connection or an error if the connection cannot be established
    fn get_connection(&self) -> NGResult<DatabaseConnection, StorageError>;

    /// Gracefully closes all database connections and performs cleanup.
    async fn close(&self) -> NGResult<()>;
}

/// Cache provider interface for distributed caching functionality.
///
/// Manages caching operations across the platform, supporting different
/// cache value types and implementations.
#[async_trait]
pub trait CacheProvider: DowncastSync + Send + Sync + 'static {
    /// Initializes the cache provider with the provided configuration.
    ///
    /// # Arguments
    /// * `settings` - The platform configuration settings
    ///
    /// # Returns
    /// An Arc-wrapped instance of the cache provider
    async fn init(settings: &Settings) -> NGResult<Arc<Self>, InitContextError>
    where
        Self: Sized;

    /// Create a cache instance for a specific value type.
    ///
    /// # Arguments
    /// * `cache_name` - The name of the cache
    /// * `max_capacity` - The maximum capacity of the cache
    /// * `ttl` - The time to live of the cache
    fn create_cache<V>(
        &mut self,
        cache_name: &str,
        max_capacity: Option<u64>,
        ttl: Option<Duration>,
    ) -> NGResult<(), CacheError>
    where
        Self: Sized,
        V: Clone + Send + Sync + 'static;

    /// Retrieves a cache instance for a specific value type.
    ///
    /// # Returns
    /// A type-specific cache implementation wrapped in Arc
    fn get_cache<V>(
        &self,
        cache_name: &str,
    ) -> NGResult<Arc<dyn NGBaseCache<Value = V> + Send + Sync>, CacheError>
    where
        Self: Sized,
        V: Clone + Send + Sync + 'static;
}

/// Lifecycle owner for HTTP services, retained before asynchronous activation.
#[async_trait]
pub trait WebServer: DowncastSync + Send + Sync + 'static {
    /// Validate and construct a prepared owner without asynchronous I/O.
    fn new(
        settings: &Settings,
        perm_checker: Arc<dyn PermChecker>,
        gateway: Arc<dyn Gateway>,
        startup: lifecycle::StartupContext,
        execution: ng_gateway_runtime::execution::RuntimeContext,
    ) -> NGResult<Arc<Self>>
    where
        Self: Sized;

    /// Activate once, after the application has retained this owner.
    async fn start(&self) -> NGResult<()>;

    /// Share the original Web quota observer without sharing the HTTP server itself.
    fn http_ingress_quota_source(&self) -> Option<Shared<dyn HttpIngressQuotaSource>> {
        None
    }

    /// Share the original independent management admission owner after start.
    fn quota_management_source(&self) -> Option<Shared<dyn QuotaManagementSource>> {
        None
    }

    /// Share the original stream owner after the listener has started.
    fn websocket_quota_source(&self) -> Option<Arc<dyn WebSocketQuotaSource>> {
        None
    }

    /// Observe the originally prepared UI without retaining its resource tree.
    fn web_ui_quota_source(&self) -> Option<Arc<dyn WebUiQuotaSource>> {
        None
    }

    /// Share the single installed template service after actual listener activation.
    fn web_template_quota_source(&self) -> Option<Arc<dyn WebTemplateQuotaSource>> {
        None
    }

    /// Share only numerical TLS owner observations after the listener has started.
    fn web_tls_quota_source(&self) -> Option<Arc<dyn WebTlsQuotaSource>> {
        None
    }

    /// Drain real work and separately confirm database users; prior failures remain.
    async fn stop(&self) -> lifecycle::RetirementReport;
}

/// Permission checker for validating access rights to API endpoints
///
/// This trait defines the interface for registering and checking permission rules
/// against incoming requests. Implementations of this trait manage authorization
/// rules for different API routes and evaluate whether a request should be allowed.
#[async_trait]
pub trait PermChecker: DowncastSync + Send + Sync + 'static {
    /// Initializes the permission checker.
    fn init() -> Arc<Self>
    where
        Self: Sized;

    /// Registers a permission rule for a specific HTTP method and path
    ///
    /// # Arguments
    /// * `method` - The HTTP method (e.g., "GET", "POST")
    /// * `path` - The API path to protect
    /// * `rule` - The permission rule to apply for authorization checks
    ///
    /// # Returns
    /// * `NGResult<(), RBACError>` - Success if the rule was registered, or an error if registration failed (e.g., duplicate rule)
    async fn register<R: PermRule + 'static>(
        &self,
        method: Method,
        path: String,
        rule: R,
    ) -> NGResult<(), RBACError>
    where
        Self: Sized;

    /// Checks if a request passes the registered permission rules
    ///
    /// # Arguments
    /// * `method` - The HTTP method (e.g., "GET", "POST")
    /// * `path` - The API path to protect
    /// * `claims` - The claims of the user
    ///
    /// # Returns
    /// * `NGResult<bool>` - True if permission is granted, False if denied,
    ///                      or an error if the check couldn't be performed
    async fn check(
        &self,
        method: &str,
        path: &str,
        context: rbac::AuthorizationContext,
    ) -> NGResult<bool, RBACError>;
}

/// Trait for integrating with NGAppContext
#[async_trait::async_trait]
pub trait Gateway:
    DowncastSync
    + ChannelRuntimeCmd
    + DeviceRuntimeCmd
    + PointRuntimeCmd
    + ActionRuntimeCmd
    + DriverRuntimeCmd
    + PluginRuntimeCmd
    + AppRuntimeCmd
    + AppSubRuntimeCmd
    + Send
    + Sync
    + 'static
{
    /// Shared host authority; transports cannot construct independent authorization caches.
    fn authentication(&self) -> Arc<dyn authentication::AuthenticationAuthority>;
    /// Offline engineering has its own resource/lifetime owner and needs no live driver.
    fn engineering(&self) -> Arc<dyn domain::engineering::Engineering>;
    /// Registered observations share host authorization, admission and lifecycle ownership.
    fn capabilities(&self) -> Arc<dyn domain::capability::Capabilities>;
    /// Reviewed source publication uses the sole desired/activation authority.
    fn engineering_publication(
        &self,
    ) -> Arc<dyn domain::engineering_publication::EngineeringPublication>;
    /// Construct owners without activating collection/topology/background work.
    async fn prepare(
        settings: &Settings,
        db_manager: Arc<dyn DbManager>,
        execution: ng_gateway_runtime::execution::RuntimeContext,
    ) -> NGResult<Arc<Self>, InitContextError>
    where
        Self: Sized;

    /// Activate only after the application retains this exact owner.
    async fn start(self: Arc<Self>, context: lifecycle::StartupContext) -> NGResult<()>;

    /// Reconcile durable quotas only after the original gateway and web owners activate.
    async fn confirm_quota_startup(&self, context: &lifecycle::StartupContext);

    /// Receive control admission diagnostics independently of driver connectivity.
    fn control_status(
        &self,
        input: RequestInput<()>,
    ) -> RequestInput<NGResult<domain::control_request::ControlServiceStatus>>;

    /// Register authenticated intent and return its durable operation identity.
    async fn submit_control(
        &self,
        input: RequestInput<(
            domain::control_request::ControlRequest,
            domain::control_request::ControlCaller,
        )>,
    ) -> RequestInput<NGResult<domain::control::ControlOperation>>;

    /// Read protocol evidence separately from current field observations.
    async fn control_operation(
        &self,
        input: RequestInput<uuid::Uuid>,
    ) -> RequestInput<NGResult<Option<domain::control_request::ControlOperationDetails>>>;

    /// Request cancellation on the original retained human control, without a new route lookup.
    async fn cancel_control_operation(
        &self,
        id: uuid::Uuid,
        request: RequestInput<domain::control_request::CancelControlRequest>,
        principal: authentication::AuthenticatedPrincipal,
    ) -> RequestInput<NGResult<domain::control::ControlOperation>>;

    /// Recover this authenticated caller's control registration after a lost response.
    async fn find_control_operation(
        &self,
        input: RequestInput<(String, String)>,
    ) -> RequestInput<NGResult<Option<domain::control_request::ControlOperationDetails>>>;

    /// Explicit operator verification preserves the original unknown result in history.
    async fn reconcile_control(
        &self,
        id: uuid::Uuid,
        request: RequestInput<domain::control_request::ReconcileControlRequest>,
        principal: authentication::AuthenticatedPrincipal,
    ) -> RequestInput<NGResult<domain::control::ControlOperation>>;

    /// Create a physical authority in the retained authenticated control mutation owner.
    async fn create_control_authority(
        &self,
        request: RequestInput<domain::control_request::CreateControlAuthority>,
        principal: authentication::AuthenticatedPrincipal,
    ) -> RequestInput<NGResult<domain::control::ControlAuthority>>;
    /// Verify exactly the displayed physical-authority revision.
    async fn verify_control_authority(
        &self,
        id: ng_gateway_sdk::control_binding::PhysicalAuthorityId,
        request: RequestInput<domain::control_request::VerifyControlAuthority>,
        principal: authentication::AuthenticatedPrincipal,
    ) -> RequestInput<NGResult<domain::control::ControlAuthority>>;
    /// Invalidate the displayed authority revision without granting a new physical operation.
    async fn invalidate_control_authority(
        &self,
        id: ng_gateway_sdk::control_binding::PhysicalAuthorityId,
        request: RequestInput<domain::control_request::VerifyControlAuthority>,
        principal: authentication::AuthenticatedPrincipal,
    ) -> RequestInput<NGResult<domain::control::ControlAuthority>>;
    /// Publish a bounded route proposal under the original operator request.
    async fn propose_control_route(
        &self,
        id: i32,
        request: RequestInput<domain::control_request::ProposeControlRoute>,
        principal: authentication::AuthenticatedPrincipal,
    ) -> RequestInput<NGResult<domain::control::ControlRouteBinding>>;
    /// Verify the exact route revision through the same real mutation owner.
    async fn verify_control_route(
        &self,
        id: i32,
        request: RequestInput<domain::control_request::VerifyControlAuthority>,
        principal: authentication::AuthenticatedPrincipal,
    ) -> RequestInput<NGResult<domain::control::ControlRouteBinding>>;

    /// Drain under the original process shutdown deadline; never renew it.
    async fn stop(&self, deadline: tokio::time::Instant) -> NGResult<()>;

    /// Export Prometheus metrics in text exposition format.
    ///
    /// Scrape-time resource sampling and encoding must use bounded work.
    async fn export_prometheus_metrics(&self) -> NGResult<PrometheusTextPayload>;

    /// Get a fully-serializable gateway status snapshot for REST/WS consumers.
    ///
    /// # Notes
    /// - This is intentionally part of the public `Gateway` trait so web layers do not need
    ///   to downcast the gateway implementation just to build observability payloads.
    async fn get_snapshot(&self) -> GatewayStatusSnapshot;

    /// Get the southward manager for accessing channel connection states
    fn southward_manager(&self) -> Arc<dyn SouthwardManager>;

    /// Get the northward manager for accessing app connection states
    fn northward_manager(&self) -> Arc<dyn NorthwardManager>;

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

    /// Bind the original active Web quota owner retained by the process startup coordinator.
    fn bind_http_ingress_quota(&self, source: Shared<dyn HttpIngressQuotaSource>) -> NGResult<()>;

    /// Observe the bound Web owner without borrowing the HTTP server lifecycle.
    fn http_ingress_quota(&self) -> Option<HttpIngressQuotaSnapshot>;

    /// Bind the independently actuated quota management owner.
    fn bind_quota_management(&self, source: Shared<dyn QuotaManagementSource>) -> NGResult<()>;

    /// Observe original management capacity and TOML admission.
    fn quota_management_usage(&self) -> Option<QuotaManagementSnapshot>;

    /// Bind the existing WebSocket quota owner after the Web activation.
    fn bind_websocket_quota(&self, source: Arc<dyn WebSocketQuotaSource>) -> NGResult<()>;

    /// Read the original WebSocket admission policy and measurements.
    fn websocket_admission_quota(&self) -> Option<WebSocketAdmissionQuotaSnapshot>;

    /// Read the activated WebSocket traffic owner.
    fn websocket_traffic_quota(&self) -> Option<WebSocketTrafficQuotaSnapshot>;

    /// Bind readback of the original static asset domain after Web activation.
    fn bind_web_ui_quota(&self, source: Arc<dyn WebUiQuotaSource>) -> NGResult<()>;

    /// Sample the published static UI and actual retained budget.
    fn web_ui_preparation_quota(&self) -> Option<WebUiPreparationQuotaSnapshot>;

    /// Sample the response policy of the active static UI.
    fn web_ui_response_quota(&self) -> Option<WebUiResponseQuotaSnapshot>;

    /// Bind the original TLS observer after successful Web activation.
    fn bind_web_tls_quota(&self, source: Arc<dyn WebTlsQuotaSource>) -> NGResult<()>;

    /// Bind the one original template import/export service.
    fn bind_web_template_quota(&self, source: Arc<dyn WebTemplateQuotaSource>) -> NGResult<()>;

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
    async fn resource_quota_snapshot(&self) -> GatewayQuotaSnapshot {
        let (active_sessions, publication_usage) = tokio::join!(
            self.active_session_usage(),
            self.engineering_publication_usage(),
        );
        let mut session_admission = self.session_admission_quota();
        session_admission.active_sessions = active_sessions;
        let mut engineering_publication = self.engineering_publication_quota();
        engineering_publication.storage = publication_usage;
        GatewayQuotaSnapshot {
            process_rss: self.process_rss_observation(),
            extension_store: self.northward_manager().extension_store_quota().ok(),
            northward_events: self.northward_events_quota(),
            northward_event_queue: self.northward_event_queue_quota(),
            northward_app_configuration: self.northward_app_configuration_quota(),
            southward_retained_state: self.southward_retained_state_quota(),
            southward_configuration: self.southward_configuration_quota().ok(),
            southward_materials: self.southward_materials_quota(),
            ethernet_capture: self.ethernet_capture_quota().ok(),
            control_admission: self.control_admission_quota(),
            native_libraries: self.native_library_quota().ok(),
            engineering_admission: self.engineering_admission_quota().ok(),
            engineering_publication,
            engineering_validator: self.engineering_validator_quota(),
            auth_admission: self.auth_admission_quota(),
            http_ingress: self.http_ingress_quota(),
            quota_management: self.quota_management_usage(),
            login_admission: self.login_admission_quota(),
            session_admission,
            authorization_policy: self.authorization_policy_quota(),
            websocket_admission: self.websocket_admission_quota(),
            websocket_traffic: self.websocket_traffic_quota(),
            web_ui_preparation: self.web_ui_preparation_quota(),
            web_ui_response: self.web_ui_response_quota(),
            web_tls: self.web_tls_quota(),
            web_template_transport: self.web_template_transport_quota(),
            web_template_workbook: self.web_template_workbook_quota(),
            capability_admission: self.capability_admission_quota(),
        }
    }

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
        limits: settings::ControlAdmissionQuotaLimits,
    ) -> NGResult<()>;

    /// Change original control admission only under the current authorized durable edit.
    async fn publish_control_admission_quota(
        &self,
        expected: QuotaPolicyWitness,
        limits: settings::ControlAdmissionQuotaLimits,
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

    /// Get the realtime monitor hub for accessing device connection states
    fn realtime_monitor_hub(&self) -> Arc<dyn RealtimeMonitorHub>;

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

/// Trait for accessing southward channel state and driver-owned capabilities.
#[async_trait]
pub trait SouthwardManager: DowncastSync + Send + Sync + 'static {
    /// Get the connection state for a channel
    ///
    /// Returns `None` if the channel is not found in the runtime manager.
    fn get_channel_connection_state(&self, channel_id: i32) -> Option<Arc<ConnectionState>>;

    /// Protocol type of the currently installed runtime, which may differ from desired config.
    ///
    /// Invokes `visitor` at most once, synchronously while the runtime retains the string.
    /// The borrow is valid only during that callback. Returns `Ok(false)` without invoking
    /// the visitor when the channel is absent; otherwise propagates its error or returns true.
    fn visit_channel_runtime_driver_type(
        &self,
        channel_id: i32,
        visitor: &mut dyn FnMut(&str) -> std::io::Result<()>,
    ) -> std::io::Result<bool>;
}

/// Trait for accessing northward app connection states and capabilities.
///
/// # Why a trait method for capability invocation?
/// Plugins may expose plugin-specific control-plane operations (snapshots,
/// runtime introspection, export endpoints) via the SDK
/// `Plugin::invoke_capability` JSON-RPC surface. Surfacing this through the
/// northward manager trait keeps the web/API layer free of any concrete
/// runtime types (no `downcast_arc::<NGNorthwardManager>`), preserving the
/// gateway's pluggable architecture and testability.
#[async_trait]
pub trait NorthwardManager: DowncastSync + Send + Sync + 'static {
    /// Get the connection state for an app.
    ///
    /// Returns `None` if the app is not found in the runtime manager.
    fn get_app_connection_state(&self, app_id: i32) -> Option<Arc<ConnectionState>>;

    /// Sample the one original extension-store owner shared by northward clients.
    fn extension_store_quota(
        &self,
    ) -> NGResult<domain::resource_quota::ExtensionStoreQuotaSnapshot>;

    /// Read the selected alarm monitor state without a mailbox slot or SQLite query.
    fn quota_alarm_health(
        &self,
        resource: domain::resource_alarm::QuotaAlarmResource,
    ) -> domain::resource_alarm::QuotaAlarmHealth;

    /// Compare persisted app observations with the exact running alarm sampler.
    fn app_quota_alarm_clock(&self) -> Option<domain::resource_alarm::AppAlarmClock>;

    /// Publish a durably committed policy against the exact prior owner and revision.
    /// Authorization and durable settings commit belong to the settings coordinator.
    fn publish_extension_store_quota(
        &self,
        expected_owner: uuid::Uuid,
        expected_revision: u64,
        policy: settings::ExtensionStoreSettings,
    ) -> NGResult<u64>;
}

/// Trait for accessing realtime monitor hub
pub trait RealtimeMonitorHub: DowncastSync + Send + Sync + 'static {
    /// Subscribe to realtime data for a specific device
    fn subscribe(&self, device_id: i32) -> broadcast::Receiver<Arc<NorthwardData>>;
    /// Broadcast realtime data for a specific device
    fn broadcast(&self, data: &Arc<NorthwardData>);
}

#[async_trait::async_trait]
pub trait ChannelRuntimeCmd: DowncastSync + Send + Sync + 'static {
    /// Create a new channel in the gateway
    async fn create_channel(&self, channel: RequestInput<NewChannel>)
        -> RequestInput<NGResult<()>>;

    /// Update an existing channel in the gateway
    async fn update_channel(
        &self,
        channel: RequestInput<UpdateChannel>,
    ) -> RequestInput<NGResult<()>>;

    /// Delete an existing channel in the gateway
    async fn delete_channel(&self, channel_id: RequestInput<i32>) -> RequestInput<NGResult<()>>;

    /// Change the status of an existing channel in the gateway
    async fn change_channel_status(
        &self,
        channel: RequestInput<ChangeChannelStatus>,
    ) -> RequestInput<NGResult<()>>;

    /// Reapply exactly the desired revision observed by the operator.
    async fn activate_channel(&self, channel_id: i32, expected_revision: u64) -> NGResult<()>;
}

#[async_trait::async_trait]
pub trait DeviceRuntimeCmd: DowncastSync + Send + Sync + 'static {
    /// Batch create devices (DB insert + runtime add with compensation)
    async fn create_devices(
        &self,
        devices: RequestInput<Vec<NewDevice>>,
    ) -> RequestInput<NGResult<()>>;

    /// Batch update devices (DB update + runtime replace with compensation)
    async fn update_devices(
        &self,
        devices: RequestInput<Vec<UpdateDevice>>,
    ) -> RequestInput<NGResult<()>>;

    /// Batch delete devices (DB delete + runtime remove with compensation)
    async fn delete_devices(&self, ids: RequestInput<Vec<i32>>) -> RequestInput<NGResult<()>>;

    /// Change the status of an existing device in the gateway
    async fn change_device_status(
        &self,
        device: RequestInput<ChangeDeviceStatus>,
    ) -> RequestInput<NGResult<()>>;
}

#[async_trait::async_trait]
pub trait PointRuntimeCmd: DowncastSync + Send + Sync + 'static {
    /// Batch create points (DB insert + runtime update, transactional)
    async fn create_points(
        &self,
        points: RequestInput<Vec<NewPoint>>,
    ) -> RequestInput<NGResult<()>>;

    /// Batch update points (DB update + runtime delta, transactional with compensation)
    async fn update_points(
        &self,
        points: RequestInput<Vec<UpdatePoint>>,
    ) -> RequestInput<NGResult<()>>;

    /// Batch delete points (DB delete + runtime remove, transactional with compensation)
    async fn delete_points(&self, ids: RequestInput<Vec<i32>>) -> RequestInput<NGResult<()>>;
}

#[async_trait::async_trait]
pub trait ActionRuntimeCmd: DowncastSync + Send + Sync + 'static {
    /// Batch create actions (DB insert + runtime update, transactional)
    async fn create_actions(
        &self,
        actions: RequestInput<Vec<NewAction>>,
    ) -> RequestInput<NGResult<()>>;

    /// Batch update actions (DB update + runtime delta, transactional with compensation)
    async fn update_actions(
        &self,
        actions: RequestInput<Vec<UpdateAction>>,
    ) -> RequestInput<NGResult<()>>;

    /// Batch delete actions (DB delete + runtime remove, transactional with compensation)
    async fn delete_actions(&self, ids: RequestInput<Vec<i32>>) -> RequestInput<NGResult<()>>;
}

#[async_trait::async_trait]
pub trait DriverRuntimeCmd: DowncastSync + Send + Sync + 'static {
    /// Inspect an uploaded image under the process native image budget.
    async fn probe_driver(
        &self,
        file_path: &Path,
    ) -> NGResult<ng_gateway_sdk::southward::probe::DriverProbeInfo>;

    /// Load the immutable artifact recorded in the database, after durable file publication.
    async fn install_driver(&self, driver_id: RequestInput<i32>) -> RequestInput<NGResult<()>>;

    /// Delete under the original received input; mapped images remain resident until exit.
    async fn uninstall_driver(&self, driver_id: RequestInput<i32>) -> RequestInput<NGResult<()>>;
}

#[async_trait::async_trait]
pub trait PluginRuntimeCmd: DowncastSync + Send + Sync + 'static {
    /// Inspect an uploaded northward image without an unbudgeted dlopen path.
    async fn probe_plugin(
        &self,
        file_path: &Path,
    ) -> NGResult<ng_gateway_sdk::northward::probe::NorthwardProbeInfo>;
    /// Install a new northward plugin from uploaded file path (already stored in controlled dir)
    async fn install_plugin(&self, plugin_id: i32, file_path: &Path) -> NGResult<()>;

    /// Uninstall a northward plugin (if no apps reference it, remove file and DB)
    async fn uninstall_plugin(&self, plugin_id: i32, file_path: &Path) -> NGResult<()>;
}

#[async_trait::async_trait]
pub trait AppRuntimeCmd: DowncastSync + Send + Sync + 'static {
    /// Create a new northward app in the gateway
    async fn create_app(
        &self,
        app: RequestInput<NewApp>,
        initial_policy_authority: Option<QuotaPublicationGrant>,
    ) -> RequestInput<NGResult<()>>;

    /// Update an existing northward app in the gateway
    async fn update_app(&self, app: RequestInput<UpdateApp>) -> RequestInput<NGResult<()>>;

    /// Publish and journal a typed scoped queue change using the original app owner.
    async fn change_app_queue_quota(
        &self,
        app_id: i32,
        actor_id: i32,
        request: RequestInput<AppQueueQuotaChangeRequest>,
        grant: QuotaPublicationGrant,
    ) -> RequestInput<NGResult<()>>;

    /// Delete an existing northward app in the gateway
    async fn delete_app(&self, request: RequestInput<(i32, String)>) -> RequestInput<NGResult<()>>;

    /// Change the status of an existing northward app in the gateway
    async fn change_app_status(
        &self,
        change: RequestInput<ChangeAppStatus>,
    ) -> RequestInput<NGResult<()>>;
}

#[async_trait::async_trait]
pub trait AppSubRuntimeCmd: DowncastSync + Send + Sync + 'static {
    /// Create a new northward subscription in the gateway
    async fn create_sub(&self, sub: RequestInput<NewAppSub>) -> RequestInput<NGResult<()>>;

    /// Update an existing northward subscription in the gateway
    async fn update_sub(&self, sub: RequestInput<UpdateAppSub>) -> RequestInput<NGResult<()>>;

    /// Delete an existing northward subscription in the gateway
    async fn delete_sub(&self, id: RequestInput<i32>) -> RequestInput<NGResult<()>>;
}
