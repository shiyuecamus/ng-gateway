use crate::capability;
pub mod codec;
pub mod concurrency;
pub mod log;
pub mod model;
pub mod opcua_client;
pub mod preparation;
pub mod probe;
pub mod supervised;

pub mod transport;
pub mod types;
pub mod validation;
pub mod wire;

use crate::{
    control::{ControlBindingRequest, ControlContext, ControlOutcome},
    control_binding::{ControlBinding, PhysicalAuthorityId},
    error::DriverResult,
    supervision::state::ConnectionState,
    transform::Transform,
    value::NGValue,
};
use async_trait::async_trait;
use concurrency::CollectorConcurrencyProfile;
use downcast_rs::{impl_downcast, DowncastSync};
use model::{
    ActionModel, ChannelModel, ConnectionPolicy, DeviceModel, PointModel, SouthwardInitContext,
};
use ng_gateway_runtime::allocation::Shared;
use std::{fmt, fmt::Debug, sync::Arc};
use tokio::sync::watch;
use types::{AccessMode, CollectionType, DataPointType, DataType, ReportType, Status};

/// Define and export a driver factory and metadata (UiSchema) for dynamic loading.
///
/// This macro generates the required C ABI symbols so the gateway can perform
/// version/ABI gating and retrieve static metadata bytes with zero allocations.
///
/// It supports an optional `channel_capacity` argument (default: 100) to configure
/// the buffer size for the driver's internal actor command queue.
///
/// Usage example in an external driver crate (no proc-macro dependency required):
///
/// ```ignore
/// use ng_gateway_sdk::ng_driver_factory;
/// use crate::{connector::MyConnector, converter::MyConverter, metadata::build_metadata};
///
/// // MyConverter implements `SouthwardModelConverter + Default`.
/// ng_driver_factory!(
///     name = "Modbus",
///     description = "Modbus protocol driver",
///     driver_type = "modbus",
///     component = MyConnector,
///     metadata_fn = build_metadata,
///     model_convert = MyConverter,
///     channel_capacity = 500
/// );
/// ```
#[macro_export]
macro_rules! ng_driver_factory {
    // Final form (component + model_convert): with description.
    (name = $name:expr, description = $description:expr, driver_type = $driver_type:expr, component = $component:ty, metadata_fn = $metadata_fn:path, model_convert = $model_convert:ty $(, channel_capacity = $cap:expr)? $(,)?) => {
        // Generated, per-library factory to avoid exposing generic extension points.
        struct __NgComponentDriverFactory {
            model_convert: $model_convert,
        }

        impl ::core::default::Default for __NgComponentDriverFactory {
            fn default() -> Self {
                Self {
                    model_convert: <$model_convert as ::core::default::Default>::default(),
                }
            }
        }

        #[::async_trait::async_trait]
        impl $crate::southward::DriverFactory for __NgComponentDriverFactory {
            fn capabilities(&self)->&'static [$crate::capability::Definition] {
                <$component as $crate::supervision::protocol::Connector>::driver_capabilities()
            }
            fn preparation_bytes(&self, channel: &dyn $crate::southward::RuntimeChannel) -> $crate::error::DriverResult<usize> {
                <$component as $crate::supervision::protocol::Connector>::preparation_bytes(channel)
            }
            async fn prepare_configuration(&self, context: $crate::southward::preparation::Context) -> $crate::error::DriverResult<Option<::std::sync::Arc<dyn $crate::southward::preparation::Resources>>> {
                <$component as $crate::supervision::protocol::Connector>::prepare_configuration(context).await
            }
            async fn create_driver(
                &self,
                ctx: $crate::southward::model::SouthwardInitContext,
            ) -> $crate::error::DriverResult<::ng_gateway_runtime::allocation::Shared<dyn $crate::southward::Driver>> {
                let output = ::ng_gateway_runtime::allocation::PreparedShared::<$crate::southward::supervised::SupervisedDriver<$component>>::try_new(&ctx.allocation_budget)
                    .map_err(|error| $crate::error::DriverError::ExecutionError(format!("driver output admission refused: {error}")))?;
                // Compile-time contract checks (clear error messages for implementers).
                fn __assert_handle_is_southward_handle<H: $crate::southward::supervised::SouthwardHandle>() {}
                __assert_handle_is_southward_handle::<<$component as $crate::supervision::protocol::Connector>::Handle>();

                // Compile-time contract check:
                // `Connector::InitContext` MUST be exactly `SouthwardInitContext`.
                fn __assert_init_ctx_is_southward_init_context<C>()
                where
                    C: $crate::supervision::protocol::Connector<InitContext = $crate::southward::model::SouthwardInitContext>,
                {
                }
                __assert_init_ctx_is_southward_init_context::<$component>();

                let span = ::tracing::info_span!(
                    "southward-driver",
                    channel_id = ctx.channel_id,
                    driver_type = $driver_type
                );

                let observer = ctx.observer_factory.create_southward(
                    $crate::supervision::observer::SouthwardObserverLabels {
                        channel_id: ctx.channel_id,
                        driver_kind: ::std::sync::Arc::<str>::from($driver_type),
                    }
                );

                // IMPORTANT:
                // Southward retry/backoff policy is configured per-channel via
                // `runtime_channel.connection_policy().backoff`.
                //
                // If we used `SupervisorParams::default()` here, any DB/UI config
                // like `maxAttempts` would be ignored and drivers would retry forever.
                let retry_policy = ctx.runtime_channel.connection_policy().backoff.clone();

                // SAFETY: this future is polled on the driver's already-bound library runtime
                // (the FFI wrapper guarantees the runtime hop), so the
                // connector is free to use any tokio primitive during
                // construction (`tokio::spawn`, `tokio::time`, `tokio::fs`,
                // `tokio::task::spawn_blocking`).
                let ingress = ::std::sync::Arc::clone(&ctx.ingress);
                let connector = <$component as $crate::supervision::protocol::Connector>::new(ctx).await?;
                // Best-effort concurrency profile BEFORE handle is published.
                let concurrency_profile: $crate::southward::concurrency::CollectorConcurrencyProfile =
                    <$component as $crate::supervision::protocol::Connector>::collector_concurrency_profile_hint(&connector);

                let params = $crate::supervision::r#loop::SupervisorParams {
                    retry_policy,
                    ..$crate::supervision::r#loop::SupervisorParams::default()
                };
                let (supervisor, _) = $crate::supervision::r#loop::SupervisorLoop::new_with_span(
                    connector,
                    params,
                    observer,
                    span,
                    Some(ingress),
                );

                let driver = $crate::southward::supervised::SupervisedDriver::new_with_concurrency_profile(supervisor, concurrency_profile);
                Ok(output.initialize(driver).map_err(|error| $crate::error::DriverError::ExecutionError(format!("driver output initialization failed: {error}")))?.map(|value| value as &dyn $crate::southward::Driver))
            }

            fn convert_runtime_channel(
                &self,
                channel: $crate::southward::model::ChannelModel,
            ) -> $crate::error::DriverResult<std::sync::Arc<dyn $crate::southward::RuntimeChannel>> {
                <$model_convert as $crate::supervision::converter::SouthwardModelConverter>::convert_runtime_channel(
                    &self.model_convert,
                    channel,
                )
            }

            fn convert_runtime_device(
                &self,
                device: $crate::southward::model::DeviceModel,
            ) -> $crate::error::DriverResult<std::sync::Arc<dyn $crate::southward::RuntimeDevice>> {
                <$model_convert as $crate::supervision::converter::SouthwardModelConverter>::convert_runtime_device(
                    &self.model_convert,
                    device,
                )
            }

            fn convert_runtime_point(
                &self,
                point: $crate::southward::model::PointModel,
            ) -> $crate::error::DriverResult<std::sync::Arc<dyn $crate::southward::RuntimePoint>> {
                <$model_convert as $crate::supervision::converter::SouthwardModelConverter>::convert_runtime_point(
                    &self.model_convert,
                    point,
                )
            }

            fn convert_runtime_action(
                &self,
                action: $crate::southward::model::ActionModel,
            ) -> $crate::error::DriverResult<std::sync::Arc<dyn $crate::southward::RuntimeAction>> {
                <$model_convert as $crate::supervision::converter::SouthwardModelConverter>::convert_runtime_action(
                    &self.model_convert,
                    action,
                )
            }
        }

        $crate::ng_driver_factory!(
            @core name = $name,
            description = Some($description),
            driver_type = $driver_type,
            factory_ty = __NgComponentDriverFactory,
            metadata_fn = $metadata_fn,
            channel_capacity = 100 $(+ $cap * 0 + $cap)?
        );
    };

    // Final form (component + model_convert): NO description.
    (name = $name:expr, driver_type = $driver_type:expr, component = $component:ty, metadata_fn = $metadata_fn:path, model_convert = $model_convert:ty $(, channel_capacity = $cap:expr)? $(,)?) => {
        // Reuse the same generated factory, but export NULL description.
        struct __NgComponentDriverFactory {
            model_convert: $model_convert,
        }

        impl ::core::default::Default for __NgComponentDriverFactory {
            fn default() -> Self {
                Self {
                    model_convert: <$model_convert as ::core::default::Default>::default(),
                }
            }
        }

        #[::async_trait::async_trait]
        impl $crate::southward::DriverFactory for __NgComponentDriverFactory {
            fn capabilities(&self)->&'static [$crate::capability::Definition] {
                <$component as $crate::supervision::protocol::Connector>::driver_capabilities()
            }
            fn preparation_bytes(&self, channel: &dyn $crate::southward::RuntimeChannel) -> $crate::error::DriverResult<usize> {
                <$component as $crate::supervision::protocol::Connector>::preparation_bytes(channel)
            }
            async fn prepare_configuration(&self, context: $crate::southward::preparation::Context) -> $crate::error::DriverResult<Option<::std::sync::Arc<dyn $crate::southward::preparation::Resources>>> {
                <$component as $crate::supervision::protocol::Connector>::prepare_configuration(context).await
            }
            async fn create_driver(
                &self,
                ctx: $crate::southward::model::SouthwardInitContext,
            ) -> $crate::error::DriverResult<::ng_gateway_runtime::allocation::Shared<dyn $crate::southward::Driver>> {
                let output = ::ng_gateway_runtime::allocation::PreparedShared::<$crate::southward::supervised::SupervisedDriver<$component>>::try_new(&ctx.allocation_budget)
                    .map_err(|error| $crate::error::DriverError::ExecutionError(format!("driver output admission refused: {error}")))?;
                fn __assert_handle_is_southward_handle<H: $crate::southward::supervised::SouthwardHandle>() {}
                __assert_handle_is_southward_handle::<<$component as $crate::supervision::protocol::Connector>::Handle>();

                // Compile-time contract check:
                // `Connector::InitContext` MUST be exactly `SouthwardInitContext`.
                fn __assert_init_ctx_is_southward_init_context<C>()
                where
                    C: $crate::supervision::protocol::Connector<InitContext = $crate::southward::model::SouthwardInitContext>,
                {
                }
                __assert_init_ctx_is_southward_init_context::<$component>();

                let span = ::tracing::info_span!(
                    "southward-driver",
                    channel_id = ctx.channel_id,
                    driver_type = $driver_type
                );

                let observer = ctx.observer_factory.create_southward(
                    $crate::supervision::observer::SouthwardObserverLabels {
                        channel_id: ctx.channel_id,
                        driver_kind: ::std::sync::Arc::<str>::from($driver_type),
                    }
                );

                // IMPORTANT: honor per-channel retry policy from `ConnectionPolicy`.
                let retry_policy = ctx.runtime_channel.connection_policy().backoff.clone();

                // SAFETY: this future is polled on the driver's already-bound library runtime
                // (the FFI wrapper guarantees the runtime hop).
                let ingress = ::std::sync::Arc::clone(&ctx.ingress);
                let connector = <$component as $crate::supervision::protocol::Connector>::new(ctx).await?;
                // Best-effort concurrency profile BEFORE handle is published.
                let concurrency_profile: $crate::southward::concurrency::CollectorConcurrencyProfile =
                    <$component as $crate::supervision::protocol::Connector>::collector_concurrency_profile_hint(&connector);

                let params = $crate::supervision::r#loop::SupervisorParams {
                    retry_policy,
                    ..$crate::supervision::r#loop::SupervisorParams::default()
                };
                let (supervisor, _) = $crate::supervision::r#loop::SupervisorLoop::new_with_span(
                    connector,
                    params,
                    observer,
                    span,
                    Some(ingress),
                );

                let driver = $crate::southward::supervised::SupervisedDriver::new_with_concurrency_profile(supervisor, concurrency_profile);
                Ok(output.initialize(driver).map_err(|error| $crate::error::DriverError::ExecutionError(format!("driver output initialization failed: {error}")))?.map(|value| value as &dyn $crate::southward::Driver))
            }

            fn convert_runtime_channel(
                &self,
                channel: $crate::southward::model::ChannelModel,
            ) -> $crate::error::DriverResult<std::sync::Arc<dyn $crate::southward::RuntimeChannel>> {
                <$model_convert as $crate::supervision::converter::SouthwardModelConverter>::convert_runtime_channel(
                    &self.model_convert,
                    channel,
                )
            }

            fn convert_runtime_device(
                &self,
                device: $crate::southward::model::DeviceModel,
            ) -> $crate::error::DriverResult<std::sync::Arc<dyn $crate::southward::RuntimeDevice>> {
                <$model_convert as $crate::supervision::converter::SouthwardModelConverter>::convert_runtime_device(
                    &self.model_convert,
                    device,
                )
            }

            fn convert_runtime_point(
                &self,
                point: $crate::southward::model::PointModel,
            ) -> $crate::error::DriverResult<std::sync::Arc<dyn $crate::southward::RuntimePoint>> {
                <$model_convert as $crate::supervision::converter::SouthwardModelConverter>::convert_runtime_point(
                    &self.model_convert,
                    point,
                )
            }

            fn convert_runtime_action(
                &self,
                action: $crate::southward::model::ActionModel,
            ) -> $crate::error::DriverResult<std::sync::Arc<dyn $crate::southward::RuntimeAction>> {
                <$model_convert as $crate::supervision::converter::SouthwardModelConverter>::convert_runtime_action(
                    &self.model_convert,
                    action,
                )
            }
        }

        $crate::ng_driver_factory!(
            @core name = $name,
            description = None,
            driver_type = $driver_type,
            factory_ty = __NgComponentDriverFactory,
            metadata_fn = $metadata_fn,
            channel_capacity = 100 $(+ $cap * 0 + $cap)?
        );
    };

    // Private core to eliminate duplication. Accepts Option description.
    (@core name = $name:expr, description = $desc_opt:expr, driver_type = $driver_type:expr, factory_ty = $factory:ty, metadata_fn = $metadata_fn:path, channel_capacity = $cap:expr) => {
        #[no_mangle]
        pub extern "C" fn ng_driver_boot_contract() -> *const ::std::os::raw::c_char {
            $crate::sdk::SDK_BOOT_CONTRACT_CSTR.as_ptr().cast()
        }

        #[no_mangle]
        pub extern "C" fn ng_driver_sdk_version() -> *const ::std::os::raw::c_char {
            $crate::sdk::SDK_VERSION_CSTR.as_ptr().cast()
        }

        #[no_mangle]
        pub extern "C" fn ng_driver_build_id() -> *const ::std::os::raw::c_char {
            $crate::sdk::SDK_BUILD_ID_CSTR.as_ptr().cast()
        }

        #[no_mangle]
        pub extern "C" fn ng_driver_version() -> *const ::std::os::raw::c_char {
            static VER: ::std::sync::LazyLock<::std::ffi::CString> =
                ::std::sync::LazyLock::new(|| $crate::ffi::util::cstring_sanitized(env!("CARGO_PKG_VERSION")));
            VER.as_ptr()
        }

        #[no_mangle]
        pub extern "C" fn ng_driver_type() -> *const ::std::os::raw::c_char {
            static TYPE_STR: ::std::sync::LazyLock<::std::ffi::CString> =
                ::std::sync::LazyLock::new(|| $crate::ffi::util::cstring_sanitized($driver_type));
            TYPE_STR.as_ptr()
        }

        #[no_mangle]
        pub extern "C" fn ng_driver_name() -> *const ::std::os::raw::c_char {
            static NAME_STR: ::std::sync::LazyLock<::std::ffi::CString> =
                ::std::sync::LazyLock::new(|| $crate::ffi::util::cstring_sanitized($name));
            NAME_STR.as_ptr()
        }

        #[no_mangle]
        pub extern "C" fn ng_driver_description() -> *const ::std::os::raw::c_char {
            static DESC_STR: ::std::sync::LazyLock<Option<::std::ffi::CString>> =
                ::std::sync::LazyLock::new(|| $desc_opt.map($crate::ffi::util::cstring_sanitized));
            match DESC_STR.as_ref() {
                Some(c) => c.as_ptr(),
                None => ::std::ptr::null(),
            }
        }

        // Lazily materialize metadata JSON bytes inside the plugin to avoid
        // allocations across the FFI boundary. Host copies immediately.
        #[doc(hidden)]
        pub static NG_DRIVER_METADATA_JSON: ::std::sync::LazyLock<Vec<u8>> =
            ::std::sync::LazyLock::new(|| {
                let md: $crate::ui_schema::DriverSchemas = $metadata_fn();
                // MUST NOT panic across FFI boundaries; return empty metadata on serialization error.
                ::serde_json::to_vec(&md).unwrap_or_else(|_| ::std::vec::Vec::new())
            });

        /// Expose pointer and length to metadata JSON bytes. Ownership stays in plugin.
        #[no_mangle]
        pub unsafe extern "C" fn ng_driver_metadata_json_ptr(
            out_ptr: *mut *const u8,
            out_len: *mut usize,
        ) {
            // Safe because we only write to provided pointers and the source slice is static.
            $crate::ffi::util::write_slice_ptr_len(out_ptr, out_len, &NG_DRIVER_METADATA_JSON);
        }

        /// Register the host log sink (FFI callback) for this driver library.
        ///
        /// # Notes
        /// The host MUST call this before `ng_driver_initialize_factory` so the driver can start
        /// flushing bridged logs immediately after initialization.
        #[no_mangle]
        pub extern "C" fn ng_driver_set_log_sink(sink: $crate::log::LogSink) {
            $crate::southward::log::set_log_sink(sink)
        }

        /// Set the driver's runtime max log level (dynamic).
        ///
        /// Level mapping:
        /// - 0=ERROR, 1=WARN, 2=INFO, 3=DEBUG, 4=TRACE
        #[no_mangle]
        pub extern "C" fn ng_driver_set_max_level(level: u8) -> u32 {
            $crate::southward::log::set_max_level(level)
        }

        /// Get the driver's current runtime max log level (dynamic).
        #[no_mangle]
        pub extern "C" fn ng_driver_get_max_level() -> u8 {
            $crate::southward::log::get_max_level()
        }
        /// One process-resident runtime is bound before any concrete factory storage.
        #[doc(hidden)]
        pub static LIBRARY_RUNTIME: $crate::ffi::runtime::LibraryRuntime =
            $crate::ffi::runtime::LibraryRuntime::new();

        /// Initialize the runtime and concrete factory in the host's original domain.
        ///
        /// # Safety
        /// After exact SDK/build/export validation, `original` must point to a live
        /// Bootstrap and `out` to an initialized empty Option<io::Result<Shared<dyn DriverFactory>>>.
        /// Both peers must use this exact source/toolchain cohort. The result moves
        /// into the caller's slot; no raw Box or replacement Arc control is created.
        #[no_mangle]
        pub unsafe extern "C" fn ng_driver_initialize_factory(
            original: *const ::core::ffi::c_void,
            debug: bool,
            out: *mut ::core::ffi::c_void,
        ) {
            // SAFETY: The verified host supplies this exact initialized stack slot.
            let Some(output) = (unsafe {
                (out as *mut Option<::std::io::Result<::ng_gateway_runtime::allocation::Shared<dyn $crate::southward::DriverFactory>>>).as_mut()
            }) else { return; };
            if output.is_some() { return; }
            let result = (|| {
                // SAFETY: The host retains its Bootstrap through this synchronous call.
                let original = unsafe {
                    (original as *const $crate::ffi::runtime::Bootstrap).as_ref()
                }.ok_or(::std::io::ErrorKind::InvalidInput)?;
                let binding = LIBRARY_RUNTIME.initialize(original, concat!($driver_type, "-driver"))?;
                let handle = binding.handle().clone();
                let factory = $crate::ffi::runtime_aware::RuntimeAwareDriverFactory::try_new::<$factory>(
                    binding, $cap, <$factory as ::core::default::Default>::default,
                )?;
                // Logging begins only after runtime and concrete factory admission succeed.
                $crate::southward::log::init_driver_tracing(handle, debug);
                Ok(factory)
            })();
            *output = Some(result);
        }

    };
}

