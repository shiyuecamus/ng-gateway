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
    control_binding::{ControlBinding, PhysicalAuthorityId},
    error::{DriverError, DriverResult},
    southward::{
        concurrency::CollectorConcurrencyProfile, CollectItem, CollectionGroupKey, Driver,
        RuntimeAction, RuntimeDevice, RuntimeParameter, RuntimePoint,
    },
    supervision::{
        protocol::Connector,
        r#loop::{SupervisorHandle, SupervisorLoop},
        state::ConnectionState,
    },
    value::NGValue,
};
use async_trait::async_trait;
use downcast_rs::{impl_downcast, DowncastSync};
use std::{mem, sync::Arc};
use tokio::sync::{watch, Mutex};

/// Data-plane handle contract for supervised southward drivers.
///
/// This is the **hot-path** interface that `SupervisedDriver` delegates to when connected.
/// Implementations should keep methods efficient and avoid allocations where possible.
#[async_trait]
pub trait SouthwardHandle: DowncastSync + Send + Sync + 'static {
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
    #[inline]
    fn collector_concurrency_profile(&self) -> CollectorConcurrencyProfile {
        CollectorConcurrencyProfile::serial()
    }

    async fn collect_data(
        &self,
        items: &[CollectItem],
        context: crate::collection::CollectionContext,
    ) -> DriverResult<crate::collection::CollectionOutcome>;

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
    #[inline]
    pub fn new(supervisor: SupervisorLoop<C>) -> Self {
        Self::new_with_concurrency_profile(supervisor, CollectorConcurrencyProfile::serial())
    }

    /// Create a supervised driver with an explicit default concurrency profile.
    #[inline]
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

    #[inline]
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
    async fn invoke_capability(
        &self,
        capability_id: &str,
        request: bytes::Bytes,
        context: crate::southward::capability::Context,
    ) -> DriverResult<crate::southward::capability::Reply> {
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

    #[inline]
    fn collection_group_key(&self, device: &dyn RuntimeDevice) -> Option<CollectionGroupKey> {
        self.supervisor
            .load_handle()
            .and_then(|h| h.collection_group_key(device))
    }

    #[inline]
    fn collector_concurrency_profile(&self) -> CollectorConcurrencyProfile {
        self.supervisor
            .load_handle()
            .map(|h| h.collector_concurrency_profile())
            .unwrap_or(self.concurrency_profile_default)
    }

    #[inline]
    async fn collect_data(
        &self,
        items: &[CollectItem],
        context: crate::collection::CollectionContext,
    ) -> DriverResult<crate::collection::CollectionOutcome> {
        let h = self
            .supervisor
            .load_handle_at_generation(context.identity().generation)
            .ok_or(DriverError::ServiceUnavailable)?;
        h.collect_data(items, context).await
    }

    #[inline]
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

    #[inline]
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

    #[inline]
    fn subscribe_connection_state(&self) -> watch::Receiver<Arc<ConnectionState>> {
        self.supervisor.subscribe_state()
    }
}
