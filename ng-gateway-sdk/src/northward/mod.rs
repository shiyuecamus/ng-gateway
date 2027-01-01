use broadcast::Receiver as BroadcastReceiver;
use bytes::Bytes;
use oneshot::{Receiver as OneshotReceiver, Sender};
use serde_json::Value;
use watch::Receiver;
pub mod envelope;
pub mod event_ingress;
pub mod extension;
pub mod log;
pub mod model;
pub mod opcua_server;
pub mod runtime_api;
pub mod supervised;
pub mod types;

use crate::{
    admission::{ByteBudget, DataLease},
    allocation::Shared,
    capability::{Context, Definition, Reply},
    delivery::{DeliveryRequest, DeliveryTicket},
    error::{NorthwardError, NorthwardResult},
    installation::InstallationRoot,
    northward::{
        event_ingress::NorthwardEventSender, extension::ExtensionStore, types::TargetType,
    },
    retry::RetryPolicy,
    supervision::{
        observer::{NoopObserverFactory, ObserverFactory},
        state::ConnectionState,
    },
};

use async_trait::async_trait;
use downcast_rs::{impl_downcast, DowncastSync};
use model::{
    AlarmData, AttributeData, ClientRpcResponse, Command, DeviceConnectedData,
    DeviceDisconnectedData, ServerRpcResponse, TelemetryData, WritePoint, WritePointResponse,
};
use ng_gateway_models::broker::{BrokerPosition, BrokerRecord, IngressReceipt, Refusal};
use ng_gateway_plugin_wire::envelope::EnvelopeKind;
use runtime_api::NorthwardRuntimeApi;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{fmt::Debug, sync::Arc};
use tokio::sync::{broadcast, oneshot, watch};

/// Initialization context for northward plugins
///
/// This context provides plugins with necessary dependencies during initialization:
/// - **ExtensionManager**: For persistent plugin-specific data (e.g., provision credentials)
/// - **App ID**: For logging and metrics
/// - **App Name**: For identification
/// - **Config**: Plugin-specific configuration
/// - **Events Channel**: Channel for sending business events (RPC, Command, Attribute)
/// - **Retry Policy**: Retry policy for connection management
///
/// # Design Philosophy
/// - Aligned with southbound Driver initialization pattern
/// - Provides clean dependency injection
/// - Extensible for future requirements (e.g., metrics, event bus)
///
/// # Example
/// ```ignore
/// async fn init(&mut self, ctx: NorthwardInitContext) -> NorthwardResult<()> {
///     // Downcast config to plugin-specific type
///     let config = ctx.config.downcast_arc::<MyPluginConfig>()?;
///
///     // Check for existing credentials
///     if let Some(creds) = ctx.extension_store.get("provision_credentials").await? {
///         // Use existing credentials
///     } else {
///         // Perform provision and store credentials
///         ctx.extension_store.set("provision_credentials", &creds).await?;
///     }
///
///     // Use retry policy for connection management
///     let supervisor = MySupervisor::new(config, ctx.retry_policy, ctx.events_tx);
///     supervisor.run().await?;
///
///     Ok(())
/// }
/// ```
#[derive(Clone)]
pub struct NorthwardInitContext {
    /// Installed filesystem root supplied by the host creating this native instance.
    pub installation_root: InstallationRoot,
    /// Exact original process domain for actual actor output and runtime storage.
    pub allocation_budget: ByteBudget,
    /// Extension store for plugin-specific persistent data (host-owned storage).
    pub extension_store: Arc<dyn ExtensionStore>,
    /// App ID for logging and metrics
    pub app_id: i32,
    /// App name for identification
    pub app_name: String,
    /// Plugin-specific configuration
    pub config: Arc<dyn PluginConfig>,
    /// In-process ingress for business events and optional durable control receipts.
    pub events_tx: NorthwardEventSender,
    /// Read-only runtime API for high-throughput encoding paths.
    ///
    /// Plugins should treat this as a stable interface and avoid depending on
    /// gateway core internal data structures.
    pub runtime: Arc<dyn NorthwardRuntimeApi>,
    /// Retry policy for connection management with exponential backoff
    pub retry_policy: RetryPolicy,
    /// Host-provided supervision observer factory (low-frequency control plane).
    pub observer_factory: Arc<dyn ObserverFactory>,
}