impl_downcast!(sync DriverFactory);
impl_downcast!(sync Driver);
impl_downcast!(sync RuntimeChannel);
impl_downcast!(sync RuntimeDevice);
impl_downcast!(sync RuntimePoint);
impl_downcast!(sync RuntimeAction);
impl_downcast!(sync RuntimeParameter);
impl_downcast!(sync DriverConfig);

/// Runtime change events that notify drivers of model updates at run-time.
///
/// These deltas are scoped to a single channel instance and are delivered in-order
/// (the delivery mechanism should ensure serialization per channel).
#[derive(Debug, Clone)]
pub enum RuntimeDelta {
    /// Device-level lifecycle and status changes
    DevicesChanged {
        added: Vec<Arc<dyn RuntimeDevice>>,
        updated: Vec<Arc<dyn RuntimeDevice>>,
        removed: Vec<Arc<dyn RuntimeDevice>>,
        status_changed: Vec<(Arc<dyn RuntimeDevice>, Status)>,
    },

    /// Points changed for a device (Removed passes full runtime points)
    PointsChanged {
        device: Arc<dyn RuntimeDevice>,
        added: Vec<Arc<dyn RuntimePoint>>,
        updated: Vec<Arc<dyn RuntimePoint>>,
        removed: Vec<Arc<dyn RuntimePoint>>,
    },

