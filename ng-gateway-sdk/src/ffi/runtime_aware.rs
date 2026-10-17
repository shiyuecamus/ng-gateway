//! Runtime-aware wrappers for dynamic driver/plugin libraries.
//!
//! The host loads a `cdylib` and calls `create_*_factory()` to obtain a trait
//! object. The host then drives that trait object **on the host runtime**,
//! while everything inside the `cdylib` (including its construction futures
//! and any spawned background work) MUST run on the plugin's own
//! statically-linked tokio runtime (`NG_RUNTIME`).
//!
//! These wrappers solve three orthogonal problems at the FFI seam:
//!
//! 1.  **Runtime hop for `async fn` factories** —
//!     The host calls `factory.create_*(ctx).await`. We spawn the inner
//!     future onto the plugin's `NG_RUNTIME` via `Handle::spawn(...)` and
//!     await the resulting `JoinHandle`. From the plugin author's point of
//!     view, the construction future runs in a "normal" tokio context where
//!     `tokio::spawn` / `tokio::time` / `tokio::fs` /
//!     `tokio::task::spawn_blocking` all work as expected.
//!
//! 2.  **Cancellation propagation** —
//!     The spawned `JoinHandle` is wrapped in
//!     [`tokio_util::task::AbortOnDropHandle`]. If the host-side caller
//!     drops the construction future (API timeout, request abort, parent
//!     supervision cancellation), the wrapper's `await` is dropped, the
//!     `AbortOnDropHandle` is dropped, and the inner construction task is
//!     aborted at its next `.await` point. RAII guards inside the connector
//!     reclaim partial state.
//!
//! 3.  **Data-plane isolation** —
//!     Once construction succeeds, the wrapper installs a runtime-bound
//!     actor (`RuntimeAwareDriver` / `RuntimeAwarePlugin`) that owns a
//!     bounded mailbox. All `Driver` / `Plugin` calls from the host are
//!     forwarded across the mailbox into the plugin runtime, so the
//!     protocol operations run on the plugin runtime. Host-polled admission and
//!     capability futures explicitly enter that runtime on every poll via TokioContext.

use crate::{
    collection::{CollectionContext, CollectionOutcome},
    control::{ControlBindingRequest, ControlContext, ControlOutcome},
    control_binding::{ControlBinding, PhysicalAuthorityId},
    delivery::{DeliveryRequest, DeliveryTicket},
    error::{DriverError, DriverResult, NorthwardError, NorthwardResult},
    northward::{NorthwardInitContext, Plugin, PluginConfig, PluginFactory},
    southward::{
        model::SouthwardInitContext, CollectItem, Driver, DriverFactory, RuntimeAction,
        RuntimeChannel, RuntimeDevice, RuntimeParameter, RuntimePoint,
    },
    value::NGValue,
};
use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
};
use tokio::{
    runtime::Handle,
    sync::{mpsc, oneshot, Semaphore},
    task::{JoinHandle, JoinSet},
};
use tokio_util::{context::TokioContext, sync::CancellationToken, task::AbortOnDropHandle};
use tracing::{debug, info_span, warn, Instrument};

#[cfg(test)]
#[path = "runtime_aware_tests.rs"]
mod tests;

// --------------------------------------------------------------------------
// Southward driver factory wrapper
// --------------------------------------------------------------------------

/// Host-side wrapper factory for southward drivers.
///
/// # Design goals
/// - Keep `cdylib` operations (construction + data plane) on the
///   `cdylib`'s own Tokio runtime.
/// - Propagate host-side cancellation into in-flight construction work.
/// - Provide a stable, non-panicking failure mode when the runtime is
///   unavailable.
pub struct RuntimeAwareDriverFactory {
    /// The inner, plugin-defined factory. Held as `Arc` so we can clone it
    /// into the construction task spawned on the plugin runtime without
    /// transferring ownership.
    inner: Arc<dyn DriverFactory>,
    /// Mailbox capacity for the runtime-bound driver actor.
    mailbox_capacity: usize,
    /// Handle to the plugin's own `NG_RUNTIME`. `None` only when the
    /// runtime failed to build at library load time.
    rt_handle: Option<Handle>,
}

