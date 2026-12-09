use crate::config::DropPolicy;
use ng_gateway_sdk::{
    delivery::{DeliveryCompletion, DeliveryPayload},
    delivery_view::{BorrowedPointSample, DeliveryView, SampleSliceView},
};
use std::{collections::VecDeque, sync::Arc, time::Instant};
use tokio::sync::{Mutex, Notify};

/// Batch of point value updates to apply to the OPC UA address space.
///
/// Per-point source timestamps are carried inside each `PointSample.source_time`.
#[derive(Debug)]
pub struct UpdateBatch {
    pub payload: DeliveryPayload,
    pub completion: DeliveryCompletion,
    pub deadline: Instant,
}

impl UpdateBatch {
    /// Preserve the original queue order and borrow decoded samples directly from the payload owner.
    pub fn samples(&self) -> impl Iterator<Item = BorrowedPointSample<'_>> {
        let groups: [SampleSliceView<'_>; 3] = match self.payload.view() {
            DeliveryView::Telemetry(telemetry) => [
                telemetry.values,
                SampleSliceView::Slice(&[]),
                SampleSliceView::Slice(&[]),
            ],
            DeliveryView::Attributes(attributes) => [
                attributes.client_attributes,
                attributes.shared_attributes,
                attributes.server_attributes,
            ],
            _ => [
                SampleSliceView::Slice(&[]),
                SampleSliceView::Slice(&[]),
                SampleSliceView::Slice(&[]),
            ],
        };
        groups.into_iter().flat_map(|slice| slice.iter())
    }
}

#[derive(Clone)]
pub struct UpdateQueueTx {
    inner: Arc<QueueInner>,
}

pub struct UpdateQueueRx {
    inner: Arc<QueueInner>,
}

struct QueueInner {
    buf: Mutex<VecDeque<UpdateBatch>>,
    not_empty: Notify,
    not_full: Notify,
    capacity: usize,
    drop_policy: DropPolicy,
}

pub fn create_update_queue(
    capacity: usize,
    drop_policy: DropPolicy,
) -> (UpdateQueueTx, UpdateQueueRx) {
    let inner = Arc::new(QueueInner {
        buf: Mutex::new(VecDeque::with_capacity(capacity.min(1024))),
        not_empty: Notify::new(),
        not_full: Notify::new(),
        capacity,
        drop_policy,
    });
    (
        UpdateQueueTx {
            inner: Arc::clone(&inner),
        },
        UpdateQueueRx { inner },
    )
}

impl UpdateQueueTx {
    /// Fast path enqueue with backpressure policy.
    ///
    /// - `discard_oldest`: drop the oldest batch, keep the newest.
    /// - `discard_newest`: drop current batch.
    /// - `block_with_timeout`: return Err; caller may choose to await with timeout.
    pub fn try_enqueue(&self, batch: UpdateBatch) -> Result<(), ()> {
        // Best-effort non-blocking enqueue:
        // if lock is contended, signal backpressure to keep `submit_delivery()` fast.
        let Ok(mut guard) = self.inner.buf.try_lock() else {
            return Err(());
        };

        if guard.len() < self.inner.capacity {
            guard.push_back(batch);
            drop(guard);
            self.inner.not_empty.notify_one();
            return Ok(());
        }

        match self.inner.drop_policy {
            DropPolicy::DiscardNewest => Err(()),
            DropPolicy::DiscardOldest => {
                let _ = guard.pop_front();
                guard.push_back(batch);
                drop(guard);
                self.inner.not_empty.notify_one();
                Ok(())
            }
            DropPolicy::BlockWithTimeout => Err(()),
        }
    }

    pub async fn enqueue_blocking(&self, batch: UpdateBatch) -> Result<(), ()> {
        loop {
            let mut guard = self.inner.buf.lock().await;
            if guard.len() < self.inner.capacity {
                guard.push_back(batch);
                drop(guard);
                self.inner.not_empty.notify_one();
                return Ok(());
            }
            drop(guard);
            self.inner.not_full.notified().await;
        }
    }
}

impl UpdateQueueRx {
    pub async fn recv(&mut self) -> Option<UpdateBatch> {
        loop {
            let mut guard = self.inner.buf.lock().await;
            if let Some(v) = guard.pop_front() {
                drop(guard);
                self.inner.not_full.notify_one();
                return Some(v);
            }
            drop(guard);
            self.inner.not_empty.notified().await;
        }
    }
}