    /// Actions changed for a device (Removed passes full runtime actions)
    ActionsChanged {
        device: Arc<dyn RuntimeDevice>,
        added: Vec<Arc<dyn RuntimeAction>>,
        updated: Vec<Arc<dyn RuntimeAction>>,
        removed: Vec<Arc<dyn RuntimeAction>>,
    },
}

/// Factory trait for creating driver instances.
///
/// # Async runtime semantics
///
/// `create_driver` is asynchronous. When the host loads a `cdylib` driver,
/// the macro-generated entrypoint (`ng_driver_initialize_factory`) wraps the
/// concrete factory in [`crate::ffi::runtime_aware::RuntimeAwareDriverFactory`], which:
///
/// - spawns the inner construction future onto the driver's own
///   library runtime (so driver authors see driver tokio TLS for the entire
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
pub trait DriverFactory: DowncastSync + Send + Sync {
    /// Static observational contracts, available before initializing a native connector.
    fn capabilities(&self) -> &'static [capability::Definition] {
        &[]
    }
    /// Logical reservation for immutable material, including compilation staging and retained output.
    /// Zero means this channel needs no material compilation. This method performs no IO.
    fn preparation_bytes(&self, _: &dyn RuntimeChannel) -> DriverResult<usize> {
        Ok(0)
    }
    /// Compile exact resources without sockets, acquisition leases or durable side effects.
    /// The host retains this future through actual IO completion, including abandoned callers.
    async fn prepare_configuration(
        &self,
        context: preparation::Context,
    ) -> DriverResult<Option<Arc<dyn preparation::Resources>>> {
        context.check()?;
        Ok(None)
    }
    /// Verify compiled resources on the same native runtime as their compiler.
    async fn verify_configuration(
        &self,
        resources: Arc<dyn preparation::Resources>,
        context: preparation::Context,
    ) -> DriverResult<()> {
        resources.verify(context).await
    }
    /// Create a new driver instance with initialization context.
    ///
    /// Implementations should perform any one-shot bootstrap that lives
    /// for the entire driver lifetime — credential loading, PKI material,
    /// schema registries, internal background mailboxes — here, so the
    /// supervision `connect()` window stays tight.
    ///
    /// Returns a driver that is "ready but not connected" (the supervision
    /// loop will start the data plane via [`Driver::start`]).
    async fn create_driver(&self, ctx: SouthwardInitContext) -> DriverResult<Shared<dyn Driver>>;

    /// Convert a channel model to a runtime channel.
    fn convert_runtime_channel(
        &self,
        channel: ChannelModel,
    ) -> DriverResult<Arc<dyn RuntimeChannel>>;

    /// Convert a device model to a runtime device.
    fn convert_runtime_device(&self, device: DeviceModel) -> DriverResult<Arc<dyn RuntimeDevice>>;

    /// Convert a point model to a runtime point.
    fn convert_runtime_point(&self, point: PointModel) -> DriverResult<Arc<dyn RuntimePoint>>;

    /// Convert an action model to a runtime action.
    fn convert_runtime_action(&self, action: ActionModel) -> DriverResult<Arc<dyn RuntimeAction>>;
}