impl NorthwardInitContext {
    /// Attach a disabled/no-op observer configuration.
    ///
    /// This is intended for tests and offline tools that do not run inside the gateway host.
    pub fn with_noop_observer(mut self) -> Self {
        self.observer_factory = Arc::new(NoopObserverFactory);
        self
    }
}

/// Define and export a northward plugin factory and metadata for dynamic loading.
///
/// This macro generates the required C ABI symbols so the gateway can perform
/// version/ABI gating and retrieve static metadata bytes with zero allocations.
///
/// It supports an optional `channel_capacity` argument (default: 1024) to configure
/// the backpressure buffer size for the plugin's internal actor loop.
///
/// Usage example in an external northward plugin crate:
///
/// ```ignore
/// use ng_gateway_sdk::{NorthwardPluginFactory, ui_schema::PluginConfigSchemas, ng_northward_factory};
///
/// fn build_metadata() -> PluginConfigSchemas { /* ... */ }
///
/// pub struct MyFactory;
/// impl NorthwardPluginFactory for MyFactory { /* ... */ }
///
/// // Standard usage (default buffer = 1024)
/// ng_plugin_factory!(
///     name = "ThingsBoard",
///     description = "ThingsBoard northbound adapter",
///     plugin_type = "thingsboard",
///     component = MyConnector,
///     metadata_fn = build_metadata
/// );
///
/// // High-throughput usage (custom buffer)
/// ng_plugin_factory!(
///     name = "Kafka",
///     plugin_type = "kafka",
///     component = MyConnector,
///     metadata_fn = build_metadata,
///     channel_capacity = 10000
/// );
/// ```
#[macro_export]
macro_rules! ng_plugin_factory {
    // Final form (component + model_convert): with description.
    (name = $name:expr, description = $description:expr, plugin_type = $plugin_type:expr, component = $component:ty, metadata_fn = $metadata_fn:path, model_convert = $model_convert:ty $(, channel_capacity = $cap:expr)? $(,)?) => {
        // Generated, per-library factory to avoid exposing generic extension points.
        struct __NgComponentPluginFactory {
            model_convert: $model_convert,
        }

        impl ::core::default::Default for __NgComponentPluginFactory {
            fn default() -> Self {
                Self {
                    model_convert: <$model_convert as ::core::default::Default>::default(),
                }
            }
        }

        #[::async_trait::async_trait]
        impl $crate::northward::PluginFactory for __NgComponentPluginFactory {
            fn capabilities(&self) -> &'static [$crate::capability::Definition] {
                <$component as $crate::supervision::protocol::Connector>::plugin_capabilities()
            }
            async fn create_plugin(
                &self,
                ctx: $crate::northward::NorthwardInitContext,
            ) -> $crate::error::NorthwardResult<$crate::allocation::Shared<dyn $crate::northward::Plugin>> {
                let output = $crate::allocation::PreparedShared::<$crate::northward::supervised::SupervisedPlugin<$component>>::try_new(&ctx.allocation_budget)
                    .map_err(|error| $crate::error::NorthwardError::RuntimeError { reason: format!("plugin output admission refused: {error}") })?;
                // Compile-time contract checks (clear error messages for implementers).
                fn __assert_handle_is_northward_handle<H: $crate::northward::supervised::NorthwardHandle>() {}
                __assert_handle_is_northward_handle::<<$component as $crate::supervision::protocol::Connector>::Handle>();

                // Compile-time contract check:
                // `Connector::InitContext` MUST be exactly `NorthwardInitContext`.
                fn __assert_init_ctx_is_northward_init_context<C>()
                where
                    C: $crate::supervision::protocol::Connector<InitContext = $crate::northward::NorthwardInitContext>,
                {
                }
                __assert_init_ctx_is_northward_init_context::<$component>();

                let span = ::tracing::info_span!(
                    "northward-plugin",
                    app_id = ctx.app_id,
                    plugin_type = $plugin_type
                );

                let observer = ctx.observer_factory.create_northward(
                    $crate::supervision::observer::NorthwardObserverLabels {
                        app_id: ctx.app_id,
                        plugin_kind: ::std::sync::Arc::<str>::from($plugin_type),
                    }
                );

                let retry_policy = ctx.retry_policy;
                // SAFETY: this future is polled on the plugin's already-bound library runtime
                // (the FFI wrapper guarantees the runtime hop), so the
                // connector is free to use any tokio primitive during
                // construction (`tokio::spawn`, `tokio::time`, `tokio::fs`,
                // `tokio::task::spawn_blocking`).
                let connector = <$component as $crate::supervision::protocol::Connector>::new(ctx).await?;

                let params = $crate::supervision::r#loop::SupervisorParams {
                    retry_policy,
                    ..$crate::supervision::r#loop::SupervisorParams::default()
                };
                let (supervisor, _) = $crate::supervision::r#loop::SupervisorLoop::new_with_span(
                    connector,
                    params,
                    observer,
                    span,
                    None,
                );

                let plugin = $crate::northward::supervised::SupervisedPlugin::new(supervisor);
                Ok(output.initialize(plugin).map_err(|error| $crate::error::NorthwardError::RuntimeError { reason: format!("plugin output initialization failed: {error}") })?.map(|value| value as &dyn $crate::northward::Plugin))
            }

            fn convert_plugin_config(
                &self,
                config: ::serde_json::Value,
            ) -> $crate::error::NorthwardResult<std::sync::Arc<dyn $crate::northward::PluginConfig>> {
                <$model_convert as $crate::supervision::converter::NorthwardModelConverter>::convert_plugin_config(
                    &self.model_convert,
                    config,
                )
            }

            fn validate_config_transition(
                &self,
                previous: &dyn $crate::northward::PluginConfig,
                candidate: &dyn $crate::northward::PluginConfig,
            ) -> $crate::error::NorthwardResult<()> {
                <$model_convert as $crate::supervision::converter::NorthwardModelConverter>::validate_config_transition(
                    &self.model_convert,
                    previous,
                    candidate,
                )
            }
        }

        $crate::ng_plugin_factory!(
            @core name = $name,
            description = Some($description),
            plugin_type = $plugin_type,
            factory_ty = __NgComponentPluginFactory,
            metadata_fn = $metadata_fn,
            channel_capacity = 1024 $(+ $cap * 0 + $cap)?
        );
    };

    // Final form (component + model_convert): NO description.
    (name = $name:expr, plugin_type = $plugin_type:expr, component = $component:ty, metadata_fn = $metadata_fn:path, model_convert = $model_convert:ty $(, channel_capacity = $cap:expr)? $(,)?) => {
        // Generated, per-library factory to avoid exposing generic extension points.
        struct __NgComponentPluginFactory {
            model_convert: $model_convert,
        }

        impl ::core::default::Default for __NgComponentPluginFactory {
            fn default() -> Self {
                Self {
                    model_convert: <$model_convert as ::core::default::Default>::default(),
                }
            }
        }

        #[::async_trait::async_trait]
        impl $crate::northward::PluginFactory for __NgComponentPluginFactory {
            fn capabilities(&self) -> &'static [$crate::capability::Definition] {
                <$component as $crate::supervision::protocol::Connector>::plugin_capabilities()
            }
            async fn create_plugin(
                &self,
                ctx: $crate::northward::NorthwardInitContext,
            ) -> $crate::error::NorthwardResult<$crate::allocation::Shared<dyn $crate::northward::Plugin>> {
                let output = $crate::allocation::PreparedShared::<$crate::northward::supervised::SupervisedPlugin<$component>>::try_new(&ctx.allocation_budget)
                    .map_err(|error| $crate::error::NorthwardError::RuntimeError { reason: format!("plugin output admission refused: {error}") })?;
                fn __assert_handle_is_northward_handle<H: $crate::northward::supervised::NorthwardHandle>() {}
                __assert_handle_is_northward_handle::<<$component as $crate::supervision::protocol::Connector>::Handle>();

                // Compile-time contract check:
                // `Connector::InitContext` MUST be exactly `NorthwardInitContext`.
                fn __assert_init_ctx_is_northward_init_context<C>()
                where
                    C: $crate::supervision::protocol::Connector<InitContext = $crate::northward::NorthwardInitContext>,
                {
                }
                __assert_init_ctx_is_northward_init_context::<$component>();

                let span = ::tracing::info_span!(
                    "northward-plugin",
                    app_id = ctx.app_id,
                    plugin_type = $plugin_type
                );

                let observer = ctx.observer_factory.create_northward(
                    $crate::supervision::observer::NorthwardObserverLabels {
                        app_id: ctx.app_id,
                        plugin_kind: ::std::sync::Arc::<str>::from($plugin_type),
                    }
                );

                let retry_policy = ctx.retry_policy;
                // SAFETY: this future is polled on the plugin's already-bound library runtime
                // (the FFI wrapper guarantees the runtime hop).
                let connector = <$component as $crate::supervision::protocol::Connector>::new(ctx).await?;

                let params = $crate::supervision::r#loop::SupervisorParams {
                    retry_policy,
                    ..$crate::supervision::r#loop::SupervisorParams::default()
                };
                let (supervisor, _) = $crate::supervision::r#loop::SupervisorLoop::new_with_span(
                    connector,
                    params,
                    observer,
                    span,
                    None,
                );

                let plugin = $crate::northward::supervised::SupervisedPlugin::new(supervisor);
                Ok(output.initialize(plugin).map_err(|error| $crate::error::NorthwardError::RuntimeError { reason: format!("plugin output initialization failed: {error}") })?.map(|value| value as &dyn $crate::northward::Plugin))
            }

            fn convert_plugin_config(
                &self,
                config: ::serde_json::Value,
            ) -> $crate::error::NorthwardResult<std::sync::Arc<dyn $crate::northward::PluginConfig>> {
                <$model_convert as $crate::supervision::converter::NorthwardModelConverter>::convert_plugin_config(
                    &self.model_convert,
                    config,
                )
            }

            fn validate_config_transition(
                &self,
                previous: &dyn $crate::northward::PluginConfig,
                candidate: &dyn $crate::northward::PluginConfig,
            ) -> $crate::error::NorthwardResult<()> {
                <$model_convert as $crate::supervision::converter::NorthwardModelConverter>::validate_config_transition(
                    &self.model_convert,
                    previous,
                    candidate,
                )
            }
        }

        $crate::ng_plugin_factory!(
            @core name = $name,
            description = None,
            plugin_type = $plugin_type,
            factory_ty = __NgComponentPluginFactory,
            metadata_fn = $metadata_fn,
            channel_capacity = 1024 $(+ $cap * 0 + $cap)?
        );
    };

    // Core implementation with optional description and explicit factory ctor
    (@core name = $name:expr, description = $desc_opt:expr, plugin_type = $plugin_type:expr, factory_ty = $factory:ty, metadata_fn = $metadata_fn:path, channel_capacity = $cap:expr) => {
        // Lazily materialize metadata JSON bytes inside the plugin to avoid
        // allocations across the FFI boundary. Host copies immediately.
        #[doc(hidden)]
        pub static NG_PLUGIN_METADATA_JSON: ::std::sync::LazyLock<Vec<u8>> =
            ::std::sync::LazyLock::new(|| {
                let md: $crate::ui_schema::PluginConfigSchemas = $metadata_fn();
                // MUST NOT panic across FFI boundaries; return empty metadata on serialization error.
                ::serde_json::to_vec(&md).unwrap_or_else(|_| ::std::vec::Vec::new())
            });

        $crate::ng_native_artifact_entry_v5!(
            $crate::ffi::abi::NG_PLUGIN_NORTHWARD,
            $plugin_type,
            $name,
            $desc_opt,
            NG_PLUGIN_METADATA_JSON,
            $crate::northward::log::set_log_sink,
            $crate::northward::log::set_max_level,
            $crate::northward::log::poll_log_retirement,
            ng_gateway_create_factory_v5,
            $crate::ffi::factory::release::<
                $crate::allocation::Shared<dyn $crate::northward::PluginFactory>,
            >,
            ::core::option::Option::Some($crate::ffi::factory::start_plugin),
            ::core::option::Option::Some($crate::ffi::northward_instance::create),
            ::core::option::Option::Some($crate::ffi::northward_instance::start_operation),
            $crate::ffi::factory::visit_plugin_capabilities,
            ::core::option::Option::None,
            ::core::option::Option::None,
            ::core::option::Option::None,
            ::core::option::Option::None,
            ::core::option::Option::None,
            ::core::option::Option::None,
            ::core::option::Option::None,
            ::core::option::Option::None,
            ::core::option::Option::None,
            ::core::option::Option::None
        );

        /// One process-resident runtime is bound before any concrete factory storage.
        #[doc(hidden)]
        pub static LIBRARY_RUNTIME: $crate::ffi::runtime::LibraryRuntime =
            $crate::ffi::runtime::LibraryRuntime::new();

        unsafe extern "C" fn ng_gateway_create_factory_v5(
            bootstrap: $crate::ffi::abi::NgFactoryBootstrap,
            output: *mut $crate::ffi::abi::NgFactoryResult,
        ) -> u32 {
            // SAFETY: The installed host supplies an exclusively borrowed C result and budget table.
            unsafe {
                $crate::ffi::factory::create(
                    &LIBRARY_RUNTIME,
                    bootstrap,
                    output,
                    concat!($plugin_type, "-plugin"),
                    make_native_factory,
                )
            }
        }

        fn make_native_factory(
            binding: $crate::ffi::runtime::LibraryBinding,
            debug: bool,
        ) -> ::std::io::Result<$crate::allocation::Shared<dyn $crate::northward::PluginFactory>> {
            let handle = binding.handle().clone();
            let log_budget = binding.budget().clone();
            let factory = $crate::ffi::runtime_aware::RuntimeAwarePluginFactory::try_new::<$factory>(
                binding, $cap, <$factory as ::core::default::Default>::default,
            )?;
            // Logging begins only after runtime and concrete factory admission succeed.
            $crate::northward::log::init_plugin_tracing(handle, log_budget, debug)?;
            Ok(factory)
        }


    };
}

