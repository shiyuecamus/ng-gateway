//! Supervised southward driver wrapper.
//!
//! This module provides `SupervisedDriver`, an SDK-managed implementation of `Driver`
//! built on top of the unified supervision loop.
//!
//! # Design goals
//! - Data-plane hot path reads the handle via `HandleCell` (lock-free).
//! - Connection lifecycle is governed by `SupervisorLoop`.
//! - State subscription is the single authoritative `watch<Arc<ConnectionState>>`.

use super::super::{
    control::{ControlBindingRequest, ControlContext, ControlOutcome},
    error::{DriverError, DriverResult},
    southward::{
        commissioning, concurrency::CollectorConcurrencyProfile, CollectItem, CollectionGroupKey,
        Driver, RuntimeAction, RuntimeDevice, RuntimeParameter, RuntimePoint,
    },
    supervision::{
        protocol::Connector,
        r#loop::{SupervisorHandle, SupervisorLoop},
        state::ConnectionState,
    },
};
use crate::{
    admission::ByteBudget,
    capability::{Context, Reply},
    collection::{
        compiled::CompiledProtocolPlan, plan::CollectionPlan, CollectionContext, CollectionOutcome,
    },
    ingress::IngressGeneration,
};
use async_trait::async_trait;
use bytes::Bytes;
use downcast_rs::{impl_downcast, DowncastSync};
use ng_gateway_models::{
    collection::{CollectionPlanCacheKey, SessionCapabilities},
    control::{
        binding::{ControlBinding, PhysicalAuthorityId},
        method::MethodInput,
    },
    value::NGValue,
};
use std::{mem, sync::Arc};
use tokio::sync::{watch, Mutex};
use watch::Receiver;

/// Data-plane handle contract for supervised southward drivers.
///
/// This is the **hot-path** interface that `SupervisedDriver` delegates to when connected.
/// Implementations should keep methods efficient and avoid allocations where possible.
#[async_trait]
pub trait SouthwardHandle: DowncastSync + Send + Sync + 'static {
    /// Append validated reads on the exact existing connection without a protocol request.
    /// On success the driver must call publish once at the receive boundary. All other drivers refuse.
    fn extend_reads(
        &self,
        _: commissioning::ReadExtension<'_>,
        _: &mut dyn FnMut() -> DriverResult<()>,
    ) -> DriverResult<()> {
        Err(DriverError::CapabilityNotSupported {
            capability_id: "commissioning.read_extension".into(),
        })
    }

    /// Prepare an observation over the current native session. No data is collected until Open.
    fn prepare_observation(
        &self,
        _: commissioning::ObservationScope,
    ) -> DriverResult<Arc<dyn commissioning::Session>> {
        Err(DriverError::CapabilityNotSupported {
            capability_id: "commissioning.observe".into(),
        })
    }

    /// Resolve every physical claim in the exact validated write plan without I/O.
    fn resolve_control_binding(
        &self,
        authority_id: PhysicalAuthorityId,
        request: ControlBindingRequest<'_>,
    ) -> DriverResult<ControlBinding>;
    /// Return collection group key (must be fast and allocation-free).
    fn collection_group_key(&self, device: &dyn RuntimeDevice) -> Option<CollectionGroupKey> {
        let _ = device;
        None
    }

    /// Collection concurrency capability profile for this handle.
    ///
    /// When connected, `SupervisedDriver` will prefer this value over any connector/default hint.
    /// Implementations should return a stable value and avoid allocations.
    fn collector_concurrency_profile(&self) -> CollectorConcurrencyProfile {
        CollectorConcurrencyProfile::serial()
    }

    /// Return the active session's negotiated protocol capabilities, or `None` when
    /// handshake or capability discovery has not completed yet.
    ///
    /// Returning `None` strictly prevents the collector from reusing any compiled
    /// collection plan against unknown peer bounds.
    fn session_capabilities(&self) -> Option<SessionCapabilities>;

    /// Compile an immutable protocol-specific collection plan for one scheduled group.
    ///
    /// Implementations MUST charge retained protocol plan metadata and prebuilt frames
    /// to `budget` and keep that lease alive until the returned plan is dropped.
    fn compile_collection_plan(
        &self,
        items: &[CollectItem],
        expected: &Arc<CollectionPlan>,
        plan_key: CollectionPlanCacheKey,
        budget: &ByteBudget,
    ) -> DriverResult<Arc<dyn CompiledProtocolPlan>>;

    /// Execute a previously compiled protocol collection plan using only per-tick
    /// dynamic state (identity, absolute deadline, cancellation).
    async fn execute_compiled_plan(
        &self,
        plan: &Arc<dyn CompiledProtocolPlan>,
        context: CollectionContext,
    ) -> DriverResult<CollectionOutcome>;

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

    async fn execute_action(
        &self,
        device: Arc<dyn RuntimeDevice>,
        action: Arc<dyn RuntimeAction>,
        parameters: Vec<(Arc<dyn RuntimeParameter>, NGValue)>,
        context: ControlContext,
    ) -> DriverResult<ControlOutcome>;

    async fn write_point(
        &self,
        device: Arc<dyn RuntimeDevice>,
        point: Arc<dyn RuntimePoint>,
        value: &NGValue,
        context: ControlContext,
    ) -> DriverResult<ControlOutcome>;
}