/// Core driver trait that all protocol drivers must implement
///
/// This trait defines the essential operations for any communication driver,
/// providing a unified interface for data collection, command execution,
/// and connection management.
#[async_trait]
pub trait Driver: DowncastSync + Send + Sync {
    /// Invoke a bounded, read-only driver capability on the owning runtime.
    async fn invoke_capability(
        &self,
        capability_id: &str,
        _: bytes::Bytes,
        _: capability::Context,
    ) -> DriverResult<capability::Reply> {
        Err(crate::error::DriverError::CapabilityNotSupported {
            capability_id: capability_id.to_owned(),
        })
    }

    /// Resolve the complete physical exclusion set without I/O or side effects.
    fn resolve_control_binding(
        &self,
        authority_id: PhysicalAuthorityId,
        request: ControlBindingRequest<'_>,
    ) -> DriverResult<ControlBinding>;
    /// Start the driver (asynchronous).
    ///
    /// Spawn workers, establish connections to field buses/devices, and begin periodic tasks.
    async fn start(&self) -> DriverResult<()>;

    /// Stop the driver and release resources.
    ///
    /// This method uses `&self` because implementations should use internal
    /// synchronization mechanisms (e.g., `RwLock`) to manage mutable state
    /// during shutdown. This allows stopping a driver that is already wrapped
    /// in `Arc` without requiring mutable access.
    async fn stop(&self) -> DriverResult<()>;

