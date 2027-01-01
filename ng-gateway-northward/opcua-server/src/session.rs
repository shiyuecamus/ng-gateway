//! One supervised owner serializes application scope, point definition changes and
//! address-space updates. It subscribes before the initial scan and withdraws
//! publication whenever a required listener or monitor terminates.

use super::{
    handle::OpcuaServerHandle,
    node_cache::{NodeBinding, NodeCache},
    protocol::make_node_id,
    publication::{RuntimePublication, RuntimePublicationGuard, RuntimePublisher},
    queue::{UpdateBatch, UpdateQueueRx},
    server::OpcuaServerRuntime,
};
use async_trait::async_trait;
use ng_gateway_runtime::allocation::Buffer;
use ng_gateway_sdk::{
    delivery::{
        output::{Output, Recorder},
        DeliveryConfirmation, DeliveryError,
    },
    delivery_view::{BorrowedPointSample, DeliveryView, SampleSliceView},
    error::{NorthwardError, NorthwardResult},
    log::fields as log_fields,
    northward::{
        model::PointMeta,
        runtime_api::{PointChange, PointChanges, ScopeChange, ScopeChanges},
    },
    southward::types::DataPointType,
    supervision::protocol::{RunOutcome, Session, SessionContext},
};
use opcua_types::{
    admission::{shared::SharedDecoded, DecodeScope},
    Identifier, StatusCode,
};
use std::{future, sync::Arc, time::Instant};
use tokio::task;
use tokio_util::sync::CancellationToken;
use tracing::info;

/// Cap the number of native value/metadata pairs held across one notification commit.
const APPLY_ROWS: usize = 64;

/// The supervisor can drop the application future at either await between
/// committed chunks. Dropping its ticket alone cannot flag lost observations.
struct PendingPrefix<'a>(Option<&'a Recorder>);

impl Drop for PendingPrefix<'_> {
    fn drop(&mut self) {
        if let Some(observer) = self.0 {
            observer.mark_gap();
        }
    }
}

/// State and task termination are owned by this specific listener incarnation.
pub struct OpcuaServerSession {
    app_id: i32,
    handle: Arc<OpcuaServerHandle>,
    server: OpcuaServerRuntime,
    monitor: CancellationToken,
    updates: UpdateQueueRx,
    changes: Option<(ScopeChanges, PointChanges)>,
    publication_guard: Option<RuntimePublicationGuard>,
    publisher: RuntimePublisher,
}

impl OpcuaServerSession {
    pub fn new(
        app_id: i32,
        handle: Arc<OpcuaServerHandle>,
        server: OpcuaServerRuntime,
        monitor: CancellationToken,
        updates: UpdateQueueRx,
        publisher: RuntimePublisher,
    ) -> Self {
        Self {
            app_id,
            handle,
            server,
            monitor,
            updates,
            changes: None,
            publication_guard: None,
            publisher,
        }
    }

    fn remove_point(node_cache: &NodeCache, server: &OpcuaServerRuntime, point_id: i32) {
        node_cache.remove(server.incarnation(), point_id, |node_id| {
            server.remove_node(node_id)
        });
    }

    fn materialize_point(
        node_cache: &NodeCache,
        server: &OpcuaServerRuntime,
        namespace_index: u16,
        meta: &PointMeta,
    ) -> Result<SharedDecoded<NodeBinding>, StatusCode> {
        if let Some(binding) = node_cache
            .bindings(server.incarnation())
            .and_then(|view| view.point(meta.point_id).cloned())
        {
            if &binding.meta == meta {
                return Ok(binding);
            }
        }
        let node_id = make_node_id(
            namespace_index,
            meta,
            DecodeScope::new(node_cache.allocation_budget()),
        )
        .map_err(StatusCode::from)?;
        node_cache
            .materialize(server.incarnation(), meta, node_id, |binding, old| {
                server.upsert_point_node(binding, old)
            })
            .map_err(StatusCode::from)
    }

    fn install(&self, meta: &PointMeta) -> NorthwardResult<SharedDecoded<NodeBinding>> {
        Self::materialize_point(
            &self.handle.node_cache,
            &self.server,
            self.server.namespace_index(),
            meta,
        )
        .map_err(|status| NorthwardError::RuntimeError {
            reason: format!("OPC UA point {} materialization: {status}", meta.point_id),
        })
    }

