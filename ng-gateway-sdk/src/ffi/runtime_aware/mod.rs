//! Runtime-aware wrappers for dynamic driver/plugin libraries.
//!
//! The host loads a `cdylib` and calls the resource-bound initialization export to obtain a trait
//! object. The host then drives that trait object **on the host runtime**,
//! while everything inside the `cdylib` (including its construction futures
//! and any spawned background work) MUST run on the plugin's own
//! statically-linked tokio runtime (the library runtime).
//!
//! These wrappers solve three orthogonal problems at the FFI seam:
//!
//! 1.  **Runtime hop for `async fn` factories** —
//!     The host calls `factory.create_*(ctx).await`. We spawn the inner
//!     future onto the plugin library runtime through admitted future storage and the public `Handle::spawn(...)` and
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
    admission::{future::AdmittedFuture, task::TaskSet, ByteBudget},
    allocation::{Buffer, PreparedShared, Shared},
    capability::{Context as CapabilityContext, Definition, Reply},
    collection::{
        compiled::CompiledProtocolPlan, plan::CollectionPlan, CollectionContext, CollectionOutcome,
    },
    control::{ControlBindingRequest, ControlContext, ControlOutcome},
    delivery::{DeliveryRequest, DeliveryTicket},
    error::{DriverError, DriverResult, NorthwardError, NorthwardResult},
    ffi::runtime::LibraryBinding,
    ingress::IngressGeneration,
    northward::{NorthwardInitContext, Plugin, PluginConfig, PluginFactory},
    southward::{
        commissioning::{
            Context as CommissioningContext, Features, IsolatedTarget, ObservationScope,
            ReadExtension, Session,
        },
        concurrency::CollectorConcurrencyProfile,
        model::{ActionModel, ChannelModel, DeviceModel, PointModel, SouthwardInitContext},
        preparation::{Context, Resources},
        CollectItem, CollectionGroupKey, Driver, DriverFactory, RuntimeAction, RuntimeChannel,
        RuntimeDevice, RuntimeParameter, RuntimePoint,
    },
    supervision::state::ConnectionState,
};
use bytes::Bytes;
use mpsc::{error::TrySendError, Receiver, Sender as MpscSender};
use ng_gateway_models::{
    collection::{CollectionPlanCacheKey, SessionCapabilities},
    control::{
        binding::{ControlBinding, PhysicalAuthorityId},
        method::MethodInput,
    },
    identity::OperationId,
    value::NGValue,
};
use oneshot::{Receiver as OneshotReceiver, Sender};
use serde_json::Value;

use std::{
    io::{Error as IoError, ErrorKind as StdErrorKind, Result as StdResult},
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};
use tokio::{
    runtime::Handle,
    sync::{mpsc, oneshot, watch::Receiver as WatchReceiver, Mutex as SyncMutex, Semaphore},
    task::JoinHandle,
    time,
};
use tokio_util::{context::TokioContext, sync::CancellationToken, task::AbortOnDropHandle};
use tracing::{info_span, warn, Instrument};

#[cfg(test)]
#[path = "../../../tests/unit/ffi/runtime_aware.rs"]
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
    /// Concrete inner control is shared into construction tasks without moving
    /// its allocation or releasing its original domain.
    inner: Shared<dyn DriverFactory>,
    /// Mailbox capacity for the runtime-bound driver actor.
    mailbox_capacity: usize,
    /// Required handle to the successfully initialized library runtime.
    rt_handle: Handle,
    /// Original process domain retained by actual cross-runtime construction tasks.
    original: ByteBudget,
}

impl RuntimeAwareDriverFactory {
    /// Admit both concrete factory controls before invoking the implementation factory.
    /// The binding is produced by successful initialization of the actual library runtime.
    pub fn try_new<F: DriverFactory + 'static>(
        binding: LibraryBinding,
        mailbox_capacity: usize,
        make: impl FnOnce() -> F,
    ) -> StdResult<Shared<dyn DriverFactory>> {
        if mailbox_capacity == 0 || mailbox_capacity > Semaphore::MAX_PERMITS {
            return Err(StdErrorKind::InvalidInput.into());
        }
        let original = binding.budget();
        let rt_handle = binding.handle().clone();
        // The outer control exists before inner admission can invoke the implementation.
        // Result remains inside this actual allocation; projection never moves its value.
        let prepared = Shared::try_new(original, || {
            let inner = Shared::try_new(original, make)?.map(|value| value as &dyn DriverFactory);
            Ok::<Self, IoError>(Self {
                inner,
                mailbox_capacity,
                rt_handle,
                original: original.clone(),
            })
        })?;
        prepared.try_map(|result| {
            result
                .as_ref()
                .map(|factory| factory as &dyn DriverFactory)
                .map_err(|error| IoError::from(error.kind()))
        })
    }
}