    /// Return a "physical collection group" key for a business device.
    ///
    /// When this returns `Some(key)`, the Collector will group devices by this key and call
    /// `collect_data()` once per group, passing multiple items in a single call.
    ///
    /// When this returns `None`, the Collector will call `collect_data()` with exactly one item.
    ///
    /// # Performance note
    /// This method must be **fast** and should avoid allocations.
    #[inline]
    fn collection_group_key(&self, _device: &dyn RuntimeDevice) -> Option<CollectionGroupKey> {
        None
    }

    /// Collect data from specified devices and points (group-aware batch API).
    ///
    /// # Input invariants (enforced by the Collector)
    /// - The Collector will never call this with an empty slice.
    /// - If `collection_group_key()` returns `None` for a device, the Collector guarantees
    ///   `items.len() == 1`.
    /// - If `collection_group_key()` returns `Some(k)`, the Collector guarantees all items
    ///   in the slice belong to the same `k`.
    async fn collect_data(
        &self,
        items: &[CollectItem],
        context: crate::collection::CollectionContext,
    ) -> DriverResult<crate::collection::CollectionOutcome>;

    /// Collection concurrency capability profile for this driver instance.
    ///
    /// The Collector uses this to bound the number of concurrent `collect_data()` calls
    /// (cross-group concurrency). Intra-group parallelism is the driver's responsibility
    /// inside `collect_data()`.
    ///
    /// # Performance
    /// This method must be **fast** and must not allocate.
    #[inline]
    fn collector_concurrency_profile(&self) -> CollectorConcurrencyProfile {
        CollectorConcurrencyProfile::serial()
    }

