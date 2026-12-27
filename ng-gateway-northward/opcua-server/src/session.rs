//! OPC UA Server supervised session implementation.
//!
//! This module contains the per-attempt session lifecycle driven by the SDK
//! supervisor.
//! - `init()`: spawns background tasks (node builder, runtime delta listener,
//!   applier) and publishes runtime metadata for the inspector capability.
//! - `run()`: waits until cancellation.
//!
//! Throughout this module we keep the `NodeId` type at every layer — no
//! `String` round-trips on the per-update / per-node hot path.

use super::{
    config::OpcuaServerPluginConfig,
    handle::OpcuaServerHandle,
    node_cache::NodeCache,
    protocol::make_node_id,
    publication::{RuntimePublication, RuntimePublicationGuard, RuntimePublisher},
    queue::{UpdateBatch, UpdateQueueRx},
    server::OpcuaServerRuntime,
};
use crate::node_cache::NodeBinding;
use async_trait::async_trait;
use mpsc::Receiver;
use ng_gateway_sdk::{
    delivery::{output::Output, DeliveryConfirmation, DeliveryError},
    error::NorthwardError,
    log::fields as log_fields,
    northward::{
        model::PointMeta,
        runtime_api::{NorthwardRuntimeApi, PointChange, ScopeChange},
    },
    supervision::protocol::{RunOutcome, Session, SessionContext},
};
use opcua_types::{
    admission::{shared::SharedDecoded, DecodeScope},
    Identifier, StatusCode,
};
use std::{collections::HashSet, sync::Arc, time::Instant};
use tokio::{
    sync::{mpsc, Mutex},
    task::{self, JoinSet},
};
use tokio_util::sync::CancellationToken;
use tracing::{info, Instrument};

/// OPC UA Server session for a single supervision attempt.
///
/// Owns a `RuntimePublicationGuard` so the runtime publication channel is
/// automatically cleared when the session ends (`run()` returns, the future is
/// cancelled, or the session is dropped during error unwind).
pub struct OpcuaServerSession {
    app_id: i32,
    handle: Arc<OpcuaServerHandle>,
    server: OpcuaServerRuntime,
    node_build_rx: Option<Receiver<i32>>,
    update_rx: Arc<Mutex<UpdateQueueRx>>,
    /// Held until the session ends, then `Drop` clears the runtime publication.
    publication_guard: Option<RuntimePublicationGuard>,
    /// Captured at construction and used during `init()` after server metadata
    /// has been finalized.
    publisher: RuntimePublisher,
    tasks: JoinSet<()>,
    cancellation: CancellationToken,
    shutdown_error: Option<String>,
}