impl_downcast!(sync PluginFactory);
impl_downcast!(sync Plugin);
impl_downcast!(sync PluginConfig);

/// Factory trait for creating northward plugin instances.
///
/// # Async runtime semantics
///
/// `create_plugin` is asynchronous. When the host loads a `cdylib` plugin,
/// the macro-generated entrypoint (`ng_gateway_plugin_v5`) wraps the
/// concrete factory in [`crate::ffi::runtime_aware::RuntimeAwarePluginFactory`], which:
///
/// - spawns the inner construction future onto the plugin's own
///   library runtime (so plugin authors see plugin tokio TLS for the entire
///   duration of construction), and
/// - guards the spawned [`tokio::task::JoinHandle`] with
///   [`tokio_util::task::AbortOnDropHandle`] so host-side cancellation
///   (API timeout, parent task drop) aborts the inner construction at the
///   next `.await` point.
///
/// Implementors MUST NOT assume their construction future runs on the
/// caller's runtime; they MUST treat the future as cancel-safe and clean
/// up partial state via `Drop`.
#[async_trait]
pub trait PluginFactory: DowncastSync + Send + Sync {
    /// Static observations belong to this exact factory and require no connection.
    fn capabilities(&self) -> &'static [Definition] {
        &[]
    }

    /// Create a new northward plugin instance with initialization context.
    ///
    /// Implementations should perform any one-shot bootstrap that lives
    /// for the entire plugin lifetime — credential loading, PKI material,
    /// schema registries, internal background mailboxes — here, so the
    /// supervision `connect()` window stays tight.
    ///
    /// Returns a plugin that is "ready but not connected" (the supervision
    /// loop will start the data plane via [`Plugin::start`]).
    async fn create_plugin(&self, ctx: NorthwardInitContext)
        -> NorthwardResult<Shared<dyn Plugin>>;

    /// Convert raw plugin configuration JSON into a typed runtime config.
    ///
    /// This is a pure, low-frequency, allocation-bounded conversion;
    /// implementations MUST NOT perform any network or blocking I/O here.
    fn convert_plugin_config(&self, config: Value) -> NorthwardResult<Arc<dyn PluginConfig>>;

    /// Validate an app config replacement before database commit and old
    /// instance shutdown. This is a pure protocol-owner decision.
    fn validate_config_transition(
        &self,
        previous: &dyn PluginConfig,
        candidate: &dyn PluginConfig,
    ) -> NorthwardResult<()>;
}