    async fn reconcile_scope(&self) -> NorthwardResult<()> {
        let points = self.handle.runtime.list_point_meta()?;
        let cache = &self.handle.node_cache;
        let mut allowed = Buffer::try_new(cache.allocation_budget(), points.len(), |i| {
            points[i].point_id
        })
        .map_err(|error| NorthwardError::MemoryAdmission { kind: error.kind() })?;
        allowed.sort_unstable();
        cache.retain(
            self.server.incarnation(),
            |point| allowed.binary_search(&point).is_ok(),
            |node| self.server.remove_node(node),
        );
        drop(allowed);
        for (index, meta) in points.iter().enumerate() {
            self.install(meta.as_ref())?;
            if index % 128 == 127 {
                task::yield_now().await;
            }
        }
        Ok(())
    }

    fn refresh(&self, id: i32) -> NorthwardResult<Option<SharedDecoded<NodeBinding>>> {
        match self.handle.runtime.get_point_meta(id)? {
            Some(point) => self.install(point.as_ref()).map(Some),
            None => {
                Self::remove_point(&self.handle.node_cache, &self.server, id);
                Ok(None)
            }
        }
    }

    async fn update_points(&self, change: PointChange) -> NorthwardResult<()> {
        match change {
            PointChange::Rescan => self.reconcile_scope().await,
            PointChange::Batch {
                added,
                updated,
                removed,
                ..
            } => {
                // Hints can lag a replacement. Use the current authorized binding,
                // including for removals, before mutating either index.
                let lists = [removed, updated, added];
                let changed = lists
                    .iter()
                    .flatten()
                    .fold(0usize, |n, keys| n.saturating_add(keys.len()));
                if changed > APPLY_ROWS {
                    return self.reconcile_scope().await;
                }
                for ids in lists.into_iter().flatten() {
                    for (index, &id) in ids.iter().enumerate() {
                        self.refresh(id)?;
                        if index % 128 == 127 {
                            task::yield_now().await;
                        }
                    }
                }
                Ok(())
            }
        }
    }

    fn authorized_binding(
        &self,
        point_id: i32,
    ) -> Result<SharedDecoded<NodeBinding>, DeliveryError> {
        self.refresh(point_id)
            .map_err(|error| DeliveryError::Transient(error.to_string()))?
            .ok_or_else(|| {
                DeliveryError::PayloadRejected(format!(
                    "point {point_id} is outside the current subscription"
                ))
            })
    }

