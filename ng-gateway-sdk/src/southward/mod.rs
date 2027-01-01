use bytes::Bytes;
use commissioning::{
    Context as CommissioningContext, Features, IsolatedTarget, ObservationScope, ReadExtension,
    Session,
};
use serde_json::Value;
use watch::Receiver;
pub mod codec;
/// Restricted onboarding and passive observation contracts.
pub mod commissioning;
pub mod concurrency;
pub mod log;
pub mod model;
pub mod opcua_client;
pub mod preparation;
pub mod supervised;

pub mod transport;
pub mod types;
pub mod validation;
pub mod wire;

use crate::{
    admission::ByteBudget,
    allocation::Shared,
    capability::{Context as CapabilityContext, Definition, Reply},
    collection::{
        compiled::CompiledProtocolPlan, plan::CollectionPlan, CollectionContext, CollectionOutcome,
    },
    control::{ControlBindingRequest, ControlContext, ControlOutcome},
    error::{DriverError, DriverResult},
    ingress::IngressGeneration,
    southward::preparation::{Context, Resources},
    supervision::state::ConnectionState,
    transform::Transform,
};

use async_trait::async_trait;
use concurrency::CollectorConcurrencyProfile;
use downcast_rs::{impl_downcast, DowncastSync};
use model::{
    ActionModel, ChannelModel, ConnectionPolicy, DeviceModel, PointModel, SouthwardInitContext,
};
use ng_gateway_models::{
    collection::{CollectionPlanCacheKey, SessionCapabilities},
    control::{
        binding::{ControlBinding, PhysicalAuthorityId},
        method::{ActionTarget, MethodInput},
    },
    key::SnapshotScope,
    sample::FeedbackBasis,
    value::{data_type::DataType, range::NumericBound, NGValue},
};
use std::{
    fmt::{Debug, Formatter, Result as FmtResult},
    sync::Arc,
};
use tokio::sync::watch;
use types::{AccessMode, CollectionType, DataPointType, ReportType, Status};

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
            fn commissioning_features(&self) -> $crate::southward::commissioning::Features {
                <$component as $crate::supervision::protocol::Connector>::commissioning_features()
            }
            fn prepare_isolated(&self, target: $crate::southward::commissioning::IsolatedTarget,
                context: &$crate::southward::commissioning::Context)
                -> $crate::error::DriverResult<::std::sync::Arc<dyn $crate::southward::commissioning::Session>> {
                <$component as $crate::supervision::protocol::Connector>::prepare_isolated(target, context)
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
            ) -> $crate::error::DriverResult<$crate::allocation::Shared<dyn $crate::southward::Driver>> {
                let output = $crate::allocation::PreparedShared::<$crate::southward::supervised::SupervisedDriver<$component>>::try_new(&ctx.allocation_budget)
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
            converter_ty = $model_convert,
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
            fn commissioning_features(&self) -> $crate::southward::commissioning::Features {
                <$component as $crate::supervision::protocol::Connector>::commissioning_features()
            }
            fn prepare_isolated(&self, target: $crate::southward::commissioning::IsolatedTarget,
                context: &$crate::southward::commissioning::Context)
                -> $crate::error::DriverResult<::std::sync::Arc<dyn $crate::southward::commissioning::Session>> {
                <$component as $crate::supervision::protocol::Connector>::prepare_isolated(target, context)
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
            ) -> $crate::error::DriverResult<$crate::allocation::Shared<dyn $crate::southward::Driver>> {
                let output = $crate::allocation::PreparedShared::<$crate::southward::supervised::SupervisedDriver<$component>>::try_new(&ctx.allocation_budget)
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
            converter_ty = $model_convert,
            metadata_fn = $metadata_fn,
            channel_capacity = 100 $(+ $cap * 0 + $cap)?
        );
    };

    // Private core to eliminate duplication. Accepts Option description.
    (@core name = $name:expr, description = $desc_opt:expr, driver_type = $driver_type:expr, factory_ty = $factory:ty, converter_ty = $converter:ty, metadata_fn = $metadata_fn:path, channel_capacity = $cap:expr) => {
        #[doc(hidden)]
        pub const NG_DRIVER_TYPE: &str = $driver_type;

        // Lazily materialize metadata JSON bytes inside the plugin to avoid
        // allocations across the FFI boundary. Host copies immediately.
        #[doc(hidden)]
        pub static NG_DRIVER_METADATA_JSON: ::std::sync::LazyLock<Vec<u8>> =
            ::std::sync::LazyLock::new(|| {
                let md: $crate::ui_schema::DriverSchemas = $metadata_fn();
                // MUST NOT panic across FFI boundaries; return empty metadata on serialization error.
                ::serde_json::to_vec(&md).unwrap_or_else(|_| ::std::vec::Vec::new())
            });

        $crate::ng_native_artifact_entry_v5!(
            $crate::ffi::abi::NG_PLUGIN_SOUTHWARD,
            NG_DRIVER_TYPE,
            $name,
            $desc_opt,
            NG_DRIVER_METADATA_JSON,
            $crate::southward::log::set_log_sink,
            $crate::southward::log::set_max_level,
            $crate::southward::log::poll_log_retirement,
            ng_gateway_create_factory_v5,
            $crate::ffi::factory::release::<
                $crate::allocation::Shared<dyn $crate::southward::DriverFactory>,
            >,
            ::core::option::Option::None,
            ::core::option::Option::None,
            ::core::option::Option::None,
            $crate::ffi::factory::visit_driver_capabilities,
            ::core::option::Option::Some($crate::ffi::southward_instance::create),
            ::core::option::Option::Some($crate::ffi::southward_instance::run),
            ::core::option::Option::Some($crate::ffi::southward_instance::schedule),
            ::core::option::Option::Some($crate::ffi::southward_instance::capabilities),
            ::core::option::Option::Some($crate::ffi::southward_instance::collection::prepare),
            ::core::option::Option::Some($crate::ffi::southward_instance::collection::start),
            ::core::option::Option::Some($crate::ffi::southward_instance::collection::visit),
            ::core::option::Option::Some($crate::ffi::southward_instance::control::resolve),
            ::core::option::Option::Some($crate::ffi::southward_instance::control::start),
            if <$converter as $crate::supervision::converter::SouthwardModelConverter>::CHECK_BINDINGS.is_some() {
                ::core::option::Option::Some($crate::ffi::driver_conversion::validate::<$converter>)
            } else {
                ::core::option::Option::None
            }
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
                    concat!($driver_type, "-driver"),
                    make_native_factory,
                )
            }
        }

        fn make_native_factory(
            binding: $crate::ffi::runtime::LibraryBinding,
            debug: bool,
        ) -> ::std::io::Result<$crate::allocation::Shared<dyn $crate::southward::DriverFactory>> {
            let handle = binding.handle().clone();
            let log_budget = binding.budget().clone();
            let factory = $crate::ffi::runtime_aware::RuntimeAwareDriverFactory::try_new::<$factory>(
                binding, $cap, <$factory as ::core::default::Default>::default,
            )?;
            // Logging begins only after runtime and concrete factory admission succeed.
            $crate::southward::log::init_driver_tracing(handle, log_budget, debug)?;
            Ok(factory)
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
/// the macro-generated entrypoint (`ng_gateway_plugin_v5`) wraps the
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
    /// Pure capabilities available without creating a channel or opening a connection.
    fn commissioning_features(&self) -> Features {
        Features::NONE
    }

    /// Return a dormant session. No driver lifecycle, network or durable work is permitted here.
    fn prepare_isolated(
        &self,
        _: IsolatedTarget,
        _: &CommissioningContext,
    ) -> DriverResult<Arc<dyn Session>> {
        Err(DriverError::CapabilityNotSupported {
            capability_id: "commissioning.isolated".into(),
        })
    }
    /// Static observational contracts, available before initializing a native connector.
    fn capabilities(&self) -> &'static [Definition] {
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
        context: Context,
    ) -> DriverResult<Option<Arc<dyn Resources>>> {
        context.check()?;
        Ok(None)
    }
    /// Verify compiled resources on the same native runtime as their compiler.
    async fn verify_configuration(
        &self,
        resources: Arc<dyn Resources>,
        context: Context,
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
    /// Append validated reads on the exact existing connection without a protocol request.
    /// On success the driver must call publish once at the receive boundary. All other drivers refuse.
    fn extend_reads(
        &self,
        _: ReadExtension<'_>,
        _: &mut dyn FnMut() -> DriverResult<()>,
    ) -> DriverResult<()> {
        Err(DriverError::CapabilityNotSupported {
            capability_id: "commissioning.read_extension".into(),
        })
    }

    /// Bind only the currently installed connection. Never initiates or changes device traffic.
    fn prepare_observation(&self, _: ObservationScope) -> DriverResult<Arc<dyn Session>> {
        Err(DriverError::CapabilityNotSupported {
            capability_id: "commissioning.observe".into(),
        })
    }
    /// Invoke a bounded, read-only driver capability on the owning runtime.
    async fn invoke_capability(
        &self,
        capability_id: &str,
        _: Bytes,
        _: CapabilityContext,
    ) -> DriverResult<Reply> {
        Err(DriverError::CapabilityNotSupported {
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
    fn collection_group_key(&self, _device: &dyn RuntimeDevice) -> Option<CollectionGroupKey> {
        None
    }

    /// Query the negotiated protocol capabilities of the active session fenced at
    /// `expected_generation`. Returns `Ok(None)` when capability discovery is incomplete.
    fn session_capabilities(
        &self,
        expected_generation: IngressGeneration,
    ) -> DriverResult<Option<SessionCapabilities>>;

    /// Compile an immutable protocol-specific collection plan for one scheduled group
    /// bound to `expected_generation` and `plan_key`, metering allocations to `budget`.
    fn compile_collection_plan(
        &self,
        expected_generation: IngressGeneration,
        items: &[CollectItem],
        expected: &Arc<CollectionPlan>,
        plan_key: CollectionPlanCacheKey,
        budget: &ByteBudget,
    ) -> DriverResult<Arc<dyn CompiledProtocolPlan>>;

    /// Execute a previously compiled protocol collection plan using only per-tick
    /// dynamic state (`context`: identity, absolute deadline, cancellation).
    async fn execute_compiled_plan(
        &self,
        plan: &Arc<dyn CompiledProtocolPlan>,
        context: CollectionContext,
    ) -> DriverResult<CollectionOutcome>;

    /// Collection concurrency capability profile for this driver instance.
    ///
    /// The Collector uses this to bound the number of concurrent `collect_data()` calls
    /// (cross-group concurrency). Intra-group parallelism is the driver's responsibility
    /// inside `collect_data()`.
    ///
    /// # Performance
    /// This method must be **fast** and must not allocate.
    fn collector_concurrency_profile(&self) -> CollectorConcurrencyProfile {
        CollectorConcurrencyProfile::serial()
    }

    /// Invoke an object-qualified, ordered method independent of scalar parameter writes.
    async fn invoke_method(
        &self,
        _: Arc<dyn RuntimeDevice>,
        _: Arc<dyn RuntimeAction>,
        _: Vec<MethodInput>,
        _: ControlContext,
    ) -> DriverResult<ControlOutcome> {
        Err(DriverError::CapabilityNotSupported {
            capability_id: "control.method".into(),
        })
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
    fn subscribe_connection_state(&self) -> Receiver<Arc<ConnectionState>>;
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
    /// Bound all retained channel buffers after synchronous conversion.
    ///
    /// Include unused capacity, boxed values and nested allocations. The SDK
    /// adds the channel value and its Arc header. Return `None` to keep the
    /// complete conversion charge when the driver cannot prove a tighter bound.
    fn retained_backing_bytes(&self) -> Option<usize> {
        None
    }
    /// Check if the channel is collectable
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
    /// Declared proof available for passive control feedback. Unsupported
    /// points cannot be enrolled, even when their values appear readable.
    fn feedback_basis(&self) -> Option<FeedbackBasis> {
        None
    }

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

    /// Fixed immutable snapshot namespace assigned to this point at configuration activation.
    ///
    /// Telemetry points always map to [`SnapshotScope::Telemetry`]. Attribute points
    /// default to [`SnapshotScope::ClientAttribute`] unless configured as shared or
    /// server attributes. Changing a point's scope requires re-activation with a new generation.
    fn snapshot_scope(&self) -> SnapshotScope {
        match self.r#type() {
            DataPointType::Telemetry => SnapshotScope::Telemetry,
            DataPointType::Attribute => SnapshotScope::ClientAttribute,
        }
    }

    /// Get the data point's data type
    fn data_type(&self) -> DataType;

    /// Get the data point's access mode (Read, Write, ReadWrite)
    fn access_mode(&self) -> AccessMode;

    /// Get the data point's unit
    fn unit(&self) -> Option<&str>;

    /// Get the data point's minimum value
    fn min_value(&self) -> Option<NumericBound>;

    /// Get the data point's maximum value
    fn max_value(&self) -> Option<NumericBound>;

    /// Get the logical-layer transform rules for this point.
    ///
    /// This is always present. Identity semantics are defined by `Transform`.
    fn transform(&self) -> &Transform;

    /// Bound the point's exclusively owned backing after conversion, in bytes.
    ///
    /// Include the allocated capacity of every owned buffer that lives with the
    /// point. The SDK accounts for the point value and its `Arc` control block.
    /// Return `None` to retain the converter's conservative admission charge.
    fn retained_backing_bytes(&self) -> Option<usize> {
        None
    }

    /// Get the wire data type (protocol-level, memory-layout semantics).
    ///
    /// This is a convenience alias for `data_type()` to improve readability
    /// in hot-path driver code.
    fn wire_data_type(&self) -> DataType {
        self.data_type()
    }

    /// Get the logical data type (northward-facing semantics).
    ///
    /// This is derived from `transform().transform_data_type` and falls back to the
    /// wire data type when not configured.
    fn logical_data_type(&self) -> DataType {
        self.transform().resolve_logical_datatype(self.data_type())
    }

    /// Check if the point is readable (Read/ReadWrite)
    fn readable(&self) -> bool {
        matches!(self.access_mode(), AccessMode::Read | AccessMode::ReadWrite)
    }

    /// Check if the point is writable (Write/ReadWrite)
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
    fn default_value(&self) -> Option<&Value>;

    /// Get the parameter's max value
    fn max_value(&self) -> Option<NumericBound>;

    /// Get the parameter's min value
    fn min_value(&self) -> Option<NumericBound>;

    /// Get the logical-layer transform rules for this parameter.
    fn transform(&self) -> &Transform;

    /// Get the wire data type (protocol-level, memory-layout semantics).
    fn wire_data_type(&self) -> DataType {
        self.data_type()
    }

    /// Get the logical data type (gateway-facing semantics).
    fn logical_data_type(&self) -> DataType {
        self.transform().resolve_logical_datatype(self.data_type())
    }
}

/// Action trait for protocol-specific RPC commands
pub trait RuntimeAction: DowncastSync + Send + Sync + Debug {
    /// The driver must retain the exact operation kind and object-bound signature.
    fn target(&self) -> &ActionTarget;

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
    pub fn from_pair_u64(kind: u32, a: u64, b: u64) -> Self {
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
    pub fn from_hash128(kind: u32, hash: [u8; 16]) -> Self {
        let mut payload = [0u8; 12];
        payload.copy_from_slice(&hash[0..12]);
        Self::from_bytes(kind, payload)
    }

    /// Return the `kind` namespace embedded in this key.
    pub fn kind(&self) -> u32 {
        u32::from_be_bytes([self.0[0], self.0[1], self.0[2], self.0[3]])
    }
}

impl Debug for CollectionGroupKey {
    fn fmt(&self, f: &mut Formatter<'_>) -> FmtResult {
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