impl RuntimeAwareDriverFactory {
    /// Create a new wrapper factory.
    #[inline]
    pub fn new(
        inner: Arc<dyn DriverFactory>,
        mailbox_capacity: usize,
        rt_handle: Option<Handle>,
    ) -> Self {
        Self {
            inner,
            mailbox_capacity,
            rt_handle,
        }
    }
}

#[async_trait::async_trait]
impl DriverFactory for RuntimeAwareDriverFactory {
    fn capabilities(&self) -> &'static [crate::southward::capability::Definition] {
        self.inner.capabilities()
    }
    fn preparation_bytes(&self, channel: &dyn RuntimeChannel) -> DriverResult<usize> {
        self.inner.preparation_bytes(channel)
    }
    async fn prepare_configuration(
        &self,
        context: crate::southward::preparation::Context,
    ) -> DriverResult<Option<Arc<dyn crate::southward::preparation::Resources>>> {
        let handle = self
            .rt_handle
            .clone()
            .ok_or(DriverError::ServiceUnavailable)?;
        // The host owns this future; never spawn an abort-on-drop IO owner here.
        TokioContext::new(self.inner.prepare_configuration(context), handle).await
    }
    async fn verify_configuration(
        &self,
        resources: Arc<dyn crate::southward::preparation::Resources>,
        context: crate::southward::preparation::Context,
    ) -> DriverResult<()> {
        let handle = self
            .rt_handle
            .clone()
            .ok_or(DriverError::ServiceUnavailable)?;
        TokioContext::new(self.inner.verify_configuration(resources, context), handle).await
    }
    async fn create_driver(&self, ctx: SouthwardInitContext) -> DriverResult<Box<dyn Driver>> {
        let handle = self
            .rt_handle
            .clone()
            .ok_or_else(|| DriverError::ExecutionError("Driver runtime not available".into()))?;
        let inner = Arc::clone(&self.inner);
        let channel_id = ctx.channel_id;

        // Stable, traceable span around the cross-runtime construction.
        // Use i64 so log bridge layers can capture reliably.
        let span = info_span!("driver-create", channel_id = i64::from(channel_id));

        // CRITICAL: spawn onto driver's NG_RUNTIME so the inner future
        //  - sees the driver's tokio TLS for `tokio::spawn` etc.,
        //  - is cancellable via AbortOnDropHandle (caller drop → task abort).
        let join = handle.spawn(async move { inner.create_driver(ctx).await }.instrument(span));
        let abortable = AbortOnDropHandle::new(join);

        let inner_driver = match abortable.await {
            Ok(Ok(driver)) => driver,
            Ok(Err(e)) => return Err(e),
            Err(join_err) => {
                // `JoinError` here means the construction task was either
                // cancelled (host dropped the future / runtime shutting
                // down) or panicked. We surface a stable wire reason and
                // let the caller decide how to react.
                let reason = if join_err.is_cancelled() {
                    "driver construction cancelled".to_string()
                } else if join_err.is_panic() {
                    format!("driver construction panicked: {join_err}")
                } else {
                    format!("driver construction task failed: {join_err}")
                };
                return Err(DriverError::ExecutionError(reason));
            }
        };

        Ok(Box::new(RuntimeAwareDriver::new(
            inner_driver,
            channel_id,
            self.mailbox_capacity,
            self.rt_handle.clone(),
        )))
    }

    fn convert_runtime_channel(
        &self,
        channel: crate::southward::model::ChannelModel,
    ) -> DriverResult<Arc<dyn RuntimeChannel>> {
        self.inner.convert_runtime_channel(channel)
    }

    fn convert_runtime_device(
        &self,
        device: crate::southward::model::DeviceModel,
    ) -> DriverResult<Arc<dyn RuntimeDevice>> {
        self.inner.convert_runtime_device(device)
    }

    fn convert_runtime_point(
        &self,
        point: crate::southward::model::PointModel,
    ) -> DriverResult<Arc<dyn RuntimePoint>> {
        self.inner.convert_runtime_point(point)
    }

    fn convert_runtime_action(
        &self,
        action: crate::southward::model::ActionModel,
    ) -> DriverResult<Arc<dyn RuntimeAction>> {
        self.inner.convert_runtime_action(action)
    }
}