#[async_trait::async_trait]
impl DriverFactory for RuntimeAwareDriverFactory {
    fn commissioning_features(&self) -> Features {
        self.inner.commissioning_features()
    }

    fn prepare_isolated(
        &self,
        target: IsolatedTarget,
        context: &CommissioningContext,
    ) -> DriverResult<Arc<dyn Session>> {
        // The commissioning operation already runs on this factory's library runtime.
        self.inner.prepare_isolated(target, context)
    }

    fn capabilities(&self) -> &'static [Definition] {
        self.inner.capabilities()
    }
    fn preparation_bytes(&self, channel: &dyn RuntimeChannel) -> DriverResult<usize> {
        self.inner.preparation_bytes(channel)
    }
    async fn prepare_configuration(
        &self,
        context: Context,
    ) -> DriverResult<Option<Arc<dyn Resources>>> {
        let handle = self.rt_handle.clone();
        // The host owns this future; never spawn an abort-on-drop IO owner here.
        TokioContext::new(self.inner.prepare_configuration(context), handle).await
    }
    async fn verify_configuration(
        &self,
        resources: Arc<dyn Resources>,
        context: Context,
    ) -> DriverResult<()> {
        let handle = self.rt_handle.clone();
        TokioContext::new(self.inner.verify_configuration(resources, context), handle).await
    }
    async fn create_driver(&self, ctx: SouthwardInitContext) -> DriverResult<Shared<dyn Driver>> {
        if !ByteBudget::is_same_domain(&ctx.allocation_budget, &self.original) {
            return Err(DriverError::InvalidStateError(
                "driver construction used a foreign allocation domain".into(),
            ));
        }
        let output =
            PreparedShared::<RuntimeAwareDriver>::try_new(&self.original).map_err(|error| {
                DriverError::ExecutionError(format!(
                    "driver actor output admission refused: {error}"
                ))
            })?;
        let handle = self.rt_handle.clone();
        let inner = self.inner.clone();
        let channel_id = ctx.channel_id;

        // Stable, traceable span around the cross-runtime construction.
        // Use i64 so log bridge layers can capture reliably.
        let span = info_span!("driver-create", channel_id = i64::from(channel_id));

        // CRITICAL: spawn onto driver's already-bound library runtime so the inner future
        //  - sees the driver's tokio TLS for `tokio::spawn` etc.,
        //  - is cancellable via AbortOnDropHandle (caller drop → task abort).
        let join = AdmittedFuture::new(&self.original, || {
            async move { inner.create_driver(ctx).await }.instrument(span)
        })
        .ok_or_else(|| IoError::from(StdErrorKind::OutOfMemory))
        .map(|future| handle.spawn(future))
        .map_err(|error| DriverError::ExecutionError(error.to_string()))?;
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

        Ok(output
            .initialize(RuntimeAwareDriver::new(
                inner_driver,
                channel_id,
                self.mailbox_capacity,
                self.rt_handle.clone(),
                self.original.clone(),
            ))
            .map_err(|error| {
                DriverError::ExecutionError(format!("driver output initialization failed: {error}"))
            })?
            .map(|driver| driver as &dyn Driver))
    }

    fn convert_runtime_channel(
        &self,
        channel: ChannelModel,
    ) -> DriverResult<Arc<dyn RuntimeChannel>> {
        self.inner.convert_runtime_channel(channel)
    }

    fn convert_runtime_device(&self, device: DeviceModel) -> DriverResult<Arc<dyn RuntimeDevice>> {
        self.inner.convert_runtime_device(device)
    }

    fn convert_runtime_point(&self, point: PointModel) -> DriverResult<Arc<dyn RuntimePoint>> {
        self.inner.convert_runtime_point(point)
    }

    fn convert_runtime_action(&self, action: ActionModel) -> DriverResult<Arc<dyn RuntimeAction>> {
        self.inner.convert_runtime_action(action)
    }
}

