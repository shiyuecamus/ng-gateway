//! OPC UA Server data-plane handle implementation.
//!
//! `OpcuaServerHandle` is published by the SDK supervisor when the plugin attempt is Ready.
//! It consumes northward `NorthwardData` and enqueues updates into an internal queue so
//! the server-side applier task can update AddressSpace efficiently.

use super::{
    config::{DropPolicy, OpcuaServerPluginConfig},
    node_cache::NodeCache,
    queue::{UpdateBatch, UpdateQueueTx},
    write_dispatch::WriteDispatcher,
};
use async_trait::async_trait;
use mpsc::Sender;
use ng_gateway_sdk::{
    delivery::{DeliveryConfirmation, DeliveryRequest, DeliveryTicket},
    delivery_view::{BorrowedPointSample, DeliveryView},
    error::{NorthwardError, NorthwardResult},
    northward::{runtime_api::NorthwardRuntimeApi, supervised::NorthwardHandle},
};
use std::{
    sync::Arc,
    time::{Duration, Instant},
};
use tokio::{sync::mpsc, time};
use uuid::Uuid;

/// OPC UA Server data-plane handle.
pub struct OpcuaServerHandle {
    pub(crate) incarnation: Uuid,
    pub(crate) config: Arc<OpcuaServerPluginConfig>,
    pub(crate) runtime: Arc<dyn NorthwardRuntimeApi>,
    pub(crate) node_cache: Arc<NodeCache>,
    pub(crate) node_build_tx: Sender<i32>,
    pub(crate) update_tx: UpdateQueueTx,
    pub(crate) write_dispatch: Arc<WriteDispatcher>,
}

impl OpcuaServerHandle {
    pub fn new(
        incarnation: Uuid,
        config: Arc<OpcuaServerPluginConfig>,
        runtime: Arc<dyn NorthwardRuntimeApi>,
        node_cache: Arc<NodeCache>,
        node_build_tx: Sender<i32>,
        update_tx: UpdateQueueTx,
        write_dispatch: Arc<WriteDispatcher>,
    ) -> Self {
        Self {
            incarnation,
            config,
            runtime,
            node_cache,
            node_build_tx,
            update_tx,
            write_dispatch,
        }
    }

    pub(crate) fn schedule_point_nodes<'a>(
        &self,
        values: impl Iterator<Item = BorrowedPointSample<'a>>,
    ) {
        for pv in values {
            if self
                .node_cache
                .binding(self.incarnation, pv.point_id)
                .is_some()
            {
                continue;
            }
            // Best-effort: prefer dropping control-plane work over blocking telemetry hot path.
            let _ = self.node_build_tx.try_send(pv.point_id);
        }
    }

    pub(crate) async fn enqueue_batch(&self, batch: UpdateBatch) -> NorthwardResult<()> {
        match self.config.drop_policy {
            DropPolicy::BlockWithTimeout => {
                // Best-effort bounded wait; still keep this short to avoid blocking collection.
                let tx = self.update_tx.clone();
                time::timeout(Duration::from_millis(50), tx.enqueue_blocking(batch))
                    .await
                    .map_err(|_| NorthwardError::QueueFull)?
                    .map_err(|_| NorthwardError::NotConnected)?;
                Ok(())
            }
            _ => self
                .update_tx
                .try_enqueue(batch)
                .map_err(|_| NorthwardError::QueueFull),
        }
    }
}

#[async_trait]
impl NorthwardHandle for OpcuaServerHandle {
    async fn submit_delivery(&self, request: DeliveryRequest) -> NorthwardResult<DeliveryTicket> {
        if Instant::now() >= request.deadline {
            return Err(NorthwardError::Timeout {
                timeout_ms: 0,
                operation: "OPC UA delivery admission".into(),
            });
        }
        let (ticket, completion) =
            DeliveryTicket::pair(request.delivery_id, request.data.observer().cloned());
        match request.data.view() {
            DeliveryView::Telemetry(_) | DeliveryView::Attributes(_) => {
                let batch = UpdateBatch {
                    payload: request.data,
                    completion,
                    deadline: request.deadline,
                };
                self.schedule_point_nodes(batch.samples());
                self.enqueue_batch(batch).await?;
            }
            DeliveryView::WritePointResponse(_) => {
                self.write_dispatch.on_write_point_response(request.data)?;
                completion.complete(Ok(DeliveryConfirmation::AppliedLocally));
            }
            _ => completion.complete(Ok(DeliveryConfirmation::NotApplicable)),
        }
        Ok(ticket)
    }
}