pub trait PluginConfig: DowncastSync + Send + Sync + Debug {}

/// Northward plugin trait (host-facing ABI contract).
///
/// # Intended implementation path
///
/// External plugin crates should **not** implement this trait directly. Plugin authors
/// implement [`crate::supervision::protocol::Connector`], [`crate::supervision::protocol::Session`], and
/// [`crate::northward::supervised::NorthwardHandle`] for their component type, provide `async fn new(ctx:
/// NorthwardInitContext)` on the connector (via the trait impl), and use
/// `ng_plugin_factory!`, which builds a [`crate::northward::supervised::SupervisedPlugin`] implementing this
/// `Plugin` trait.
///
/// That keeps retry/budget/state publication/handle publication inside the SDK
/// supervision loop so all northward plugins behave consistently.
///
/// The trait stays public because the host and loaders type-erase loaded libraries as
/// `Shared<dyn Plugin>` and admitted `Shared<dyn PluginFactory>` factory views.
#[async_trait]
pub trait Plugin: DowncastSync + Send + Sync {
    /// Start the plugin (asynchronous). Spawn supervisors and establish connections.
    ///
    /// This method should:
    /// - Spawn the connection supervisor task (non-blocking to caller aside from strategy waits)
    /// - Perform provisioning if needed
    /// - Attempt initial connection and manage retries according to `retry_policy`
    /// - Update connection state via `watch::Sender`
    /// - Send business events via `events_tx`
    async fn start(&self) -> NorthwardResult<()>;