/// Calls that may run concurrently within the configured actor budget.
enum DriverCall {
    Collect {
        items: Arc<[CollectItem]>,
        context: CollectionContext,
        reply: oneshot::Sender<DriverResult<CollectionOutcome>>,
    },
    Execute {
        device: Arc<dyn RuntimeDevice>,
        action: Arc<dyn RuntimeAction>,
        parameters: Vec<(Arc<dyn RuntimeParameter>, NGValue)>,
        context: ControlContext,
        reply: oneshot::Sender<DriverResult<ControlOutcome>>,
    },
    Write {
        device: Arc<dyn RuntimeDevice>,
        point: Arc<dyn RuntimePoint>,
        value: NGValue,
        context: ControlContext,
        reply: oneshot::Sender<DriverResult<ControlOutcome>>,
    },
}

/// A runtime-bound southward driver wrapper.
///
/// This isolates the `cdylib` driver execution on the `cdylib` runtime and
/// keeps host calls lightweight.
struct RuntimeAwareDriver {
    worker: tokio::sync::Mutex<DriverShutdown>,
    inner: Arc<Box<dyn Driver>>,
    tx: mpsc::Sender<DriverCall>,
    cancel_token: CancellationToken,
    channel_id: i32,
    collect_sem: Arc<Semaphore>,
    rx: Mutex<Option<mpsc::Receiver<DriverCall>>>,
    rt_handle: Option<Handle>,
}

#[derive(Default)]
struct DriverShutdown {
    task: Option<JoinHandle<DriverResult<()>>>,
    result: Option<Result<(), String>>,
}

impl RuntimeAwareDriver {
    #[inline]
    fn new(
        inner: Box<dyn Driver>,
        channel_id: i32,
        mailbox_capacity: usize,
        rt_handle: Option<Handle>,
    ) -> Self {
        // Bounded actor mailbox. Backpressure is applied at the API boundary.
        let (tx, rx) = mpsc::channel(mailbox_capacity);
        Self {
            worker: tokio::sync::Mutex::new(DriverShutdown::default()),
            inner: Arc::new(inner),
            tx,
            cancel_token: CancellationToken::new(),
            channel_id,
            collect_sem: Arc::new(Semaphore::new(1)),
            rx: Mutex::new(Some(rx)),
            rt_handle,
        }
    }

    #[inline]
    fn take_rx(&self) -> DriverResult<mpsc::Receiver<DriverCall>> {
        let mut guard = self.rx.lock().map_err(|_| {
            DriverError::ExecutionError("Driver runtime mutex poisoned".to_string())
        })?;
        guard.take().ok_or(DriverError::ExecutionError(
            "Driver already started".to_string(),
        ))
    }

    /// Preserve the authenticated operation and its one absolute deadline through
    /// mailbox backpressure; neither queueing nor waiting grants a new timeout.
    async fn dispatch_control(
        &self,
        context: &ControlContext,
        call: DriverCall,
        result: oneshot::Receiver<DriverResult<ControlOutcome>>,
    ) -> DriverResult<ControlOutcome> {
        let handle = self
            .rt_handle
            .clone()
            .ok_or_else(|| DriverError::ExecutionError("Driver runtime not available".into()))?;
        // Host polling does not enter the statically linked plugin Tokio context.
        // Bind every poll, including timer construction, without spawning an extra owner.
        TokioContext::new(async {
        context.remaining()?;
        let admission = tokio::select! {
            biased;
            _ = self.cancel_token.cancelled() => return Err(DriverError::Unreachable("Driver is stopping".into())),
            _ = context.cancellation().cancelled() => return Err(DriverError::InvalidStateError("Control was cancelled before admission".into())),
            result = tokio::time::timeout_at(context.deadline().into(), self.tx.send(call)) => result,
        };
        admission
            .map_err(|_| DriverError::Timeout(std::time::Duration::ZERO))?
            .map_err(|_| DriverError::Unreachable("Driver mailbox closed".into()))?;
        // Admission has transferred ownership. The original deadline controls
        // sending, not collection of already observed completion evidence.
        result
            .await
            .map_err(|_| DriverError::ExecutionError("Driver control owner stopped".into()))?
        }, handle).await
    }
}