impl_downcast!(sync SouthwardHandle);

/// An SDK-supervised `Driver` backed by `SupervisorLoop`.
///
/// `C::Handle` is the data-plane handle published by the supervision loop.
pub struct SupervisedDriver<C>
where
    C: Connector,
    C::Handle: SouthwardHandle,
{
    supervisor: Arc<SupervisorLoop<C>>,
    lifecycle: Mutex<DriverLifecycle>,
    /// Default concurrency profile before the handle becomes available.
    ///
    /// This is used by the ABI runtime adapter and the Collector to size semaphores
    /// before the first successful connect publishes the handle.
    concurrency_profile_default: CollectorConcurrencyProfile,
}

enum DriverLifecycle {
    Idle,
    Running(SupervisorHandle),
    Stopped(Option<SupervisorHandle>),
}

impl<C> SupervisedDriver<C>
where
    C: Connector,
    C::Handle: SouthwardHandle,
{
    /// Create a supervised driver from an already configured supervisor loop.
    pub fn new(supervisor: SupervisorLoop<C>) -> Self {
        Self::new_with_concurrency_profile(supervisor, CollectorConcurrencyProfile::serial())
    }

    /// Create a supervised driver with an explicit default concurrency profile.
    pub fn new_with_concurrency_profile(
        supervisor: SupervisorLoop<C>,
        concurrency_profile_default: CollectorConcurrencyProfile,
    ) -> Self {
        Self {
            supervisor: Arc::new(supervisor),
            lifecycle: Mutex::new(DriverLifecycle::Idle),
            concurrency_profile_default,
        }
    }

    fn load_handle(&self) -> DriverResult<Arc<C::Handle>> {
        self.supervisor
            .load_handle()
            .ok_or(DriverError::ServiceUnavailable)
    }
}