    /// Subscribe to connection state changes (aligned with Driver::subscribe_connection_state)
    ///
    /// Returns a `watch::Receiver` that reflects the plugin's current connection state.
    /// AppActor subscribes via this method to monitor connection lifecycle.
    ///
    /// # Returns
    /// A cloneable receiver for connection state updates
    ///
    /// # Examples
    ///
    /// ```ignore
    /// // In AppActor
    /// let state_rx = plugin.subscribe_connection_state();
    /// tokio::spawn(async move {
    ///     while state_rx.changed().await.is_ok() {
    ///         let state = state_rx.borrow().clone();
    ///         match state {
    ///             ConnectionState::Connected => { /* handle */ }
    ///             ConnectionState::Disconnected => { /* handle */ }
    ///             _ => {}
    ///         }
    ///     }
    /// });
    /// ```
    fn subscribe_connection_state(&self) -> Receiver<Arc<ConnectionState>>;

    /// Admit bounded delivery work and return its independent completion ticket.
    ///
    /// Success confirms admission only. The host awaits the ticket outside this
    /// mailbox; a plugin must finish it at a native broker or local-application
    /// boundary, never merely after queueing the payload.
    async fn submit_delivery(&self, request: DeliveryRequest) -> NorthwardResult<DeliveryTicket>;