#[async_trait::async_trait]
impl Driver for RuntimeAwareDriver {
    async fn invoke_capability(
        &self,
        capability_id: &str,
        request: bytes::Bytes,
        context: crate::southward::capability::Context,
    ) -> DriverResult<crate::southward::capability::Reply> {
        let handle = self
            .rt_handle
            .clone()
            .ok_or(DriverError::ServiceUnavailable)?;
        TokioContext::new(
            self.inner
                .invoke_capability(capability_id, request, context),
            handle,
        )
        .await
    }

    fn resolve_control_binding(
        &self,
        authority_id: PhysicalAuthorityId,
        request: ControlBindingRequest<'_>,
    ) -> DriverResult<ControlBinding> {
        self.inner.resolve_control_binding(authority_id, request)
    }
    async fn start(&self) -> DriverResult<()> {
        let mut shutdown = self.worker.lock().await;
        if self.cancel_token.is_cancelled() {
            return Err(DriverError::Unreachable("Driver has been stopped".into()));
        }
        let handle = self.rt_handle.clone().ok_or(DriverError::ExecutionError(
            "Driver runtime not available".to_string(),
        ))?;

        let inner = Arc::clone(&self.inner);
        let cancel_token = self.cancel_token.clone();
        let collect_sem = Arc::clone(&self.collect_sem);
        let channel_id = self.channel_id;
        let max_inflight = self.tx.max_capacity();
        let mut rx = self.take_rx()?;

        let (tx_res, rx_res) = oneshot::channel();

        // Use i64 so log bridge layers can capture reliably.
        let actor_span = info_span!("driver-actor", channel_id = i64::from(channel_id));
        let worker = handle.spawn(async move {
            let start_span = info_span!("driver-start", channel_id = i64::from(channel_id));
            let inner_start = Arc::clone(&inner);
            if let Err(e) = async move { inner_start.start().await }
                .instrument(start_span)
                .await
            {
                let _ = tx_res.send(Err(e));
                return inner.stop().await;
            }
            let _ = tx_res.send(Ok(()));

            // Initialize collect concurrency after start.
            let profile = inner.collector_concurrency_profile();
            let collect_max = profile.get();
            if collect_max > 1 {
                collect_sem.add_permits(collect_max.saturating_sub(1));
            }

            debug!(
                "Driver actor loop started, collect profile: {:?}",
                profile
            );

            let mut collections = JoinSet::new();
            let mut controls = JoinSet::new();
            let mut control_cancellations = HashMap::new();
            let mut control_owner_failure = None;
            loop {
                let can_receive = collections.len() + controls.len() < max_inflight;
                tokio::select! {
                    biased;
                    _ = cancel_token.cancelled() => break,
                    result = controls.join_next(), if !controls.is_empty() => {
                        match result {
                            Some(Ok(id)) => { control_cancellations.remove(&id); },
                            Some(Err(error)) => { control_owner_failure = Some(format!("Driver control owner failed: {error}")); break; },
                            None => {},
                        }
                    }
                    result = collections.join_next(), if !collections.is_empty() => {
                        if let Some(Err(error)) = result { warn!(%error, "Driver collection task failed"); }
                    }
                    maybe_msg = rx.recv(), if can_receive => {
                        let Some(msg) = maybe_msg else { break; };
                        let inner = Arc::clone(&inner);
                        match msg {
                            DriverCall::Collect { items, context, reply } => {
                                let collect_sem = Arc::clone(&collect_sem);
                                collections.spawn(async move {
                                    let result = context.run(async {
                                        let collection_permit = collect_sem.acquire_owned().await.map_err(|_| DriverError::Unreachable("Driver collection budget closed".into()))?;
                                        if reply.is_closed() { return Err(DriverError::ServiceUnavailable); }
                                        let result = inner.collect_data(items.as_ref(), context.clone()).await;
                                        drop(collection_permit);
                                        result
                                    }).await;
                                    let _ = reply.send(result);
                                }.in_current_span());
                            }
                            DriverCall::Execute { device, action, parameters, context, reply } => {
                                if reply.is_closed() { continue; }
                                let id = context.identity().operation_id;
                                if control_cancellations.contains_key(&id) {
                                    let _ = reply.send(Err(DriverError::InvalidStateError("duplicate active control operation".into())));
                                    continue;
                                }
                                control_cancellations.insert(id, context.cancellation().clone());
                                controls.spawn(async move {
                                    let result = match context.remaining() {
                                        Ok(_) => inner.execute_action(device, action, parameters, context).await,
                                        Err(error) => Err(error),
                                    };
                                    let _ = reply.send(result);
                                    id
                                }.in_current_span());
                            }
                            DriverCall::Write { device, point, value, context, reply } => {
                                if reply.is_closed() { continue; }
                                let id = context.identity().operation_id;
                                if control_cancellations.contains_key(&id) {
                                    let _ = reply.send(Err(DriverError::InvalidStateError("duplicate active control operation".into())));
                                    continue;
                                }
                                control_cancellations.insert(id, context.cancellation().clone());
                                controls.spawn(async move {
                                    let result = match context.remaining() {
                                        Ok(_) => inner.write_point(device, point, &value, context).await,
                                        Err(error) => Err(error),
                                    };
                                    let _ = reply.send(result);
                                    id
                                }.in_current_span());
                            }
                        }
                    }
                }
            }
            rx.close();
            while let Ok(call) = rx.try_recv() {
                let error = DriverError::Unreachable("Driver stopped before queued call began".into());
                match call {
                    DriverCall::Collect { reply, .. } => { let _ = reply.send(Err(error)); },
                    DriverCall::Execute { reply, .. } | DriverCall::Write { reply, .. } => { let _ = reply.send(Err(error)); },
                }
            }
            for cancellation in control_cancellations.values() { cancellation.cancel(); }
            collections.shutdown().await;
            // Control futures own observed evidence and native cleanup. They are
            // never aborted merely because the sending budget or stop expired.
            while let Some(result) = controls.join_next().await {
                if let Err(error) = result { control_owner_failure = Some(format!("Driver control cleanup owner failed: {error}")); }
            }
            debug!("Driver actor loop stopped");
            let stopped = inner.stop().await;
            match control_owner_failure {
                Some(reason) => Err(DriverError::ShutdownIncomplete { reason }),
                None => stopped,
            }
        }
        .instrument(actor_span));
        shutdown.task = Some(worker);
        drop(shutdown);

        match rx_res.await {
            Ok(result) => result,
            Err(_) => Err(DriverError::ExecutionError(
                "Driver start task cancelled".to_string(),
            )),
        }
    }

