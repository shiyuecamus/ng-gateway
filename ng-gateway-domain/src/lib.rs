#![forbid(unsafe_code)]
use uuid::Uuid;
pub mod authentication;
pub mod core;
pub mod domain;
pub mod enums;
pub mod error;
pub mod json_bound;
pub mod json_copy;
pub mod lifecycle;
pub mod ports;
pub mod rbac;
pub mod settings;
pub mod web;

use crate::{
    domain::{
        action::{NewAction, UpdateAction},
        app::{ChangeAppStatus, NewApp, UpdateApp},
        app_sub::{AppSubUpdate, NewAppSub},
        channel::{ChangeChannelStatus, ChannelCreation, UpdateChannel},
        device::{ChangeDeviceStatus, NewDevice, UpdateDevice},
        import::ImportedDevicePoints,
        native_artifact::{DriverProbeInfo, NorthwardProbeInfo},
        point::{NewPoint, UpdatePoint},
        resource_alarm::{AppAlarmClock, QuotaAlarmHealth, QuotaAlarmResource},
        resource_quota::{
            northward_app_queue::AppQueueQuotaChangeRequest,
            web_template_transport::WebTemplateQuotaSource, web_tls::WebTlsQuotaSource,
            web_ui_preparation::WebUiQuotaSource, websocket_admission::WebSocketQuotaSource,
            ExtensionStoreQuotaSnapshot,
        },
    },
    error::{rbac::RBACError, NGResult},
    lifecycle::RetirementReport,
    ports::runtime_quotas::QuotaPublicationGrant,
    rbac::{AuthorizationContext, PermRule},
    settings::ExtensionStoreSettings,
    web::input::RequestInput,
};
use async_trait::async_trait;
use http::Method;
use ng_gateway_sdk::supervision::state::ConnectionState;
use std::{io::Result as StdResult, path::Path, sync::Arc, time::Instant};

pub const DEFAULT_ROOT_TREE_ID: i32 = 0;

/// Lifecycle owner for HTTP services, retained before asynchronous activation.
#[async_trait]
pub trait WebServer: Send + Sync + 'static {
    /// Activate once, after the application has retained this owner.
    async fn start(&self) -> NGResult<()>;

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

    /// Drain real work under the application's absolute deadline and confirm database users.
    async fn stop(&self, deadline: Instant) -> RetirementReport;
}

/// Permission checker for validating access rights to API endpoints
///
/// This trait defines the interface for registering and checking permission rules
/// against incoming requests. Implementations of this trait manage authorization
/// rules for different API routes and evaluate whether a request should be allowed.
#[async_trait]
pub trait PermChecker: Send + Sync + 'static {
    /// Registers a permission rule for a specific HTTP method and path
    ///
    /// # Arguments
    /// * `method` - The HTTP method (e.g., "GET", "POST")
    /// * `path` - The API path to protect
    /// * `rule` - The permission rule to apply for authorization checks
    ///
    /// # Returns
    /// * `NGResult<(), RBACError>` - Success if the rule was registered, or an error if registration failed (e.g., duplicate rule)
    async fn register(
        &self,
        method: Method,
        path: String,
        rule: Box<dyn PermRule>,
    ) -> NGResult<(), RBACError>;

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
        context: AuthorizationContext,
    ) -> NGResult<bool, RBACError>;
}

/// Trait for accessing southward channel state and driver-owned capabilities.
#[async_trait]
pub trait SouthwardManager: Send + Sync + 'static {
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
        visitor: &mut dyn FnMut(&str) -> StdResult<()>,
    ) -> StdResult<bool>;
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
pub trait NorthwardManager: Send + Sync + 'static {
    /// Get the connection state for an app.
    ///
    /// Returns `None` if the app is not found in the runtime manager.
    fn get_app_connection_state(&self, app_id: i32) -> Option<Arc<ConnectionState>>;

    /// Sample the one original extension-store owner shared by northward clients.
    fn extension_store_quota(&self) -> NGResult<ExtensionStoreQuotaSnapshot>;

    /// Read the selected alarm monitor state without a mailbox slot or SQLite query.
    fn quota_alarm_health(&self, resource: QuotaAlarmResource) -> QuotaAlarmHealth;

    /// Compare persisted app observations with the exact running alarm sampler.
    fn app_quota_alarm_clock(&self) -> Option<AppAlarmClock>;

    /// Publish a durably committed policy against the exact prior owner and revision.
    /// Authorization and durable settings commit belong to the settings coordinator.
    fn publish_extension_store_quota(
        &self,
        expected_owner: Uuid,
        expected_revision: u64,
        policy: ExtensionStoreSettings,
    ) -> NGResult<u64>;
}

#[async_trait::async_trait]
pub trait ChannelRuntimeCmd: Send + Sync + 'static {
    /// Create a new channel in the gateway
    async fn create_channel(
        &self,
        channel: RequestInput<ChannelCreation>,
    ) -> RequestInput<NGResult<()>>;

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

    /// Commit all devices and their points as one desired topology revision.
    async fn import_device_points(
        &self,
        devices: RequestInput<Vec<ImportedDevicePoints>>,
    ) -> RequestInput<NGResult<()>>;

    /// Reapply exactly the desired revision observed by the operator.
    async fn activate_channel(&self, channel_id: i32, expected_revision: u64) -> NGResult<()>;
}

#[async_trait::async_trait]
pub trait DeviceRuntimeCmd: Send + Sync + 'static {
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
pub trait PointRuntimeCmd: Send + Sync + 'static {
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
pub trait ActionRuntimeCmd: Send + Sync + 'static {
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
pub trait DriverRuntimeCmd: Send + Sync + 'static {
    /// Inspect an uploaded image under the process native image budget.
    async fn probe_driver(&self, file_path: &Path) -> NGResult<DriverProbeInfo>;

    /// Load the immutable artifact recorded in the database, after durable file publication.
    async fn install_driver(&self, driver_id: RequestInput<i32>) -> RequestInput<NGResult<()>>;

    /// Delete under the original received input; mapped images remain resident until exit.
    async fn uninstall_driver(&self, driver_id: RequestInput<i32>) -> RequestInput<NGResult<()>>;
}

#[async_trait::async_trait]
pub trait PluginRuntimeCmd: Send + Sync + 'static {
    /// Inspect an uploaded northward image without an unbudgeted dlopen path.
    async fn probe_plugin(&self, file_path: &Path) -> NGResult<NorthwardProbeInfo>;
    /// Install a new northward plugin from uploaded file path (already stored in controlled dir)
    async fn install_plugin(&self, plugin_id: i32, file_path: &Path) -> NGResult<()>;

    /// Uninstall a northward plugin (if no apps reference it, remove file and DB)
    async fn uninstall_plugin(&self, plugin_id: i32, file_path: &Path) -> NGResult<()>;
}

#[async_trait::async_trait]
pub trait AppRuntimeCmd: Send + Sync + 'static {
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
pub trait AppSubRuntimeCmd: Send + Sync + 'static {
    /// Create a new northward subscription in the gateway
    async fn create_sub(&self, sub: RequestInput<NewAppSub>) -> RequestInput<NGResult<()>>;

    /// Update an existing northward subscription in the gateway
    async fn update_sub(&self, sub: RequestInput<AppSubUpdate>) -> RequestInput<NGResult<()>>;

    /// Delete an existing northward subscription in the gateway
    async fn delete_sub(&self, id: RequestInput<i32>) -> RequestInput<NGResult<()>>;
}