impl OpcuaServerSession {
    pub fn new(
        app_id: i32,
        handle: Arc<OpcuaServerHandle>,
        server: OpcuaServerRuntime,
        node_build_rx: Receiver<i32>,
        update_rx: UpdateQueueRx,
        publisher: RuntimePublisher,
    ) -> Self {
        Self {
            app_id,
            handle,
            server,
            node_build_rx: Some(node_build_rx),
            update_rx: Arc::new(Mutex::new(update_rx)),
            publication_guard: None,
            publisher,
            tasks: JoinSet::new(),
            cancellation: CancellationToken::new(),
            shutdown_error: None,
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
        refresh: bool,
    ) -> Result<SharedDecoded<NodeBinding>, StatusCode> {
        if !refresh {
            if let Some(binding) = node_cache.binding(server.incarnation(), meta.point_id) {
                if &binding.meta == meta {
                    return Ok(binding);
                }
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
                server.upsert_point_node(
                    &binding.meta,
                    binding.node_id.as_ref(),
                    old.map(|binding| binding.node_id.as_ref()),
                )
            })
            .map_err(StatusCode::from)
    }

    async fn reconcile_scope(
        runtime: &dyn NorthwardRuntimeApi,
        node_cache: &NodeCache,
        server: &OpcuaServerRuntime,
        namespace_index: u16,
    ) {
        let points = match runtime.list_point_meta() {
            Ok(points) => points,
            Err(error) => {
                tracing::warn!(%error, "OPC UA could not read the current authorized scope");
                return;
            }
        };
        let authorized: HashSet<i32> = points.iter().map(|point| point.point_id).collect();
        for (index, meta) in points.iter().enumerate() {
            if let Err(error) =
                Self::materialize_point(node_cache, server, namespace_index, meta, false)
            {
                tracing::warn!(point_id = meta.point_id, %error, "OPC UA scoped point materialization failed");
            }
            if index % 128 == 127 {
                task::yield_now().await;
            }
        }
        node_cache.retain(
            server.incarnation(),
            |point_id| authorized.contains(&point_id),
            |node_id| server.remove_node(node_id),
        );
    }

    async fn run_scope_listener(
        app_id: i32,
        runtime: Arc<dyn NorthwardRuntimeApi>,
        node_cache: Arc<NodeCache>,
        shutdown: CancellationToken,
        server: OpcuaServerRuntime,
        namespace_index: u16,
    ) {
        let changes = runtime.subscribe_scope_changes();
        Self::reconcile_scope(runtime.as_ref(), &node_cache, &server, namespace_index).await;
        let mut changes = match changes {
            Ok(changes) => changes,
            Err(error) => {
                tracing::warn!(app_id, %error, "OPC UA scope subscription refused");
                return;
            }
        };
        loop {
            let changed = tokio::select! {
                _ = shutdown.cancelled() => break,
                changed = changes.next() => changed,
            };
            match changed {
                Ok(Some(ScopeChange::App(changed_app))) if changed_app != app_id => continue,
                Ok(Some(ScopeChange::App(_) | ScopeChange::All)) => {
                    Self::reconcile_scope(runtime.as_ref(), &node_cache, &server, namespace_index)
                        .await;
                }
                Ok(None) => break,
                Err(error) => {
                    tracing::warn!(app_id, %error, "OPC UA scope subscription ended with a failure");
                    break;
                }
            }
        }
    }

    async fn run_node_builder(
        runtime: Arc<dyn NorthwardRuntimeApi>,
        node_cache: Arc<NodeCache>,
        shutdown: CancellationToken,
        server: OpcuaServerRuntime,
        mut rx: Receiver<i32>,
        namespace_index: u16,
    ) {
        while let Some(point_id) = tokio::select! {
            _ = shutdown.cancelled() => None,
            v = rx.recv() => v,
        } {
            let meta = match runtime.get_point_meta(point_id) {
                Ok(Some(meta)) => meta,
                Ok(None) => continue,
                Err(error) => {
                    tracing::warn!(point_id, %error, "OPC UA point metadata lookup failed");
                    continue;
                }
            };
            if let Err(error) =
                Self::materialize_point(&node_cache, &server, namespace_index, meta.as_ref(), false)
            {
                tracing::warn!(point_id = meta.point_id, %error, "OPC UA point materialization failed");
            }
        }
    }

    async fn run_delta_listener(
        runtime: Arc<dyn NorthwardRuntimeApi>,
        node_cache: Arc<NodeCache>,
        shutdown: CancellationToken,
        server: OpcuaServerRuntime,
        namespace_index: u16,
    ) {
        let mut changes = match runtime.subscribe_point_changes() {
            Ok(changes) => changes,
            Err(error) => {
                tracing::warn!(%error, "OPC UA point subscription refused");
                return;
            }
        };
        loop {
            let change = tokio::select! {
                _ = shutdown.cancelled() => break,
                change = changes.next() => change,
            };
            match change {
                Ok(Some(PointChange::Batch {
                    added,
                    updated,
                    removed,
                    ..
                })) => {
                    for (ids, refresh) in [(added, false), (updated, true)] {
                        for &point_id in ids.as_deref().unwrap_or_default() {
                            match runtime.get_point_meta(point_id) {
                                Ok(Some(meta)) => {
                                    if let Err(error) = Self::materialize_point(
                                        &node_cache,
                                        &server,
                                        namespace_index,
                                        meta.as_ref(),
                                        refresh,
                                    ) {
                                        tracing::warn!(point_id, %error, "OPC UA point materialization failed");
                                    }
                                }
                                Ok(None) => Self::remove_point(&node_cache, &server, point_id),
                                Err(error) => {
                                    tracing::warn!(point_id, %error, "OPC UA point metadata lookup failed")
                                }
                            }
                        }
                    }
                    for &point_id in removed.as_deref().unwrap_or_default() {
                        Self::remove_point(&node_cache, &server, point_id);
                    }
                }
                Ok(Some(PointChange::Rescan)) => {
                    Self::reconcile_scope(runtime.as_ref(), &node_cache, &server, namespace_index)
                        .await;
                }
                Ok(None) => break,
                Err(error) => {
                    tracing::warn!(%error, "OPC UA point subscription ended with a failure");
                    break;
                }
            }
        }
    }

    async fn run_applier(
        runtime: Arc<dyn NorthwardRuntimeApi>,
        node_cache: Arc<NodeCache>,
        update_rx: Arc<Mutex<UpdateQueueRx>>,
        shutdown: CancellationToken,
        server: OpcuaServerRuntime,
        namespace_index: u16,
        config: Arc<OpcuaServerPluginConfig>,
    ) {
        loop {
            tokio::select! {
                _ = shutdown.cancelled() => break,
                batch = async {
                    let mut rx = update_rx.lock().await;
                    rx.recv().await
                } => {
                    let Some(batch) = batch else { break };
                    let result = if Instant::now() >= batch.deadline {
                        Err(DeliveryError::TimedOut)
                    } else {
                        apply_batch(&runtime, &node_cache, &server, namespace_index, &batch,&config.namespace_uri).await
                            .map(|()| DeliveryConfirmation::AppliedLocally)
                    };
                    batch.completion.complete(result);
                }
            }
        }
    }
}

async fn apply_batch(
    runtime: &Arc<dyn NorthwardRuntimeApi>,
    node_cache: &Arc<NodeCache>,
    server: &OpcuaServerRuntime,
    namespace_index: u16,
    batch: &UpdateBatch,
    namespace: &str,
) -> Result<(), DeliveryError> {
    for pv in batch.samples() {
        if Instant::now() >= batch.deadline {
            return Err(DeliveryError::TimedOut);
        }
        let Some(meta) = runtime
            .get_point_meta(pv.point_id)
            .map_err(|error| DeliveryError::Transient(error.to_string()))?
        else {
            OpcuaServerSession::remove_point(node_cache, server, pv.point_id);
            return Err(DeliveryError::PayloadRejected(format!(
                "point {} is outside this application's current subscription",
                pv.point_id
            )));
        };
        let apply = |binding: &NodeBinding| {
            if &binding.meta != meta.as_ref() {
                return Err(StatusCode::BadInvalidState);
            }
            let node = binding.node_id.as_ref();
            server.set_sample(node, &pv)?;
            if let Some(observer) = &batch.completion.observer {
                if let Identifier::String(name) = &node.identifier {
                    observer.retain(Output::AddressSpace {
                        point_id: pv.point_id,
                        namespace: namespace.into(),
                        node: name.as_ref().into(),
                    });
                } else {
                    observer.mark_gap();
                }
            }
            Ok(())
        };
        match node_cache.with_binding(server.incarnation(), pv.point_id, apply) {
            Some(Ok(())) => continue,
            Some(Err(error))
                if !matches!(
                    error,
                    StatusCode::BadNodeIdUnknown | StatusCode::BadInvalidState
                ) =>
            {
                return Err(DeliveryError::Transient(error.to_string()));
            }
            Some(Err(_)) | None => {}
        }
        OpcuaServerSession::materialize_point(
            node_cache,
            server,
            namespace_index,
            meta.as_ref(),
            true,
        )
        .map_err(|error| DeliveryError::Transient(error.to_string()))?;
        node_cache
            .with_binding(server.incarnation(), pv.point_id, apply)
            .ok_or_else(|| DeliveryError::Transient("OPC UA point model was retired".into()))?
            .map_err(|error| DeliveryError::Transient(error.to_string()))?;
    }
    Ok(())
}

#[async_trait]
impl Session for OpcuaServerSession {
    type Handle = OpcuaServerHandle;
    type Error = NorthwardError;