    /// Decode each sample once, before borrowing the node index. The source
    /// may be a native frame, or a selection supplied by a different owner.
    fn collect_samples<'a>(
        &self,
        samples: &mut impl Iterator<Item = BorrowedPointSample<'a>>,
        width: usize,
    ) -> Result<Buffer<BorrowedPointSample<'a>>, DeliveryError> {
        let mut values =
            Buffer::try_with_capacity(self.handle.node_cache.allocation_budget(), width)
                .map_err(|e| DeliveryError::ReceivingCapacity { kind: e.kind() })?;
        for _ in 0..width {
            let sample = samples.next().ok_or_else(|| {
                DeliveryError::PayloadRejected("incomplete sample selection".into())
            })?;
            values
                .try_push_with(|| sample)
                .map_err(|e| DeliveryError::ReceivingCapacity { kind: e.kind() })?;
        }
        Ok(values)
    }

    /// ABI v5 lends either one row or the entire scope. Keep the exact
    /// per-point authorization instead of expanding a 64-row chunk to a scan.
    fn resolve(
        &self,
        device: i32,
        device_name: &str,
        channel: Option<&str>,
        kind: DataPointType,
        sample: &BorrowedPointSample<'_>,
        cached: Option<SharedDecoded<NodeBinding>>,
    ) -> Result<SharedDecoded<NodeBinding>, DeliveryError> {
        let binding = match cached {
            Some(current)
                if self
                    .handle
                    .runtime
                    .point_is_current(&current.meta)
                    .map_err(|error| DeliveryError::Transient(error.to_string()))? =>
            {
                current
            }
            _ => self.authorized_binding(sample.point_id)?,
        };
        if binding.meta.device_id != device
            || binding.meta.device_name.as_ref() != device_name
            || channel.is_some_and(|name| name != binding.meta.channel_name.as_ref())
            || binding.meta.point_type != kind
            || binding.meta.point_key.as_ref() != sample.point_key
            || sample
                .value_type
                .is_some_and(|kind| kind != binding.meta.logical_data_type())
        {
            return Err(DeliveryError::PayloadRejected(
                "point projection changed before local application".into(),
            ));
        }
        Ok(binding)
    }

    async fn apply_batch(
        &self,
        batch: &UpdateBatch,
    ) -> Result<DeliveryConfirmation, DeliveryError> {
        let (device, device_name, channel, kind, groups) = match batch.payload.view() {
            DeliveryView::Telemetry(data) => (
                data.device_id,
                data.device_name,
                data.source.map(|s| s.channel_name),
                DataPointType::Telemetry,
                [
                    data.values,
                    SampleSliceView::Slice(&[]),
                    SampleSliceView::Slice(&[]),
                ],
            ),
            DeliveryView::Attributes(data) => (
                data.device_id,
                data.device_name,
                data.source.map(|s| s.channel_name),
                DataPointType::Attribute,
                [
                    data.client_attributes,
                    data.shared_attributes,
                    data.server_attributes,
                ],
            ),
            _ => return Ok(DeliveryConfirmation::NotApplicable),
        };
        let budget = self.handle.node_cache.allocation_budget();
        let count = groups
            .iter()
            .try_fold(0usize, |n, group| n.checked_add(group.len()))
            .ok_or_else(|| DeliveryError::PayloadRejected("sample count overflow".into()))?;
        let mut samples = groups.into_iter().flat_map(|group| group.iter());
        for offset in (0..count).step_by(APPLY_ROWS) {
            if offset != 0 {
                let mut prefix = PendingPrefix(batch.completion.observer.as_ref());
                task::yield_now().await;
                if !self.updates.current(batch.fencing).await {
                    return Err(DeliveryError::OutcomeUnknown);
                }
                prefix.0 = None;
            }
            let result = (|| {
                if Instant::now() >= batch.deadline {
                    return Err(DeliveryError::TimedOut);
                }
                // Charge only the remaining rows of a short batch or tail.
                let width = (count - offset).min(APPLY_ROWS);
                let values = self.collect_samples(&mut samples, width)?;
                let cache = &self.handle.node_cache;
                let incarnation = self.server.incarnation();
                // Only shared owners go on this fixed synchronous stack.
                // No allocation, decoding or host call holds the cache lock.
                let mut owners = [const { None }; APPLY_ROWS];
                let selected = &mut owners[..width];
                {
                    let view = cache
                        .bindings(incarnation)
                        .ok_or(DeliveryError::Disconnected)?;
                    for (slot, sample) in selected.iter_mut().zip(values.iter()) {
                        *slot = view.point(sample.point_id).cloned();
                    }
                }
                for (slot, sample) in selected.iter_mut().zip(values.iter()) {
                    if Instant::now() >= batch.deadline {
                        return Err(DeliveryError::TimedOut);
                    }
                    *slot = Some(self.resolve(
                        device,
                        device_name,
                        channel,
                        kind,
                        sample,
                        slot.take(),
                    )?);
                }
                // A refresh may replace a node resolved earlier in this chunk.
                // An incomplete selection must fail before the first write.
                let rows = selected.iter().flatten().zip(values.iter());
                if rows.clone().count() != width {
                    return Err(DeliveryError::Disconnected);
                }
                {
                    let view = cache
                        .bindings(incarnation)
                        .ok_or(DeliveryError::Disconnected)?;
                    if rows.clone().any(|(binding, sample)| {
                        !view
                            .point(sample.point_id)
                            .is_some_and(|current| SharedDecoded::ptr_eq(current, binding))
                    }) {
                        return Err(DeliveryError::PayloadRejected(
                            "point binding changed during application".into(),
                        ));
                    }
                }
                self.server.apply_samples(
                    rows.clone().map(|(owner, sample)| (owner.as_ref(), sample)),
                    budget,
                    batch.deadline,
                )?;
                if let Some(observer) = &batch.completion.observer {
                    for (binding, sample) in rows {
                        if let Identifier::String(name) = &binding.node_id.as_ref().identifier {
                            observer.retain(Output::AddressSpace {
                                point_id: sample.point_id,
                                namespace: self.handle.config.namespace_uri.as_str().into(),
                                node: name.as_ref().into(),
                            });
                        } else {
                            observer.mark_gap();
                        }
                    }
                }
                Ok(())
            })();
            if let Err(error) = result {
                if offset != 0 || error == DeliveryError::OutcomeUnknown {
                    if let Some(observer) = &batch.completion.observer {
                        observer.mark_gap();
                    }
                    return Err(DeliveryError::OutcomeUnknown);
                }
                return Err(error);
            }
        }
        Ok(DeliveryConfirmation::AppliedLocally)
    }

    /// Consume notices already queued during initial enumeration. A closed
    /// subscription cannot make a session ready, including after a clean scan.
    async fn initialize(
        &self,
        scopes: &mut ScopeChanges,
        points: &mut PointChanges,
    ) -> NorthwardResult<()> {
        self.reconcile_scope().await?;
        loop {
            tokio::select! {
                biased;
                event=scopes.next()=>match event?.ok_or(NorthwardError::NotConnected)? {
                    ScopeChange::App(id) if id!=self.app_id=>{},
                    ScopeChange::App(_)|ScopeChange::All=>self.reconcile_scope().await?,
                },
                event=points.next()=>self.update_points(event?.ok_or(NorthwardError::NotConnected)?).await?,
                _=future::ready(())=>return Ok(()),
            }
            task::yield_now().await;
        }
    }

    async fn serve(
        &self,
        mut scopes: ScopeChanges,
        mut points: PointChanges,
    ) -> NorthwardResult<RunOutcome> {
        loop {
            tokio::select! {
                biased;
                event=scopes.next()=>match event?.ok_or(NorthwardError::NotConnected)? {
                    ScopeChange::App(id) if id!=self.app_id=>continue,
                    ScopeChange::App(_)|ScopeChange::All=>self.reconcile_scope().await?,
                },
                event=points.next()=>self.update_points(event?.ok_or(NorthwardError::NotConnected)?).await?,
                batch=self.updates.recv()=>{
                    let batch=batch.ok_or(NorthwardError::NotConnected)?;
                    let result=self.apply_batch(&batch).await;
                    batch.completion.complete(result);
                }
            }
        }
    }
}