    async fn stop(&self) -> DriverResult<()> {
        self.cancel_token.cancel();
        let mut shutdown = self.worker.lock().await;
        if shutdown.result.is_none() {
            if shutdown.task.is_none() {
                let handle = self.rt_handle.clone().ok_or_else(|| {
                    DriverError::ExecutionError("Driver runtime not available".into())
                })?;
                let inner = Arc::clone(&self.inner);
                shutdown.task = Some(handle.spawn(async move { inner.stop().await }));
            }
            let result = match shutdown.task.as_mut() {
                Some(task) => match task.await {
                    Ok(result) => result.map_err(|error| error.to_string()),
                    Err(error) => Err(format!("Driver owner did not stop safely: {error}")),
                },
                None => Err("Driver shutdown owner missing".into()),
            };
            shutdown.task = None;
            shutdown.result = Some(result);
        }
        match shutdown.result.as_ref() {
            Some(Err(reason)) => Err(DriverError::ShutdownIncomplete {
                reason: reason.clone(),
            }),
            _ => Ok(()),
        }
    }

    async fn collect_data(
        &self,
        items: &[CollectItem],
        context: CollectionContext,
    ) -> DriverResult<CollectionOutcome> {
        let (tx, rx) = oneshot::channel();
        let items: Arc<[CollectItem]> = Arc::from(items);
        let handle = self
            .rt_handle
            .clone()
            .ok_or(DriverError::ServiceUnavailable)?;
        TokioContext::new(
            context.run(async {
                self.tx
                    .send(DriverCall::Collect {
                        items,
                        context: context.clone(),
                        reply: tx,
                    })
                    .await
                    .map_err(|_| DriverError::Unreachable("Driver mailbox closed".to_string()))?;
                rx.await.map_err(|_| {
                    DriverError::ExecutionError("Driver collect cancelled".to_string())
                })?
            }),
            handle,
        )
        .await
    }