/// Both command kinds share a single bounded authority and cancellation registry.
enum ActionArguments {
    Writes(Vec<(Arc<dyn RuntimeParameter>, NGValue)>),
    Method(Vec<MethodInput>),
}

/// Calls that may run concurrently within the configured actor budget.
enum DriverCall {
    Collect {
        plan: Arc<dyn CompiledProtocolPlan>,
        context: CollectionContext,
        reply: Sender<DriverResult<CollectionOutcome>>,
    },
    Execute {
        device: Arc<dyn RuntimeDevice>,
        action: Arc<dyn RuntimeAction>,
        parameters: ActionArguments,
        context: ControlContext,
        reply: Sender<DriverResult<ControlOutcome>>,
    },
    Write {
        device: Arc<dyn RuntimeDevice>,
        point: Arc<dyn RuntimePoint>,
        value: NGValue,
        context: ControlContext,
        reply: Sender<DriverResult<ControlOutcome>>,
    },
}

/// A runtime-bound southward driver wrapper.
///
/// This isolates the `cdylib` driver execution on the `cdylib` runtime and
/// keeps host calls lightweight.
struct RuntimeAwareDriver {
    worker: SyncMutex<DriverShutdown>,
    inner: Shared<dyn Driver>,
    tx: MpscSender<DriverCall>,
    cancel_token: CancellationToken,
    channel_id: i32,
    collect_sem: Arc<Semaphore>,
    rx: Mutex<Option<Receiver<DriverCall>>>,
    rt_handle: Handle,
    /// The real factory's original process domain, never a request-local substitute.
    original: ByteBudget,
}

#[derive(Default)]
struct DriverShutdown {
    task: Option<JoinHandle<DriverResult<()>>>,
    result: Option<Result<(), String>>,
}

impl RuntimeAwareDriver {
    fn new(
        inner: Shared<dyn Driver>,
        channel_id: i32,
        mailbox_capacity: usize,
        rt_handle: Handle,
        original: ByteBudget,
    ) -> Self {
        // Bounded actor mailbox. Backpressure is applied at the API boundary.
        let (tx, rx) = mpsc::channel(mailbox_capacity);
        Self {
            worker: SyncMutex::new(DriverShutdown::default()),
            inner,
            tx,
            cancel_token: CancellationToken::new(),
            channel_id,
            collect_sem: Arc::new(Semaphore::new(1)),
            rx: Mutex::new(Some(rx)),
            rt_handle,
            original,
        }
    }