    /// Invoke a plugin-specific control-plane capability.
    ///
    /// # Design
    /// This is a JSON-RPC style extension point for plugin-specific runtime
    /// introspection or management operations that do not belong to the hot
    /// telemetry path. Capability identifiers should be stable, versioned,
    /// URI-like strings such as `ng:northward:opcua-server:inspector:boot`.
    ///
    /// # Performance
    /// This API is intentionally for low-frequency control-plane operations.
    /// Plugins must not use it for telemetry forwarding, polling loops, or
    /// other hot-path work.
    async fn invoke_capability(
        &self,
        capability_id: &str,
        _request: Bytes,
        _context: Context,
    ) -> NorthwardResult<Reply> {
        Err(NorthwardError::CapabilityNotSupported {
            capability_id: capability_id.to_string(),
        })
    }

    /// Stop the plugin and cancel connection supervisor
    ///
    /// This method should:
    /// - Cancel the shutdown token (stops supervisor task)
    /// - Disconnect gracefully
    /// - Clean up internal resources
    /// - Be idempotent (safe to call multiple times)
    ///
    /// # Returns
    /// * `Ok(())` - Stopped successfully
    /// * `Err(...)` - Stop failed (usually safe to ignore)
    ///
    /// # Examples
    ///
    /// ```ignore
    /// async fn stop(&self) -> NorthwardResult<()> {
    ///     self.shutdown_token.cancel();
    ///
    ///     if let Some(client) = self.client.write().await.take() {
    ///         client.disconnect().await?;
    ///     }
    ///
    ///     Ok(())
    /// }
    /// ```
    async fn stop(&self) -> NorthwardResult<()>;
}