#[async_trait]
impl Session for OpcuaServerSession {
    type Handle = OpcuaServerHandle;
    type Error = NorthwardError;

    fn handle(&self) -> &Arc<Self::Handle> {
        &self.handle
    }

    async fn init(&mut self, ctx: &SessionContext) -> NorthwardResult<()> {
        let start = Instant::now();
        self.server.wait_running().await?;
        let mut scopes = self.handle.runtime.subscribe_scope_changes()?;
        let mut points = self.handle.runtime.subscribe_point_changes()?;
        tokio::select! {
            biased;
            _=ctx.cancel.cancelled()=>return Err(NorthwardError::NotConnected),
            _=self.monitor.cancelled()=>return Err(NorthwardError::NotConnected),
            end=self.server.terminated()=>{end?;return Err(NorthwardError::NotConnected);}
            initial=self.initialize(&mut scopes,&mut points)=>initial?,
        }
        self.changes = Some((scopes, points));
        let metadata = self.server.metadata().clone();
        self.publication_guard = Some(RuntimePublicationGuard::publish(
            Arc::clone(&self.publisher),
            RuntimePublication {
                incarnation: self.server.incarnation(),
                namespace_index: self.server.namespace_index(),
                bind_addr: metadata.bind_addr,
                advertised_endpoints: metadata.advertised_endpoints,
                cert_summary: Some(metadata.cert_summary),
            },
        ));
        info!(target:log_fields::TARGET_PLUGIN,attempt=ctx.attempt,init_ms=start.elapsed().as_millis() as u64,"OPC UA authorized model is ready");
        Ok(())
    }

    async fn run(&mut self, ctx: SessionContext) -> NorthwardResult<RunOutcome> {
        let (scopes, points) = self.changes.take().ok_or(NorthwardError::NotConnected)?;
        // The outer guard stays live throughout a long rescan or chunked
        // application. A dropped in-progress ticket reports OutcomeUnknown.
        let result = tokio::select! {
            biased;
            _=ctx.cancel.cancelled()=>Ok(RunOutcome::Disconnected),
            _=self.monitor.cancelled()=>Err(NorthwardError::RuntimeError{reason:"OPC UA certificate monitor exited".into()}),
            end=self.server.terminated()=>end.and(Err(NorthwardError::RuntimeError{reason:"OPC UA listener exited".into()})),
            result=self.serve(scopes,points)=>result,
        };
        self.publication_guard = None;
        self.updates.close().await;
        result
    }

    async fn shutdown(&mut self) -> NorthwardResult<()> {
        self.publication_guard = None;
        self.changes = None;
        self.updates.close().await;
        self.handle
            .node_cache
            .end_attempt(self.server.incarnation());
        self.server.shutdown().await
    }
}