    #[inline]
    fn collection_group_key(
        &self,
        device: &dyn RuntimeDevice,
    ) -> Option<crate::southward::CollectionGroupKey> {
        self.inner.collection_group_key(device)
    }

    #[inline]
    fn collector_concurrency_profile(
        &self,
    ) -> crate::southward::concurrency::CollectorConcurrencyProfile {
        self.inner.collector_concurrency_profile()
    }

    async fn execute_action(
        &self,
        device: Arc<dyn RuntimeDevice>,
        action: Arc<dyn RuntimeAction>,
        parameters: Vec<(Arc<dyn RuntimeParameter>, NGValue)>,
        context: ControlContext,
    ) -> DriverResult<ControlOutcome> {
        let (reply, result) = oneshot::channel();
        let call = DriverCall::Execute {
            device,
            action,
            parameters,
            context: context.clone(),
            reply,
        };
        self.dispatch_control(&context, call, result).await
    }

    async fn write_point(
        &self,
        device: Arc<dyn RuntimeDevice>,
        point: Arc<dyn RuntimePoint>,
        value: &NGValue,
        context: ControlContext,
    ) -> DriverResult<ControlOutcome> {
        let (reply, result) = oneshot::channel();
        let call = DriverCall::Write {
            device,
            point,
            value: value.clone(),
            context: context.clone(),
            reply,
        };
        self.dispatch_control(&context, call, result).await
    }

    fn subscribe_connection_state(
        &self,
    ) -> tokio::sync::watch::Receiver<Arc<crate::supervision::state::ConnectionState>> {
        self.inner.subscribe_connection_state()
    }
}

// --------------------------------------------------------------------------
// Northward plugin factory wrapper
// --------------------------------------------------------------------------

/// Host-side wrapper factory for northward plugins.
///
/// See the module-level documentation for the design contract.
pub struct RuntimeAwarePluginFactory {
    /// The inner, plugin-defined factory. Held as `Arc` so we can clone it
    /// into the construction task spawned on the plugin runtime.
    inner: Arc<dyn PluginFactory>,
    channel_capacity: usize,
    rt_handle: Option<Handle>,
}

impl RuntimeAwarePluginFactory {
    #[inline]
    pub fn new(
        inner: Arc<dyn PluginFactory>,
        channel_capacity: usize,
        rt_handle: Option<Handle>,
    ) -> Self {
        Self {
            inner,
            channel_capacity,
            rt_handle,
        }
    }
}

#[async_trait::async_trait]
impl PluginFactory for RuntimeAwarePluginFactory {
    async fn create_plugin(&self, ctx: NorthwardInitContext) -> NorthwardResult<Box<dyn Plugin>> {
        let handle = self.rt_handle.clone().ok_or(NorthwardError::RuntimeError {
            reason: "Plugin runtime not available".to_string(),
        })?;
        let inner = Arc::clone(&self.inner);
        let app_id = ctx.app_id;

        // Stable, traceable span around the cross-runtime construction.
        let span = info_span!("plugin-create", app_id = i64::from(app_id));

        // CRITICAL: spawn onto plugin's NG_RUNTIME so the inner future
        //  - sees the plugin's tokio TLS for `tokio::spawn` etc.,
        //  - is cancellable via AbortOnDropHandle (caller drop → task abort).
        let join = handle.spawn(async move { inner.create_plugin(ctx).await }.instrument(span));
        let abortable = AbortOnDropHandle::new(join);

        let inner_plugin = match abortable.await {
            Ok(Ok(plugin)) => plugin,
            Ok(Err(e)) => return Err(e),
            Err(join_err) => {
                // `JoinError` here means the construction task was either
                // cancelled (host dropped the future / runtime shutting
                // down) or panicked. We surface a stable wire reason and
                // let the caller decide how to react.
                let reason = if join_err.is_cancelled() {
                    "plugin construction cancelled".to_string()
                } else if join_err.is_panic() {
                    format!("plugin construction panicked: {join_err}")
                } else {
                    format!("plugin construction task failed: {join_err}")
                };
                return Err(NorthwardError::RuntimeError { reason });
            }
        };

        let (tx, rx) = mpsc::channel(self.channel_capacity);
        Ok(Box::new(RuntimeAwarePlugin {
            inner: Arc::new(inner_plugin),
            app_id,
            tx,
            cancel_token: CancellationToken::new(),
            rx: Mutex::new(Some(rx)),
            rt_handle: self.rt_handle.clone(),
            actor_shutdown: tokio::sync::Mutex::new(PluginShutdown::default()),
        }))
    }