    /// Execute an action/command
    async fn execute_action(
        &self,
        device: Arc<dyn RuntimeDevice>,
        action: Arc<dyn RuntimeAction>,
        parameters: Vec<(Arc<dyn RuntimeParameter>, NGValue)>,
        context: ControlContext,
    ) -> DriverResult<ControlOutcome>;

    /// Write a single point (control-plane).
    ///
    /// Drivers must implement this to provide protocol-native write semantics.
    async fn write_point(
        &self,
        device: Arc<dyn RuntimeDevice>,
        point: Arc<dyn RuntimePoint>,
        value: &NGValue,
        context: ControlContext,
    ) -> DriverResult<ControlOutcome>;

    /// Subscribe to structured connection state updates.
    ///
    /// Implementations must return a `watch::Receiver<Arc<ConnectionState>>` which reflects
    /// the driver's current connectivity as a **snapshot stream** (watch semantics).
    fn subscribe_connection_state(&self) -> watch::Receiver<Arc<ConnectionState>>;
}

pub trait DriverConfig: DowncastSync + Send + Sync + Debug {}

/// Channel trait for channel-specific runtime settings
pub trait RuntimeChannel: DowncastSync + Send + Sync + Debug {
    /// Get the channel's unique identifier
    fn id(&self) -> i32;
    /// Get the channel's name
    fn name(&self) -> &str;
    /// Get the channel's driver id
    fn driver_id(&self) -> i32;
    /// Get the channel's collection type
    fn collection_type(&self) -> CollectionType;
    /// Get the channel's report type
    fn report_type(&self) -> ReportType;
    /// Get the channel's period
    fn period(&self) -> Option<u32>;
    /// Get the channel's status
    fn status(&self) -> Status;
    /// Get the channel's connection policy
    fn connection_policy(&self) -> &ConnectionPolicy;
    /// Get the channel's configuration
    fn config(&self) -> &dyn DriverConfig;
    /// Check if the channel is collectable
    #[inline]
    fn collectable(&self) -> bool {
        matches!(self.collection_type(), CollectionType::Collection)
    }
}