/// Northward data types
/// Gateway -> Northward
#[derive(Debug, Serialize, Deserialize)]
pub enum NorthwardData {
    /// Device Connected
    DeviceConnected(DeviceConnectedData),
    /// Device Disconnected
    DeviceDisconnected(DeviceDisconnectedData),
    /// Telemetry data from devices
    Telemetry(TelemetryData),
    /// Attribute updates from devices
    Attributes(AttributeData),
    /// Alarm notifications
    Alarm(AlarmData),
    /// RPC responses
    RpcResponse(ClientRpcResponse),
    /// Write-point response (async RPC reply)
    WritePointResponse(WritePointResponse),
}

impl NorthwardData {
    /// Return the stable `EnvelopeKind` discriminator for this data variant.
    ///
    /// This mapping is **authoritative** across all northward plugins.
    pub fn envelope_kind(&self) -> EnvelopeKind {
        match self {
            NorthwardData::DeviceConnected(_) => EnvelopeKind::DeviceConnected,
            NorthwardData::DeviceDisconnected(_) => EnvelopeKind::DeviceDisconnected,
            NorthwardData::Telemetry(_) => EnvelopeKind::Telemetry,
            NorthwardData::Attributes(_) => EnvelopeKind::Attributes,
            NorthwardData::Alarm(_) => EnvelopeKind::Alarm,
            NorthwardData::RpcResponse(_) => EnvelopeKind::RpcResponse,
            NorthwardData::WritePointResponse(_) => EnvelopeKind::WritePointResponse,
        }
    }
}

impl NorthwardData {
    /// Replies have independent admission and scheduling; they do not impose lifecycle barriers.
    pub fn is_reply(&self) -> bool {
        matches!(self, Self::RpcResponse(_) | Self::WritePointResponse(_))
    }

    pub fn device_id(&self) -> i32 {
        match self {
            NorthwardData::DeviceConnected(data) => data.device_id,
            NorthwardData::DeviceDisconnected(data) => data.device_id,
            NorthwardData::Telemetry(data) => data.device_id,
            NorthwardData::Attributes(data) => data.device_id,
            NorthwardData::Alarm(data) => data.device_id,
            NorthwardData::RpcResponse(data) => data.device_id,
            NorthwardData::WritePointResponse(data) => data.device_id,
        }
    }
}

/// Type alias for command receiver channel
pub type EventReceiver = BroadcastReceiver<NorthwardEvent>;

/// Business events emitted by northward plugins (aligned with southbound design)
///
/// **Design Philosophy**:
/// - Connection lifecycle is managed via `watch::Receiver<ConnectionState>`
/// - This enum only contains **business events** that need Gateway-level processing
/// - Plugins send these events via `events_tx` provided during initialization
///
/// **Event Flow**:
/// ```text
/// Plugin (business logic)
///   → events_tx.forward(NorthwardEvent::RpcResponseReceived(...).into())
///   → AppActor event bridge
///   → Gateway observes receipt of the platform response
/// ```
///
/// **Connection State Flow** (separate channel):
/// ```text
/// Plugin (supervisor task)
///   → conn_state_tx.send(ConnectionState::Connected)
///   → AppActor subscribes via subscribe_connection_state()
///   → AppActor updates internal state
/// ```
#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum NorthwardEvent {
    // Platform-to-Gateway business events (require Gateway-level processing)
    /// RPC response received from platform
    ///
    /// This event is sent when the platform responds to a client RPC request.
    /// The host records receipt. Delivery back to the originating device is reserved
    /// for a future implementation. A broker acknowledgement does not confirm device delivery.
    RpcResponseReceived(ServerRpcResponse),

    /// Command received from platform
    ///
    /// This event is sent when the platform sends a command to a device.
    /// Gateway should route this command to the target device via southbound.
    CommandReceived(Command),

    /// Write-point request from platform (control-plane)
    ///
    /// This event is sent when a northward plugin needs to write a point through Gateway.
    /// Gateway will validate + serialize (per-channel) + dispatch to southward driver and reply
    /// via `NorthwardData::WritePointResponse`.
    WritePoint(WritePoint),
}

