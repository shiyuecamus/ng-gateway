pub mod authentication;
pub mod cache;
pub mod constants;
pub mod core;
pub mod domain;
pub mod entities;
pub mod enums;
pub mod event;
mod idens;
pub mod initializer;
pub mod rbac;
pub mod settings;
pub mod web;

use crate::{
    cache::NGBaseCache,
    core::metrics::GatewayStatusSnapshot,
    domain::prelude::{
        ChangeAppStatus, NewAction, NewApp, NewAppSub, NewChannel, NewDevice, NewPoint,
        RuntimeSettingKey, UpdateAction, UpdateApp, UpdateAppSub, UpdateChannel, UpdateDevice,
        UpdatePoint,
    },
    entities::prelude::{ChannelModel, DeviceModel},
    enums::common::Status,
    event::NGEvent,
    rbac::PermRule,
    web::PrometheusTextPayload,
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
use ng_gateway_sdk::{northward::NorthwardData, supervision::state::ConnectionState};
use sea_orm::DatabaseConnection;
use settings::Settings;
use std::{path::Path, sync::Arc, time::Duration};
use tokio::sync::broadcast;

// Implement downcast for core system traits
impl_downcast!(sync WebServer);
impl_downcast!(sync DbManager);
impl_downcast!(sync CacheProvider);
impl_downcast!(sync EventBus);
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
    ///
    /// # Returns
    /// An Arc-wrapped instance of the database manager
    async fn init(settings: &Settings) -> NGResult<Arc<Self>, InitContextError>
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

/// Event bus interface for platform-wide event handling.
///
/// Provides publish-subscribe functionality for asynchronous event processing
/// across the platform.
#[async_trait]
pub trait EventBus: DowncastSync + Send + Sync + 'static {
    /// Initializes a new event bus instance.
    ///
    /// # Returns
    /// An Arc-wrapped instance of the event bus
    async fn init(settings: &Settings) -> Arc<Self>
    where
        Self: Sized;

    /// Registers an event handler for a specific event type.
    ///
    /// # Arguments
    /// * `handler` - The function to handle events of type E
    ///
    /// # Type Parameters
    /// * `E` - The event type
    /// * `F` - The handler function type
    async fn register_handler<E, F>(&self, handler: F)
    where
        Self: Sized,
        E: NGEvent + 'static,
        F: FnMut(&E) -> NGResult<()> + Send + Sync + 'static;

    /// Publishes an event to all registered handlers.
    ///
    /// # Arguments
    /// * `event` - The event to publish
    ///
    /// # Returns
    /// The number of handlers that received the event
    async fn publish<E>(&self, event: E) -> NGResult<usize>
    where
        Self: Sized,
        E: NGEvent + 'static;
}

/// Web server interface for HTTP services.
///
/// Manages the platform's HTTP API endpoints and web services.
#[async_trait]
pub trait WebServer: DowncastSync + Send + Sync + 'static {
    /// Initializes the web server.
    ///
    /// # Arguments
    /// * `settings` - The platform configuration settings
    /// * `perm_checker` - The platform's permission checker
    /// * `gateway` - The platform's gateway
    async fn init(
        settings: &Settings,
        perm_checker: Arc<dyn PermChecker>,
        gateway: Arc<dyn Gateway>,
    ) -> NGResult<Arc<Self>, InitContextError>
    where
        Self: Sized;

    /// Gracefully stops the web server.
    async fn stop(&self) -> NGResult<()>;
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
    fn southward_capabilities(&self) -> Arc<dyn domain::capability::SouthwardCapabilities>;
    /// Reviewed source publication uses the sole desired/activation authority.
    fn engineering_publication(
        &self,
    ) -> Arc<dyn domain::engineering_publication::EngineeringPublication>;
    /// Initialize the gateway from settings
    async fn init(
        settings: &Settings,
        db_manager: Arc<dyn DbManager>,
    ) -> NGResult<Arc<Self>, InitContextError>
    where
        Self: Sized;

    /// Expose control admission failures separately from driver connectivity.
    fn control_status(&self) -> domain::control_request::ControlServiceStatus;

    /// Register authenticated intent and return its durable operation identity.
    async fn submit_control(
        &self,
        request: domain::control_request::ControlRequest,
        caller: domain::control_request::ControlCaller,
    ) -> NGResult<domain::control::ControlOperation>;

    /// Read protocol evidence separately from current field observations.
    async fn control_operation(
        &self,
        id: uuid::Uuid,
    ) -> NGResult<Option<domain::control_request::ControlOperationDetails>>;

    /// Request cancellation on the original retained human control, without a new route lookup.
    async fn cancel_control_operation(
        &self,
        id: uuid::Uuid,
        request: domain::control_request::CancelControlRequest,
        principal: authentication::AuthenticatedPrincipal,
    ) -> NGResult<domain::control::ControlOperation>;

    /// Recover this authenticated caller's control registration after a lost response.
    async fn find_control_operation(
        &self,
        principal: String,
        key: String,
    ) -> NGResult<Option<domain::control_request::ControlOperationDetails>>;

    /// Explicit operator verification preserves the original unknown result in history.
    async fn reconcile_control(
        &self,
        id: uuid::Uuid,
        principal: String,
        expected_fingerprint: String,
        reason: String,
        evidence: serde_json::Value,
    ) -> NGResult<domain::control::ControlOperation>;

    /// Stop the gateway
    async fn stop(&self) -> NGResult<()>;

    /// Export Prometheus metrics in text exposition format.
    ///
    /// # Notes
    /// - This method is intentionally synchronous (CPU-only encoding).
    /// - Implementations MUST avoid heavy blocking work here; perform lightweight
    ///   scrape-time refresh only (system/queue, etc.).
    fn export_prometheus_metrics(&self) -> NGResult<PrometheusTextPayload>;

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

    /// Apply runtime tuning changes for northward-related settings.
    async fn apply_northward_runtime_tuning(
        &self,
        changed: &[RuntimeSettingKey],
        queue_capacity: usize,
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
    fn get_channel_runtime_driver_type(&self, channel_id: i32) -> Option<String>;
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

    /// Invoke a plugin-specific control-plane capability on a running app.
    ///
    /// # Latency
    /// This is a low-frequency operation. Implementations MUST NOT use this on
    /// the telemetry hot path.
    ///
    /// # Errors
    /// - Returns `NGError::Error` (or storage equivalent) when no app actor
    ///   exists for `app_id` (the app is not running).
    /// - Any error produced by the plugin is forwarded as `NGError::Error`
    ///   with the plugin's `Display` representation preserved.
    async fn invoke_app_capability(
        &self,
        app_id: i32,
        capability_id: &str,
        request: serde_json::Value,
    ) -> NGResult<serde_json::Value>;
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
    async fn create_channel(&self, channel: NewChannel) -> NGResult<()>;

    /// Update an existing channel in the gateway
    async fn update_channel(&self, channel: UpdateChannel) -> NGResult<()>;

    /// Delete an existing channel in the gateway
    async fn delete_channel(&self, channel_id: i32) -> NGResult<()>;

    /// Change the status of an existing channel in the gateway
    async fn change_channel_status(&self, channel: ChannelModel, status: Status) -> NGResult<()>;

    /// Reapply exactly the desired revision observed by the operator.
    async fn activate_channel(&self, channel_id: i32, expected_revision: u64) -> NGResult<()>;
}