    fn convert_plugin_config(
        &self,
        config: serde_json::Value,
    ) -> NorthwardResult<Arc<dyn PluginConfig>> {
        self.inner.convert_plugin_config(config)
    }

    fn validate_config_transition(
        &self,
        previous: &dyn PluginConfig,
        candidate: &dyn PluginConfig,
    ) -> NorthwardResult<()> {
        self.inner.validate_config_transition(previous, candidate)
    }
}

struct PluginDelivery {
    request: DeliveryRequest,
    reply: oneshot::Sender<NorthwardResult<DeliveryTicket>>,
}

/// Cancellation-safe ownership of the native actor and its terminal stop result.
#[derive(Default)]
struct PluginShutdown {
    join: Option<JoinHandle<NorthwardResult<()>>>,
    result: Option<Result<(), String>>,
}

#[cfg(test)]
#[path = "runtime_aware_plugin_tests.rs"]
mod plugin_tests;

struct RuntimeAwarePlugin {
    inner: Arc<Box<dyn Plugin>>,
    app_id: i32,
    tx: mpsc::Sender<PluginDelivery>,
    cancel_token: CancellationToken,
    rx: Mutex<Option<mpsc::Receiver<PluginDelivery>>>,
    rt_handle: Option<Handle>,
    actor_shutdown: tokio::sync::Mutex<PluginShutdown>,
}

#[async_trait::async_trait]
impl Plugin for RuntimeAwarePlugin {
    async fn start(&self) -> NorthwardResult<()> {
        let mut shutdown = self.actor_shutdown.lock().await;
        if self.cancel_token.is_cancelled() || shutdown.result.is_some() || shutdown.join.is_some()
        {
            return Err(NorthwardError::NotConnected);
        }
        let handle = self.rt_handle.clone().ok_or(NorthwardError::RuntimeError {
            reason: "Plugin runtime not available".to_string(),
        })?;

        let inner = Arc::clone(&self.inner);
        let cancel_token = self.cancel_token.clone();
        let app_id = self.app_id;
        let mut rx = {
            let mut guard = self.rx.lock().map_err(|_| NorthwardError::RuntimeError {
                reason: "Plugin runtime mutex poisoned".to_string(),
            })?;
            guard.take().ok_or(NorthwardError::RuntimeError {
                reason: "Plugin already started".to_string(),
            })?
        };

        let (tx_res, rx_res) = oneshot::channel();

        // Use i64 so log bridge layers can capture reliably.
        let actor_span = info_span!("plugin-actor", app_id = i64::from(app_id));
        let actor_join = handle.spawn(
            async move {
                if let Err(e) = inner.start().await {
                    let _ = tx_res.send(Err(e));
                    return inner.stop().await;
                }
                let _ = tx_res.send(Ok(()));

                debug!("Plugin actor loop started");
                loop {
                    tokio::select! {
                        _ = cancel_token.cancelled() => break,
                        maybe_msg = rx.recv() => {
                            match maybe_msg {
                                Some(message) => {
                                    if message.reply.is_closed() { continue; }
                                    let deadline = message.request.deadline;
                                    let result = tokio::select! {
                                        _ = cancel_token.cancelled() => Err(NorthwardError::NotConnected),
                                        result = tokio::time::timeout_at(deadline.into(), inner.submit_delivery(message.request)) => result
                                            .unwrap_or(Err(NorthwardError::Timeout { timeout_ms: 0, operation: "delivery admission".to_string() })),
                                    };
                                    let _ = message.reply.send(result);
                                }
                                None => break,
                            }
                        }
                    }
                }
                debug!("Plugin actor loop stopped");
                inner.stop().await
            }
            .instrument(actor_span),
        );

        shutdown.join = Some(actor_join);
        drop(shutdown);
        match rx_res.await {
            Ok(result) => result,
            Err(_) => Err(NorthwardError::RuntimeError {
                reason: "Plugin start task cancelled".to_string(),
            }),
        }
    }