/// A broker's physical delivery and original message bytes precede decoding.
/// An invalid message cannot be routed to a device.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NorthwardInput {
    /// A decoder may request quarantine only with a complete original source.
    pub event: Result<NorthwardEvent, Refusal>,
    /// Local OPC UA dispatches have their own response slot instead.
    pub broker: Option<BrokerRecord>,
}

impl NorthwardInput {
    /// Retain bounded correlation evidence, never arbitrary malformed payloads.
    pub fn broker(
        position: BrokerPosition,
        bytes: &[u8],
        event: Result<NorthwardEvent, Refusal>,
    ) -> NorthwardResult<Self> {
        if !position.validate() {
            return Err(NorthwardError::InvalidMessageFormat {
                reason: "invalid broker delivery coordinates".into(),
            });
        }
        let digest: [u8; 32] = Sha256::digest(bytes).into();
        Ok(Self {
            event,
            broker: Some(BrokerRecord {
                position,
                digest: digest.into(),
                length: bytes.len() as u64,
            }),
        })
    }

    /// Only observational and gateway management traffic can finish on queue admission.
    pub fn requires_receipt(&self) -> bool {
        !matches!(
            &self.event,
            Ok(NorthwardEvent::RpcResponseReceived(_))
                | Ok(NorthwardEvent::CommandReceived(Command {
                    target_type: TargetType::Gateway,
                    ..
                }))
        )
    }
}

impl From<NorthwardEvent> for NorthwardInput {
    fn from(event: NorthwardEvent) -> Self {
        Self {
            event: Ok(event),
            broker: None,
        }
    }
}

/// Independently measured original wire length and retained graph storage.
#[derive(Debug)]
pub struct IngressStorage {
    /// Actual admitted transport length used by the event quota.
    pub wire_bytes: usize,
    /// Decoded graph allocation retained by the original receiving domain.
    pub receiving: Shared<DataLease>,
}

/// Queue ownership is separate from a durable journal reply.
#[derive(Debug)]
pub struct NorthwardIngress {
    input: NorthwardInput,
    receipt: Option<Sender<IngressReceipt>>,
    transport: Option<IngressStorage>,
}

impl NorthwardIngress {
    /// Establish a receipt before handing an admitted control to the host.
    pub fn open(input: NorthwardInput) -> (Self, Option<OneshotReceiver<IngressReceipt>>) {
        let (receipt, wait) = if input.requires_receipt() {
            let (sender, wait) = oneshot::channel();
            (Some(sender), Some(wait))
        } else {
            (None, None)
        };
        (
            Self {
                input,
                receipt,
                transport: None,
            },
            wait,
        )
    }

    /// Retain the original source allocation until the host has processed it.
    pub fn with_transport(mut self, transport: IngressStorage) -> Self {
        if let Ok(NorthwardEvent::CommandReceived(command)) = &mut self.input.event {
            command.receiving = Some(transport.receiving.clone());
        }
        self.transport = Some(transport);
        self
    }

    /// Move the payload with its receipt and transport allocation.
    pub fn into_parts(
        self,
    ) -> (
        NorthwardInput,
        Option<Sender<IngressReceipt>>,
        Option<IngressStorage>,
    ) {
        (self.input, self.receipt, self.transport)
    }
}

impl From<NorthwardEvent> for NorthwardIngress {
    fn from(event: NorthwardEvent) -> Self {
        Self {
            input: event.into(),
            receipt: None,
            transport: None,
        }
    }
}

impl NorthwardEvent {
    /// Return the stable `EnvelopeKind` discriminator for this event variant.
    ///
    /// This mapping is **authoritative** across all northward plugins.
    pub fn envelope_kind(&self) -> EnvelopeKind {
        match self {
            NorthwardEvent::RpcResponseReceived(_) => EnvelopeKind::RpcResponseReceived,
            NorthwardEvent::CommandReceived(_) => EnvelopeKind::CommandReceived,
            NorthwardEvent::WritePoint(_) => EnvelopeKind::WritePoint,
        }
    }
}
