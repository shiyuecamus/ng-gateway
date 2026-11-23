//! Supervised northward plugin wrapper.
//!
//! This module provides `SupervisedPlugin`, an SDK-managed implementation of `Plugin`
//! built on top of the unified supervision loop.
//!
//! # Design goals
//! - Data-plane hot path reads the handle via `HandleCell` (lock-free).
//! - Connection lifecycle is governed by `SupervisorLoop`.
//! - State subscription is the single authoritative `watch<Arc<ConnectionState>>`.

use crate::{
    delivery::{DeliveryRequest, DeliveryTicket},
    error::{NorthwardError, NorthwardResult},
    northward::Plugin,
    supervision::{
        protocol::Connector,
        r#loop::{SupervisorHandle, SupervisorLoop},
        state::ConnectionState,
    },
};
use async_trait::async_trait;
use downcast_rs::{impl_downcast, DowncastSync};
use std::{sync::Arc, time::Duration};
use tokio::sync::{watch, Mutex};

/// Data-plane handle contract for supervised northward plugins.
#[async_trait]
pub trait NorthwardHandle: DowncastSync + Send + Sync + 'static {
    async fn submit_delivery(&self, request: DeliveryRequest) -> NorthwardResult<DeliveryTicket>;

    async fn ping(&self) -> NorthwardResult<Duration> {
        Err(NorthwardError::NotConnected)
    }
}

impl_downcast!(sync NorthwardHandle);

/// One owner for start, terminal stop and cancellation-safe join state.
enum PluginLifecycle {
    Idle,
    Running(SupervisorHandle),
    Stopped(Option<SupervisorHandle>),
}

#[cfg(test)]
#[path = "../../tests/unit/northward/supervised.rs"]
mod tests;

/// An SDK-supervised `Plugin` backed by `SupervisorLoop`.
pub struct SupervisedPlugin<C>
where
    C: Connector,
    C::Handle: NorthwardHandle,
{
    supervisor: Arc<SupervisorLoop<C>>,
    lifecycle: Mutex<PluginLifecycle>,
}

impl<C> SupervisedPlugin<C>
where
    C: Connector,
    C::Handle: NorthwardHandle,
{
    /// Create a supervised plugin from an already configured supervisor loop.
    #[inline]
    pub fn new(supervisor: SupervisorLoop<C>) -> Self {
        Self {
            supervisor: Arc::new(supervisor),
            lifecycle: Mutex::new(PluginLifecycle::Idle),
        }
    }

    #[inline]
    fn load_handle(&self) -> NorthwardResult<Arc<C::Handle>> {
        self.supervisor
            .load_handle()
            .ok_or(NorthwardError::NotConnected)
    }
}

#[async_trait]
impl<C> Plugin for SupervisedPlugin<C>
where
    C: Connector,
    C::Handle: NorthwardHandle,
{
    async fn start(&self) -> NorthwardResult<()> {
        let mut lifecycle = self.lifecycle.lock().await;
        match &*lifecycle {
            PluginLifecycle::Running(_) => return Ok(()),
            PluginLifecycle::Stopped(_) => {
                return Err(NorthwardError::RuntimeError {
                    reason: "a stopped plugin instance cannot be restarted".into(),
                })
            }
            PluginLifecycle::Idle => {}
        }
        let handle = Arc::clone(&self.supervisor).start();
        *lifecycle = PluginLifecycle::Running(handle);
        Ok(())
    }

    fn subscribe_connection_state(&self) -> watch::Receiver<Arc<ConnectionState>> {
        self.supervisor.subscribe_state()
    }

    async fn submit_delivery(&self, request: DeliveryRequest) -> NorthwardResult<DeliveryTicket> {
        let h = self.load_handle()?;
        h.submit_delivery(request).await
    }

    async fn invoke_capability(
        &self,
        capability_id: &str,
        request: bytes::Bytes,
        context: crate::capability::Context,
    ) -> NorthwardResult<crate::capability::Reply> {
        self.supervisor
            .invoke_capability(capability_id, request, context)
            .await
    }

    async fn stop(&self) -> NorthwardResult<()> {
        let mut lifecycle = self.lifecycle.lock().await;
        let previous = std::mem::replace(&mut *lifecycle, PluginLifecycle::Stopped(None));
        *lifecycle = match previous {
            PluginLifecycle::Running(handle) => PluginLifecycle::Stopped(Some(handle)),
            PluginLifecycle::Stopped(handle) => PluginLifecycle::Stopped(handle),
            PluginLifecycle::Idle => PluginLifecycle::Stopped(None),
        };
        if let PluginLifecycle::Stopped(Some(h)) = &*lifecycle {
            h.stop()
                .await
                .map_err(|error| NorthwardError::ShutdownIncomplete {
                    reason: error.to_string(),
                })?;
        } else {
            self.supervisor
                .shutdown_connector()
                .await
                .map_err(|error| NorthwardError::ShutdownIncomplete {
                    reason: error.to_string(),
                })?;
        }
        Ok(())
    }
}