pub trait RuntimeDevice: DowncastSync + Send + Sync + Debug {
    /// Get the device's unique identifier
    fn id(&self) -> i32;

    /// Get the device's name
    fn device_name(&self) -> &str;

    /// Get the device's key
    fn device_type(&self) -> &str;

    /// Get the device's channel ID
    fn channel_id(&self) -> i32;

    /// Get the device's status
    fn status(&self) -> Status;
}

/// Data point trait for protocol-specific data definitions
pub trait RuntimePoint: DowncastSync + Send + Sync + Debug {
    /// Get the data point's unique identifier
    fn id(&self) -> i32;

    /// Get the data point's device ID
    fn device_id(&self) -> i32;

    /// Get the data point's name
    fn name(&self) -> &str;

    /// Get the data point's key
    fn key(&self) -> &str;

    /// Get the data point's type
    fn r#type(&self) -> DataPointType;

    /// Get the data point's data type
    fn data_type(&self) -> DataType;

    /// Get the data point's access mode (Read, Write, ReadWrite)
    fn access_mode(&self) -> AccessMode;

    /// Get the data point's unit
    fn unit(&self) -> Option<&str>;

    /// Get the data point's minimum value
    fn min_value(&self) -> Option<f64>;

    /// Get the data point's maximum value
    fn max_value(&self) -> Option<f64>;

    /// Get the logical-layer transform rules for this point.
    ///
    /// This is always present. Identity semantics are defined by `Transform`.
    fn transform(&self) -> &Transform;

    /// Get the wire data type (protocol-level, memory-layout semantics).
    ///
    /// This is a convenience alias for `data_type()` to improve readability
    /// in hot-path driver code.
    #[inline]
    fn wire_data_type(&self) -> DataType {
        self.data_type()
    }

    /// Get the logical data type (northward-facing semantics).
    ///
    /// This is derived from `transform().transform_data_type` and falls back to the
    /// wire data type when not configured.
    #[inline]
    fn logical_data_type(&self) -> DataType {
        self.transform().resolve_logical_datatype(self.data_type())
    }

    /// Check if the point is readable (Read/ReadWrite)
    #[inline]
    fn readable(&self) -> bool {
        matches!(self.access_mode(), AccessMode::Read | AccessMode::ReadWrite)
    }

    /// Check if the point is writable (Write/ReadWrite)
    #[inline]
    fn writable(&self) -> bool {
        matches!(
            self.access_mode(),
            AccessMode::Write | AccessMode::ReadWrite
        )
    }
}

pub trait RuntimeParameter: DowncastSync + Send + Sync + Debug {
    /// Get the parameter's name
    fn name(&self) -> &str;

    /// Get the parameter's key
    fn key(&self) -> &str;

    /// Get the parameter's data type
    fn data_type(&self) -> DataType;

    /// Get the parameter's required status
    fn required(&self) -> bool;

    /// Borrow the immutable configured default without copying its payload.
    fn default_value(&self) -> Option<&serde_json::Value>;

    /// Get the parameter's max value
    fn max_value(&self) -> Option<f64>;

    /// Get the parameter's min value
    fn min_value(&self) -> Option<f64>;

    /// Get the logical-layer transform rules for this parameter.
    fn transform(&self) -> &Transform;