    fn take_rx(&self) -> DriverResult<Receiver<DriverCall>> {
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
        result: OneshotReceiver<DriverResult<ControlOutcome>>,
    ) -> DriverResult<ControlOutcome> {
        let handle = self.rt_handle.clone();
        // Host polling does not enter the statically linked plugin Tokio context.
        // Bind every poll, including timer construction, without spawning an extra owner.
        TokioContext::new(async {
        context.remaining()?;
        let admission = tokio::select! {
            biased;
            _ = self.cancel_token.cancelled() => return Err(DriverError::Unreachable("Driver is stopping".into())),
            _ = context.cancellation().cancelled() => return Err(DriverError::InvalidStateError("Control was cancelled before admission".into())),
            result = time::timeout_at(context.deadline().into(), self.tx.send(call)) => result,
        };
        admission
            .map_err(|_| DriverError::Timeout(Duration::ZERO))?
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
    fn extend_reads(
        &self,
        input: ReadExtension<'_>,
        publish: &mut dyn FnMut() -> DriverResult<()>,
    ) -> DriverResult<()> {
        self.inner.extend_reads(input, publish)
    }

    fn prepare_observation(&self, scope: ObservationScope) -> DriverResult<Arc<dyn Session>> {
        self.inner.prepare_observation(scope)
    }

    async fn invoke_capability(
        &self,
        capability_id: &str,
        request: Bytes,
        context: CapabilityContext,
    ) -> DriverResult<Reply> {
        let handle = self.rt_handle.clone();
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
        if shutdown.task.is_some() || shutdown.result.is_some() {
            return Err(DriverError::ExecutionError("Driver already started".into()));
        }
        let handle = self.rt_handle.clone();
        let work_handle = handle.clone();
        let max_inflight = self.tx.max_capacity();
        // Every real registry is prepared before the task factory can take the mailbox.
        let mut collections =
            TaskSet::<()>::new(&self.original, max_inflight).map_err(|error| {
                DriverError::ExecutionError(format!(
                    "collection registry admission refused: {error}"
                ))
            })?;
        let mut controls = TaskSet::<DriverResult<OperationId>>::new(&self.original, max_inflight)
            .map_err(|error| {
                DriverError::ExecutionError(format!("control registry admission refused: {error}"))
            })?;
        let mut control_cancellations = Buffer::try_new(&self.original, max_inflight, |_| {
            None::<(OperationId, CancellationToken)>
        })
        .map_err(|error| {
            DriverError::ExecutionError(format!("control metadata admission refused: {error}"))
        })?;
        let (tx_res, rx_res) = oneshot::channel();
        let inner = self.inner.clone();
        let cancel_token = self.cancel_token.clone();
        let collect_sem = Arc::clone(&self.collect_sem);
        let channel_id = self.channel_id;
        let actor_span = info_span!("driver-actor", channel_id = i64::from(channel_id));
        let worker = AdmittedFuture::new(&self.original, || {
            let receiver = self.take_rx();
            async move {
                let mut rx = match receiver {
                    Ok(receiver) => receiver,
                    Err(error) => { drop(tx_res.send(Err(error))); return inner.stop().await; },
                };
                let start_span = info_span!("driver-start", channel_id = i64::from(channel_id));
                let inner_start = inner.clone();
                if let Err(error) = async move { inner_start.start().await }.instrument(start_span).await {
                    drop(tx_res.send(Err(error)));
                    return inner.stop().await;
                }
                drop(tx_res.send(Ok(())));
                let collect_max = inner.collector_concurrency_profile().get();
                if collect_max > 1 { collect_sem.add_permits(collect_max.saturating_sub(1)); }
                let mut control_owner_failure = None;
                loop {
                    let can_receive = collections.len() + controls.len() < max_inflight;
                    tokio::select! {
                        biased;
                        _ = cancel_token.cancelled() => break,
                        result = controls.join_next(), if !controls.is_empty() => {
                            match result {
                                Some(Ok(Ok(id))) => {
                                    if let Some(entry) = control_cancellations.iter_mut().find(|entry| entry.as_ref().is_some_and(|(active,_)| *active == id)) { *entry = None; }
                                },
                                Some(Ok(Err(error))) => { control_owner_failure = Some(format!("Driver control owner failed: {error}")); break; },
                                Some(Err(error)) => { control_owner_failure = Some(format!("Driver control owner failed: {error}")); break; },
                                None => {},
                            }
                        }
                        result = collections.join_next(), if !collections.is_empty() => {
                            if let Some(Err(error)) = result { warn!(%error, "Driver collection task failed"); }
                        }
                        message = rx.recv(), if can_receive => {
                            let Some(message) = message else { break; };
                            let inner = inner.clone();
                            match message {
                                DriverCall::Collect {plan,context,reply} => {
                                    let collect_sem = Arc::clone(&collect_sem);
                                    let mut input = Some((plan,context,reply));
                                    let accepted = collections.try_spawn_on(&work_handle, || {
                                        let input = input.take();
                                        async move {
                                            let Some((plan,context,reply)) = input else { return; };
                                            let result = context.run(async {
                                                let permit = collect_sem.acquire_owned().await.map_err(|_| DriverError::Unreachable("Driver collection budget closed".into()))?;
                                                if reply.is_closed() { return Err(DriverError::ServiceUnavailable); }
                                                let result = inner.execute_compiled_plan(&plan, context.clone()).await;
                                                drop(permit);
                                                result
                                            }).await;
                                            drop(reply.send(result));
                                        }.in_current_span()
                                    });
                                    if let Err(error) = accepted {
                                        if let Some((_,_,reply)) = input.take() { drop(reply.send(Err(DriverError::ExecutionError(format!("collection task admission refused: {error}"))))); }
                                    }
                                },
                                DriverCall::Execute {device,action,parameters,context,reply} => {
                                    if reply.is_closed() { continue; }
                                    let id = context.identity().operation_id;
                                    if control_cancellations.iter().flatten().any(|(active,_)| *active == id) {
                                        drop(reply.send(Err(DriverError::InvalidStateError("duplicate active control operation".into()))));continue;
                                    }
                                    let Some(slot) = control_cancellations.iter().position(Option::is_none) else {
                                        drop(reply.send(Err(DriverError::ServiceUnavailable)));continue;
                                    };
                                    let cancellation = context.cancellation().clone();
                                    let mut input = Some((device,action,parameters,context,reply));
                                    let accepted = controls.try_spawn_on(&work_handle, || {
                                        let input = input.take();
                                        async move {
                                            let Some((device,action,parameters,context,reply)) = input else { return Err(DriverError::InvalidStateError("control factory input absent".into())); };
                                            let result = match context.remaining() {
                                                Ok(_)=>match parameters {
                                                    ActionArguments::Writes(values)=>inner.execute_action(device,action,values,context).await,
                                                    ActionArguments::Method(values)=>inner.invoke_method(device,action,values,context).await,
                                                },
                                                Err(error)=>Err(error),
                                            };
                                            drop(reply.send(result));Ok(id)
                                        }.in_current_span()
                                    });
                                    match accepted {
                                        Ok(()) => control_cancellations[slot] = Some((id,cancellation)),
                                        Err(error) => if let Some((_,_,_,_,reply)) = input.take() { drop(reply.send(Err(DriverError::ExecutionError(format!("control task admission refused: {error}"))))); },
                                    }
                                },
                                DriverCall::Write {device,point,value,context,reply} => {
                                    if reply.is_closed() { continue; }
                                    let id = context.identity().operation_id;
                                    if control_cancellations.iter().flatten().any(|(active,_)| *active == id) {
                                        drop(reply.send(Err(DriverError::InvalidStateError("duplicate active control operation".into()))));continue;
                                    }
                                    let Some(slot) = control_cancellations.iter().position(Option::is_none) else { drop(reply.send(Err(DriverError::ServiceUnavailable)));continue; };
                                    let cancellation = context.cancellation().clone();
                                    let mut input = Some((device,point,value,context,reply));
                                    let accepted = controls.try_spawn_on(&work_handle, || {
                                        let input = input.take();
                                        async move {
                                            let Some((device,point,value,context,reply)) = input else { return Err(DriverError::InvalidStateError("control factory input absent".into())); };
                                            let result = match context.remaining() { Ok(_) => inner.write_point(device,point,&value,context).await, Err(error) => Err(error) };
                                            drop(reply.send(result));Ok(id)
                                        }.in_current_span()
                                    });
                                    match accepted {
                                        Ok(()) => control_cancellations[slot] = Some((id,cancellation)),
                                        Err(error) => if let Some((_,_,_,_,reply)) = input.take() { drop(reply.send(Err(DriverError::ExecutionError(format!("control task admission refused: {error}"))))); },
                                    }
                                },
                            }
                        }
                    }
                }
                rx.close();
                while let Ok(call) = rx.try_recv() {
                    let error = DriverError::Unreachable("Driver stopped before queued call began".into());
                    match call { DriverCall::Collect {reply,..} => drop(reply.send(Err(error))), DriverCall::Execute {reply,..} | DriverCall::Write {reply,..} => drop(reply.send(Err(error))) };
                }
                for (_,cancellation) in control_cancellations.iter().flatten() { cancellation.cancel(); }
                collections.shutdown().await;
                // Accepted controls retain observed native evidence and are always joined.
                while let Some(result) = controls.join_next().await {
                    match result {
                        Ok(Ok(_)) => {},
                        Ok(Err(error)) => control_owner_failure = Some(format!("Driver control cleanup owner failed: {error}")),
                        Err(error) => control_owner_failure = Some(format!("Driver control cleanup owner failed: {error}")),
                    }
                }
                if let Err(error) = collections.close() { control_owner_failure = Some(format!("collection registry failed to retire: {error}")); }
                if let Err(error) = controls.close() { control_owner_failure = Some(format!("control registry failed to retire: {error}")); }
                drop(control_cancellations);
                let stopped = inner.stop().await;
                match control_owner_failure { Some(reason) => Err(DriverError::ShutdownIncomplete {reason}), None => stopped }
            }.instrument(actor_span)
        }).ok_or_else(|| IoError::from(StdErrorKind::OutOfMemory)).map(|future| handle.spawn(future)).map_err(|error| DriverError::ExecutionError(format!("driver actor admission refused: {error}")))?;
        shutdown.task = Some(worker);
        drop(shutdown);
        rx_res
            .await
            .map_err(|_| DriverError::ExecutionError("Driver start task cancelled".into()))?
    }

    async fn stop(&self) -> DriverResult<()> {
        self.cancel_token.cancel();
        let mut shutdown = self.worker.lock().await;
        if shutdown.result.is_none() {
            if shutdown.task.is_none() {
                let handle = self.rt_handle.clone();
                let inner = self.inner.clone();
                shutdown.task = Some(
                    AdmittedFuture::new(&self.original, || async move { inner.stop().await })
                        .ok_or_else(|| IoError::from(StdErrorKind::OutOfMemory))
                        .map(|future| handle.spawn(future))
                        .map_err(|error| DriverError::ShutdownIncomplete {
                            reason: format!("driver stop task admission refused: {error}"),
                        })?,
                );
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

    fn session_capabilities(
        &self,
        expected_generation: IngressGeneration,
    ) -> DriverResult<Option<SessionCapabilities>> {
        self.inner.session_capabilities(expected_generation)
    }

    fn compile_collection_plan(
        &self,
        expected_generation: IngressGeneration,
        items: &[CollectItem],
        expected: &Arc<CollectionPlan>,
        plan_key: CollectionPlanCacheKey,
        budget: &ByteBudget,
    ) -> DriverResult<Arc<dyn CompiledProtocolPlan>> {
        self.inner
            .compile_collection_plan(expected_generation, items, expected, plan_key, budget)
    }

    async fn execute_compiled_plan(
        &self,
        plan: &Arc<dyn CompiledProtocolPlan>,
        context: CollectionContext,
    ) -> DriverResult<CollectionOutcome> {
        let (tx, rx) = oneshot::channel();
        let plan = Arc::clone(plan);
        let handle = self.rt_handle.clone();
        TokioContext::new(
            context.run(async {
                self.tx
                    .send(DriverCall::Collect {
                        plan,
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

    fn collection_group_key(&self, device: &dyn RuntimeDevice) -> Option<CollectionGroupKey> {
        self.inner.collection_group_key(device)
    }

    fn collector_concurrency_profile(&self) -> CollectorConcurrencyProfile {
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
            parameters: ActionArguments::Writes(parameters),
            context: context.clone(),
            reply,
        };
        self.dispatch_control(&context, call, result).await
    }

    async fn invoke_method(
        &self,
        device: Arc<dyn RuntimeDevice>,
        action: Arc<dyn RuntimeAction>,
        arguments: Vec<MethodInput>,
        context: ControlContext,
    ) -> DriverResult<ControlOutcome> {
        let (reply, result) = oneshot::channel();
        let call = DriverCall::Execute {
            device,
            action,
            parameters: ActionArguments::Method(arguments),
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

    fn subscribe_connection_state(&self) -> WatchReceiver<Arc<ConnectionState>> {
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
    /// Concrete inner control stays in its original domain through every task alias.
    inner: Shared<dyn PluginFactory>,
    channel_capacity: usize,
    rt_handle: Handle,
    /// Original process domain retained by actual cross-runtime construction tasks.
    original: ByteBudget,
}

impl RuntimeAwarePluginFactory {
    /// Admit concrete inner/outer controls in the already-bound native runtime domain.
    pub fn try_new<F: PluginFactory + 'static>(
        binding: LibraryBinding,
        channel_capacity: usize,
        make: impl FnOnce() -> F,
    ) -> StdResult<Shared<dyn PluginFactory>> {
        if channel_capacity == 0 || channel_capacity > Semaphore::MAX_PERMITS {
            return Err(StdErrorKind::InvalidInput.into());
        }
        let original = binding.budget();
        let rt_handle = binding.handle().clone();
        // The outer control exists before inner admission can invoke the implementation.
        // Result remains inside this actual allocation; projection never moves its value.
        let prepared = Shared::try_new(original, || {
            let inner = Shared::try_new(original, make)?.map(|value| value as &dyn PluginFactory);
            Ok::<Self, IoError>(Self {
                inner,
                channel_capacity,
                rt_handle,
                original: original.clone(),
            })
        })?;
        prepared.try_map(|result| {
            result
                .as_ref()
                .map(|factory| factory as &dyn PluginFactory)
                .map_err(|error| IoError::from(error.kind()))
        })
    }
}

#[async_trait::async_trait]
impl PluginFactory for RuntimeAwarePluginFactory {
    fn capabilities(&self) -> &'static [Definition] {
        self.inner.capabilities()
    }

    async fn create_plugin(
        &self,
        ctx: NorthwardInitContext,
    ) -> NorthwardResult<Shared<dyn Plugin>> {
        if !ByteBudget::is_same_domain(&ctx.allocation_budget, &self.original) {
            return Err(NorthwardError::RuntimeError {
                reason: "plugin construction used a foreign allocation domain".into(),
            });
        }
        let output =
            PreparedShared::<RuntimeAwarePlugin>::try_new(&self.original).map_err(|error| {
                NorthwardError::RuntimeError {
                    reason: format!("plugin actor output admission refused: {error}"),
                }
            })?;
        let handle = self.rt_handle.clone();
        let inner = self.inner.clone();
        let app_id = ctx.app_id;

        // Stable, traceable span around the cross-runtime construction.
        let span = info_span!("plugin-create", app_id = i64::from(app_id));

        // CRITICAL: spawn onto plugin's already-bound library runtime so the inner future
        //  - sees the plugin's tokio TLS for `tokio::spawn` etc.,
        //  - is cancellable via AbortOnDropHandle (caller drop → task abort).
        let join = AdmittedFuture::new(&self.original, || {
            async move { inner.create_plugin(ctx).await }.instrument(span)
        })
        .ok_or_else(|| IoError::from(StdErrorKind::OutOfMemory))
        .map(|future| handle.spawn(future))
        .map_err(|error| NorthwardError::RuntimeError {
            reason: error.to_string(),
        })?;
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
        Ok(output
            .initialize(RuntimeAwarePlugin {
                inner: inner_plugin,
                app_id,
                tx,
                cancel_token: CancellationToken::new(),
                rx: Mutex::new(Some(rx)),
                rt_handle: self.rt_handle.clone(),
                original: self.original.clone(),
                actor_shutdown: SyncMutex::new(PluginShutdown::default()),
            })
            .map_err(|error| NorthwardError::RuntimeError {
                reason: format!("plugin output initialization failed: {error}"),
            })?
            .map(|plugin| plugin as &dyn Plugin))
    }

    fn convert_plugin_config(&self, config: Value) -> NorthwardResult<Arc<dyn PluginConfig>> {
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
    reply: Sender<NorthwardResult<DeliveryTicket>>,
}

impl PluginDelivery {
    fn check(request: &DeliveryRequest) -> NorthwardResult<()> {
        if request.data.admission_cancelled() {
            return Err(NorthwardError::DeliveryCancelled);
        }
        if Instant::now() >= request.deadline {
            return Err(NorthwardError::Timeout {
                timeout_ms: 0,
                operation: "delivery admission".into(),
            });
        }
        Ok(())
    }

    async fn submit(self, inner: &dyn Plugin, stop: &CancellationToken) {
        if self.reply.is_closed() {
            return;
        }
        let deadline = self.request.deadline;
        let result = if stop.is_cancelled() {
            Err(NorthwardError::NotConnected)
        } else if let Err(error) = Self::check(&self.request) {
            Err(error)
        } else {
            // Poll a ready ticket before shutdown. Once the plugin is
            // entered, a timeout or cancellation cannot prove non-delivery.
            tokio::select! {
                biased;
                result = time::timeout_at(deadline.into(),inner.submit_delivery(self.request)) =>
                    result.unwrap_or(Err(NorthwardError::DeliveryOutcomeUnknown)),
                _ = stop.cancelled()=>Err(NorthwardError::DeliveryOutcomeUnknown),
            }
        };
        drop(self.reply.send(result));
    }
}

/// Cancellation-safe ownership of the native actor and its terminal stop result.
#[derive(Default)]
struct PluginShutdown {
    join: Option<JoinHandle<NorthwardResult<()>>>,
    result: Option<Result<(), String>>,
}

#[cfg(test)]
#[path = "../../../tests/unit/ffi/runtime_aware_plugin.rs"]
mod plugin_tests;

struct RuntimeAwarePlugin {
    inner: Shared<dyn Plugin>,
    app_id: i32,
    tx: MpscSender<PluginDelivery>,
    cancel_token: CancellationToken,
    rx: Mutex<Option<Receiver<PluginDelivery>>>,
    rt_handle: Handle,
    /// Retain original execution/reply ownership through the actual actor lifetime.
    original: ByteBudget,
    actor_shutdown: SyncMutex<PluginShutdown>,
}

#[async_trait::async_trait]
impl Plugin for RuntimeAwarePlugin {
    async fn start(&self) -> NorthwardResult<()> {
        let mut shutdown = self.actor_shutdown.lock().await;
        if self.cancel_token.is_cancelled() || shutdown.result.is_some() || shutdown.join.is_some()
        {
            return Err(NorthwardError::NotConnected);
        }
        let handle = self.rt_handle.clone();
        let inner = self.inner.clone();
        let cancel_token = self.cancel_token.clone();
        let app_id = self.app_id;
        let (tx_res, rx_res) = oneshot::channel();
        let actor_span = info_span!("plugin-actor", app_id = i64::from(app_id));
        let actor_join = AdmittedFuture::new(&self.original, || {
            // Taking the receiver happens only after actual future storage is admitted.
            let receiver = self
                .rx
                .lock()
                .map_err(|_| NorthwardError::RuntimeError {
                    reason: "Plugin runtime mutex poisoned".into(),
                })
                .and_then(|mut guard| {
                    guard.take().ok_or(NorthwardError::RuntimeError {
                        reason: "Plugin already started".into(),
                    })
                });
            async move {
                let mut rx = match receiver {
                    Ok(receiver) => receiver,
                    Err(error) => {
                        drop(tx_res.send(Err(error)));
                        return inner.stop().await;
                    }
                };
                if let Err(error) = inner.start().await {
                    drop(tx_res.send(Err(error)));
                    return inner.stop().await;
                }
                drop(tx_res.send(Ok(())));
                loop {
                    tokio::select! {
                        _ = cancel_token.cancelled() => break,
                        message = rx.recv() => {
                            let Some(message) = message else { break; };
                            message.submit(&*inner,&cancel_token).await;
                        }
                    }
                }
                rx.close();
                while let Ok(message) = rx.try_recv() {
                    drop(message.reply.send(Err(NorthwardError::NotConnected)));
                }
                inner.stop().await
            }
            .instrument(actor_span)
        })
        .ok_or_else(|| IoError::from(StdErrorKind::OutOfMemory))
        .map(|future| handle.spawn(future))
        .map_err(|error| NorthwardError::RuntimeError {
            reason: format!("plugin actor task admission refused: {error}"),
        })?;
        shutdown.join = Some(actor_join);
        drop(shutdown);
        rx_res.await.map_err(|_| NorthwardError::RuntimeError {
            reason: "Plugin start task cancelled".into(),
        })?
    }

    async fn submit_delivery(&self, request: DeliveryRequest) -> NorthwardResult<DeliveryTicket> {
        let handle = self.rt_handle.clone();
        TokioContext::new(
            async {
                PluginDelivery::check(&request)?;
                let (reply, result) = oneshot::channel();
                self.tx
                    .try_send(PluginDelivery { request, reply })
                    .map_err(|error| match error {
                        TrySendError::Full(_) => NorthwardError::QueueFull,
                        TrySendError::Closed(_) => NorthwardError::NotConnected,
                    })?;
                // Only the bounded actor can distinguish expired queued work
                // from an interrupted handoff or a ready original ticket.
                result
                    .await
                    .map_err(|_| NorthwardError::DeliveryOutcomeUnknown)?
            },
            handle,
        )
        .await
    }

    fn subscribe_connection_state(&self) -> WatchReceiver<Arc<ConnectionState>> {
        self.inner.subscribe_connection_state()
    }

    async fn invoke_capability(
        &self,
        capability_id: &str,
        request: Bytes,
        context: CapabilityContext,
    ) -> NorthwardResult<Reply> {
        let handle = self.rt_handle.clone();
        TokioContext::new(
            async {
                self.inner
                    .invoke_capability(capability_id, request, context)
                    .await
            },
            handle,
        )
        .await
    }

    async fn stop(&self) -> NorthwardResult<()> {
        let handle = self.rt_handle.clone();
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
                    let inner = self.inner.clone();
                    shutdown.join = Some(
                        AdmittedFuture::new(&self.original, || async move { inner.stop().await })
                            .ok_or_else(|| IoError::from(StdErrorKind::OutOfMemory))
                            .map(|future| task_handle.spawn(future))
                            .map_err(|error| NorthwardError::ShutdownIncomplete {
                                reason: format!("plugin stop task admission refused: {error}"),
                            })?,
                    );
                }
                if let Some(join) = shutdown.join.as_mut() {
                    let completed =
                        time::timeout(Duration::from_secs(10), join)
                            .await
                            .map_err(|_| NorthwardError::ShutdownIncomplete {
                                reason: "plugin actor shutdown still pending after 10 seconds"
                                    .into(),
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