    fn handle(&self) -> &Arc<Self::Handle> {
        &self.handle
    }

    async fn init(&mut self, ctx: &SessionContext) -> Result<(), Self::Error> {
        let _enter = ctx.span.enter();
        let t0 = Instant::now();
        let namespace_index = self.server.namespace_index();

        // Publish the live runtime metadata for the inspector. The guard is
        // bound to `self`; on session drop the publication slot is cleared
        // back to `None` so late inspector calls observe "no live runtime"
        // instead of stale data from this attempt.
        let metadata = self.server.metadata().clone();
        let publication = RuntimePublication {
            incarnation: self.server.incarnation(),
            namespace_index,
            bind_addr: metadata.bind_addr,
            advertised_endpoints: metadata.advertised_endpoints,
            cert_summary: Some(metadata.cert_summary),
        };
        self.publication_guard = Some(RuntimePublicationGuard::publish(
            Arc::clone(&self.publisher),
            publication,
        ));

        let Some(node_build_rx) = self.node_build_rx.take() else {
            return Err(NorthwardError::ConfigurationError {
                message: "node builder already started".to_string(),
            });
        };

        let runtime = Arc::clone(&self.handle.runtime);
        let node_cache = Arc::clone(&self.handle.node_cache);
        let shutdown = self.cancellation.child_token();
        let server_for_scope = self.server.clone();
        let app_id = self.app_id;
        self.tasks.spawn(
            async move {
                Self::run_scope_listener(
                    app_id,
                    runtime,
                    node_cache,
                    shutdown,
                    server_for_scope,
                    namespace_index,
                )
                .await
            }
            .in_current_span(),
        );

        let runtime = Arc::clone(&self.handle.runtime);
        let node_cache = Arc::clone(&self.handle.node_cache);
        let shutdown = self.cancellation.child_token();
        let server_for_builder = self.server.clone();
        self.tasks.spawn(
            async move {
                Self::run_node_builder(
                    runtime,
                    node_cache,
                    shutdown,
                    server_for_builder,
                    node_build_rx,
                    namespace_index,
                )
                .await
            }
            .in_current_span(),
        );

        let runtime = Arc::clone(&self.handle.runtime);
        let node_cache = Arc::clone(&self.handle.node_cache);
        let shutdown = self.cancellation.child_token();
        let server_for_delta = self.server.clone();
        self.tasks.spawn(
            async move {
                Self::run_delta_listener(
                    runtime,
                    node_cache,
                    shutdown,
                    server_for_delta,
                    namespace_index,
                )
                .await
            }
            .in_current_span(),
        );

        let runtime = Arc::clone(&self.handle.runtime);
        let node_cache = Arc::clone(&self.handle.node_cache);
        let update_rx = Arc::clone(&self.update_rx);
        let shutdown = self.cancellation.child_token();
        let server_for_applier = self.server.clone();
        let config = Arc::clone(&self.handle.config);
        self.tasks.spawn(
            async move {
                Self::run_applier(
                    runtime,
                    node_cache,
                    update_rx,
                    shutdown,
                    server_for_applier,
                    namespace_index,
                    config,
                )
                .await
            }
            .in_current_span(),
        );

        info!(
            target: log_fields::TARGET_PLUGIN,
            attempt = ctx.attempt,
            namespace_index = namespace_index,
            init_ms = t0.elapsed().as_millis() as u64,
            "opcua-server init: background tasks spawned"
        );
        Ok(())
    }

    async fn run(&mut self, ctx: SessionContext) -> Result<RunOutcome, Self::Error> {
        ctx.cancel.cancelled().await;
        Ok(RunOutcome::Disconnected)
    }
    async fn shutdown(&mut self) -> Result<(), Self::Error> {
        self.publication_guard = None;
        self.cancellation.cancel();
        self.handle
            .node_cache
            .end_attempt(self.server.incarnation());
        while let Some(result) = self.tasks.join_next().await {
            if let Err(error) = result {
                self.shutdown_error = Some(format!("OPC UA application task failed: {error}"));
            }
        }
        if let Err(error) = self.server.shutdown().await {
            self.shutdown_error = Some(error.to_string());
        }
        match &self.shutdown_error {
            Some(reason) => Err(NorthwardError::ShutdownIncomplete {
                reason: reason.clone(),
            }),
            None => Ok(()),
        }
    }
}