    /// Get the wire data type (protocol-level, memory-layout semantics).
    #[inline]
    fn wire_data_type(&self) -> DataType {
        self.data_type()
    }

    /// Get the logical data type (gateway-facing semantics).
    #[inline]
    fn logical_data_type(&self) -> DataType {
        self.transform().resolve_logical_datatype(self.data_type())
    }
}

/// Action trait for protocol-specific RPC commands
pub trait RuntimeAction: DowncastSync + Send + Sync + Debug {
    /// Get the action's unique identifier
    fn id(&self) -> i32;

    /// Get the action's name
    fn name(&self) -> &str;

    /// Get the action's device ID
    fn device_id(&self) -> i32;

    /// Get the action's command
    fn command(&self) -> &str;

    /// Borrow the immutable parameter snapshot admitted during configuration.
    fn input_parameters(&self) -> &[Arc<dyn RuntimeParameter>];
}

/// A stable "physical collection group" identifier for grouping devices within a protocol driver.
///
/// # Design goals
/// - **Fixed-size value type**: safe to use as a `HashMap` key with zero allocations.
/// - **Object-safe**: usable from `dyn Driver` without generics/lifetimes.
/// - **Cross-protocol safe**: callers should set a `kind` namespace to avoid collisions.
///
/// # Wire format
/// The key is 16 bytes:
/// - Bytes `[0..4)`: `kind` (big-endian `u32`)
/// - Bytes `[4..16)`: protocol-defined payload (12 bytes)
#[derive(Copy, Clone, Eq, PartialEq, Hash)]
pub struct CollectionGroupKey(pub [u8; 16]);

impl CollectionGroupKey {
    /// Build a key from a `kind` namespace and a `u64` value.
    ///
    /// Layout: `[kind:4][0:4][v:8]` (big-endian).
    #[inline]
    pub fn from_u64(kind: u32, v: u64) -> Self {
        let mut out = [0u8; 16];
        out[0..4].copy_from_slice(&kind.to_be_bytes());
        out[8..16].copy_from_slice(&v.to_be_bytes());
        Self(out)
    }

    /// Build a key from a `kind` namespace and two `u64` values.
    ///
    /// Layout: `[kind:4][a_low48:6][b_low48:6]` (big-endian).
    ///
    /// Note: this intentionally truncates both inputs to 48 bits to fit 12 bytes payload.
    /// For full-width identity, prefer `from_bytes` or `from_hash128`.
    #[inline]
    pub fn from_pair_u64(kind: u32, a: u64, b: u64) -> Self {
        #[inline]
        fn write_u48_be(dst: &mut [u8], v: u64) {
            let x = v & 0x0000_FFFF_FFFF_FFFF;
            dst[0] = ((x >> 40) & 0xFF) as u8;
            dst[1] = ((x >> 32) & 0xFF) as u8;
            dst[2] = ((x >> 24) & 0xFF) as u8;
            dst[3] = ((x >> 16) & 0xFF) as u8;
            dst[4] = ((x >> 8) & 0xFF) as u8;
            dst[5] = (x & 0xFF) as u8;
        }

        let mut out = [0u8; 16];
        out[0..4].copy_from_slice(&kind.to_be_bytes());
        write_u48_be(&mut out[4..10], a);
        write_u48_be(&mut out[10..16], b);
        Self(out)
    }

    /// Build a key from a `kind` namespace and an arbitrary 12-byte payload.
    #[inline]
    pub fn from_bytes(kind: u32, payload: [u8; 12]) -> Self {
        let mut out = [0u8; 16];
        out[0..4].copy_from_slice(&kind.to_be_bytes());
        out[4..16].copy_from_slice(&payload);
        Self(out)
    }

    /// Build a key from a `kind` namespace and a stable 128-bit hash.
    ///
    /// The payload stores the first 12 bytes of the hash; callers should choose a
    /// stable hash function and seed to keep grouping keys consistent across restarts.
    #[inline]
    pub fn from_hash128(kind: u32, hash: [u8; 16]) -> Self {
        let mut payload = [0u8; 12];
        payload.copy_from_slice(&hash[0..12]);
        Self::from_bytes(kind, payload)
    }

    /// Return the `kind` namespace embedded in this key.
    #[inline]
    pub fn kind(&self) -> u32 {
        u32::from_be_bytes([self.0[0], self.0[1], self.0[2], self.0[3]])
    }
}

impl fmt::Debug for CollectionGroupKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "CollectionGroupKey(kind=0x{:08X}, payload=0x",
            self.kind()
        )?;
        for b in &self.0[4..16] {
            write!(f, "{:02X}", b)?;
        }
        write!(f, ")")
    }
}

/// A single collection item passed from the Collector to a driver.
///
/// Each item represents a business device with its points. Drivers may aggregate multiple
/// items that belong to the same physical session/group (e.g., Modbus slave ID).
pub type CollectItem = (Arc<dyn RuntimeDevice>, Arc<[Arc<dyn RuntimePoint>]>);