#[async_trait::async_trait]
pub trait DeviceRuntimeCmd: DowncastSync + Send + Sync + 'static {
    /// Batch create devices (DB insert + runtime add with compensation)
    async fn create_devices(&self, devices: Vec<NewDevice>) -> NGResult<()>;

    /// Batch update devices (DB update + runtime replace with compensation)
    async fn update_devices(&self, devices: Vec<UpdateDevice>) -> NGResult<()>;

    /// Batch delete devices (DB delete + runtime remove with compensation)
    async fn delete_devices(&self, ids: Vec<i32>) -> NGResult<()>;

    /// Change the status of an existing device in the gateway
    async fn change_device_status(&self, device: DeviceModel, status: Status) -> NGResult<()>;
}

#[async_trait::async_trait]
pub trait PointRuntimeCmd: DowncastSync + Send + Sync + 'static {
    /// Batch create points (DB insert + runtime update, transactional)
    async fn create_points(&self, points: Vec<NewPoint>) -> NGResult<()>;

    /// Batch update points (DB update + runtime delta, transactional with compensation)
    async fn update_points(&self, points: Vec<UpdatePoint>) -> NGResult<()>;

    /// Batch delete points (DB delete + runtime remove, transactional with compensation)
    async fn delete_points(&self, ids: Vec<i32>) -> NGResult<()>;
}

#[async_trait::async_trait]
pub trait ActionRuntimeCmd: DowncastSync + Send + Sync + 'static {
    /// Batch create actions (DB insert + runtime update, transactional)
    async fn create_actions(&self, actions: Vec<NewAction>) -> NGResult<()>;

    /// Batch update actions (DB update + runtime delta, transactional with compensation)
    async fn update_actions(&self, actions: Vec<UpdateAction>) -> NGResult<()>;

    /// Batch delete actions (DB delete + runtime remove, transactional with compensation)
    async fn delete_actions(&self, ids: Vec<i32>) -> NGResult<()>;
}

#[async_trait::async_trait]
pub trait DriverRuntimeCmd: DowncastSync + Send + Sync + 'static {
    /// Inspect an uploaded image under the process native image budget.
    async fn probe_driver(
        &self,
        file_path: &Path,
    ) -> NGResult<ng_gateway_sdk::southward::probe::DriverProbeInfo>;

    /// Load the immutable artifact recorded in the database, after durable file publication.
    async fn install_driver(&self, driver_id: i32) -> NGResult<()>;

    /// Delete an unreferenced registration transactionally; mapped images remain resident until exit.
    async fn uninstall_driver(&self, driver_id: i32) -> NGResult<()>;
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
    async fn create_app(&self, app: NewApp) -> NGResult<()>;

    /// Update an existing northward app in the gateway
    async fn update_app(&self, app: UpdateApp) -> NGResult<()>;

    /// Delete an existing northward app in the gateway
    async fn delete_app(&self, app_id: i32, expected_revision: String) -> NGResult<()>;

    /// Change the status of an existing northward app in the gateway
    async fn change_app_status(&self, change: ChangeAppStatus) -> NGResult<()>;
}

#[async_trait::async_trait]
pub trait AppSubRuntimeCmd: DowncastSync + Send + Sync + 'static {
    /// Create a new northward subscription in the gateway
    async fn create_sub(&self, sub: NewAppSub) -> NGResult<()>;

    /// Update an existing northward subscription in the gateway
    async fn update_sub(&self, sub: UpdateAppSub) -> NGResult<()>;

    /// Delete an existing northward subscription in the gateway
    async fn delete_sub(&self, id: i32) -> NGResult<()>;
}