#[async_trait]
impl<C> Driver for SupervisedDriver<C>
where
    C: Connector,
    C::Handle: SouthwardHandle,
{
    fn extend_reads(
        &self,
        input: commissioning::ReadExtension<'_>,
        publish: &mut dyn FnMut() -> DriverResult<()>,
    ) -> DriverResult<()> {
        self.load_handle()?.extend_reads(input, publish)
    }

    fn prepare_observation(
        &self,
        scope: commissioning::ObservationScope,
    ) -> DriverResult<Arc<dyn commissioning::Session>> {
        self.load_handle()?.prepare_observation(scope)
    }

    async fn invoke_capability(
        &self,
        capability_id: &str,
        request: Bytes,
        context: Context,
    ) -> DriverResult<Reply> {
        self.supervisor
            .invoke_driver_capability(capability_id, request, context)
            .await
    }

    fn resolve_control_binding(
        &self,
        authority_id: PhysicalAuthorityId,
        request: ControlBindingRequest<'_>,
    ) -> DriverResult<ControlBinding> {
        self.load_handle()?
            .resolve_control_binding(authority_id, request)
    }
    async fn start(&self) -> DriverResult<()> {
        let mut lifecycle = self.lifecycle.lock().await;
        match &*lifecycle {
            DriverLifecycle::Running(_) => return Ok(()),
            DriverLifecycle::Stopped(_) => {
                return Err(DriverError::InvalidStateError("Stopped driver cannot be restarted; create a new instance after confirmed cleanup".into()));
            }
            DriverLifecycle::Idle => {}
        }
        *lifecycle = DriverLifecycle::Running(Arc::clone(&self.supervisor).start());
        Ok(())
    }

    async fn stop(&self) -> DriverResult<()> {
        let mut lifecycle = self.lifecycle.lock().await;
        if !matches!(&*lifecycle, DriverLifecycle::Stopped(_)) {
            let previous = mem::replace(&mut *lifecycle, DriverLifecycle::Stopped(None));
            if let DriverLifecycle::Running(handle) = previous {
                *lifecycle = DriverLifecycle::Stopped(Some(handle));
            }
        }
        if let DriverLifecycle::Stopped(Some(handle)) = &*lifecycle {
            handle
                .stop()
                .await
                .map_err(|error| DriverError::ShutdownIncomplete {
                    reason: error.to_string(),
                })?;
        } else {
            self.supervisor
                .shutdown_connector()
                .await
                .map_err(|error| DriverError::ShutdownIncomplete {
                    reason: error.to_string(),
                })?;
        }
        Ok(())
    }

    fn collection_group_key(&self, device: &dyn RuntimeDevice) -> Option<CollectionGroupKey> {
        self.supervisor
            .load_handle()
            .and_then(|h| h.collection_group_key(device))
    }

    fn collector_concurrency_profile(&self) -> CollectorConcurrencyProfile {
        self.supervisor
            .load_handle()
            .map(|h| h.collector_concurrency_profile())
            .unwrap_or(self.concurrency_profile_default)
    }

    fn session_capabilities(
        &self,
        expected_generation: IngressGeneration,
    ) -> DriverResult<Option<SessionCapabilities>> {
        let h = self
            .supervisor
            .load_handle_at_generation(expected_generation)
            .ok_or(DriverError::ServiceUnavailable)?;
        Ok(h.session_capabilities())
    }

    fn compile_collection_plan(
        &self,
        expected_generation: IngressGeneration,
        items: &[CollectItem],
        expected: &Arc<CollectionPlan>,
        plan_key: CollectionPlanCacheKey,
        budget: &ByteBudget,
    ) -> DriverResult<Arc<dyn CompiledProtocolPlan>> {
        if plan_key.session_generation.get() != expected_generation.session_epoch {
            return Err(DriverError::ServiceUnavailable);
        }
        let h = self
            .supervisor
            .load_handle_at_generation(expected_generation)
            .ok_or(DriverError::ServiceUnavailable)?;
        if h.session_capabilities() != Some(plan_key.capabilities) {
            return Err(DriverError::ServiceUnavailable);
        }
        let compiled = h.compile_collection_plan(items, expected, plan_key, budget)?;
        if compiled.cache_key() != plan_key {
            return Err(DriverError::ConfigurationError(
                "compiled protocol plan cache key does not match requested key".into(),
            ));
        }
        Ok(compiled)
    }

    async fn execute_compiled_plan(
        &self,
        plan: &Arc<dyn CompiledProtocolPlan>,
        context: CollectionContext,
    ) -> DriverResult<CollectionOutcome> {
        let generation = context.identity().generation;
        if plan.cache_key().session_generation.get() != generation.session_epoch {
            return Err(DriverError::ServiceUnavailable);
        }
        let h = self
            .supervisor
            .load_handle_at_generation(generation)
            .ok_or(DriverError::ServiceUnavailable)?;
        if h.session_capabilities() != Some(plan.cache_key().capabilities) {
            return Err(DriverError::ServiceUnavailable);
        }
        h.execute_compiled_plan(plan, context).await
    }

    async fn execute_action(
        &self,
        device: Arc<dyn RuntimeDevice>,
        action: Arc<dyn RuntimeAction>,
        parameters: Vec<(Arc<dyn RuntimeParameter>, NGValue)>,
        context: ControlContext,
    ) -> DriverResult<ControlOutcome> {
        let h = self
            .supervisor
            .load_handle_at_generation(context.target().generation)
            .ok_or_else(|| {
                DriverError::InvalidStateError(
                    "control association generation is no longer active".into(),
                )
            })?;
        context.remaining()?;
        h.execute_action(device, action, parameters, context).await
    }

    async fn invoke_method(
        &self,
        device: Arc<dyn RuntimeDevice>,
        action: Arc<dyn RuntimeAction>,
        arguments: Vec<MethodInput>,
        context: ControlContext,
    ) -> DriverResult<ControlOutcome> {
        let handle = self
            .supervisor
            .load_handle_at_generation(context.target().generation)
            .ok_or(DriverError::ServiceUnavailable)?;
        context.remaining()?;
        handle
            .invoke_method(device, action, arguments, context)
            .await
    }

    async fn write_point(
        &self,
        device: Arc<dyn RuntimeDevice>,
        point: Arc<dyn RuntimePoint>,
        value: &NGValue,
        context: ControlContext,
    ) -> DriverResult<ControlOutcome> {
        let h = self
            .supervisor
            .load_handle_at_generation(context.target().generation)
            .ok_or_else(|| {
                DriverError::InvalidStateError(
                    "control association generation is no longer active".into(),
                )
            })?;
        context.remaining()?;
        h.write_point(device, point, value, context).await
    }

    fn subscribe_connection_state(&self) -> Receiver<Arc<ConnectionState>> {
        self.supervisor.subscribe_state()
    }
}