    async fn submit_delivery(&self, request: DeliveryRequest) -> NorthwardResult<DeliveryTicket> {
        let handle = self
            .rt_handle
            .clone()
            .ok_or_else(|| NorthwardError::RuntimeError {
                reason: "Plugin runtime not available".into(),
            })?;
        TokioContext::new(
            async {
                let deadline = request.deadline;
                let (reply, result) = oneshot::channel();
                self.tx
                    .try_send(PluginDelivery { request, reply })
                    .map_err(|error| match error {
                        mpsc::error::TrySendError::Full(_) => NorthwardError::QueueFull,
                        mpsc::error::TrySendError::Closed(_) => NorthwardError::NotConnected,
                    })?;
                tokio::time::timeout_at(deadline.into(), result)
                    .await
                    .map_err(|_| NorthwardError::Timeout {
                        timeout_ms: 0,
                        operation: "delivery admission".to_string(),
                    })?
                    .map_err(|_| NorthwardError::NotConnected)?
            },
            handle,
        )
        .await
    }

    fn subscribe_connection_state(
        &self,
    ) -> tokio::sync::watch::Receiver<Arc<crate::supervision::state::ConnectionState>> {
        self.inner.subscribe_connection_state()
    }

    async fn invoke_capability(
        &self,
        capability_id: &str,
        request: serde_json::Value,
    ) -> NorthwardResult<serde_json::Value> {
        let handle = self
            .rt_handle
            .clone()
            .ok_or_else(|| NorthwardError::RuntimeError {
                reason: "Plugin runtime not available".into(),
            })?;
        TokioContext::new(
            async { self.inner.invoke_capability(capability_id, request).await },
            handle,
        )
        .await
    }

    async fn stop(&self) -> NorthwardResult<()> {
        let handle = self
            .rt_handle
            .clone()
            .ok_or_else(|| NorthwardError::RuntimeError {
                reason: "Plugin runtime not available".into(),
            })?;
        let task_handle = handle.clone();
        TokioContext::new(
            async {
                self.cancel_token.cancel();
                let mut shutdown = self.actor_shutdown.lock().await;
                if let Some(result) = &shutdown.result {
                    return result
                        .clone()
                        .map_err(|reason| NorthwardError::ShutdownIncomplete { reason });
                }
                if shutdown.join.is_none() {
                    let inner = Arc::clone(&self.inner);
                    shutdown.join = Some(task_handle.spawn(async move { inner.stop().await }));
                }
                if let Some(join) = shutdown.join.as_mut() {
                    let completed = tokio::time::timeout(std::time::Duration::from_secs(10), join)
                        .await
                        .map_err(|_| NorthwardError::ShutdownIncomplete {
                            reason: "plugin actor shutdown still pending after 10 seconds".into(),
                        })?;
                    let result = match completed {
                        Ok(result) => result.map_err(|error| error.to_string()),
                        Err(error) => Err(format!("plugin actor shutdown failed: {error}")),
                    };
                    shutdown.join = None;
                    shutdown.result = Some(result.clone());
                    return result.map_err(|reason| NorthwardError::ShutdownIncomplete { reason });
                }
                Err(NorthwardError::ShutdownIncomplete {
                    reason: "plugin shutdown owner missing".into(),
                })
            },
            handle,
        )
        .await
    }
}
