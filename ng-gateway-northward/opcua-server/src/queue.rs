use crate::config::DropPolicy;
use ng_gateway_runtime::{
    admission::ByteBudget,
    allocation::{Buffer, Shared},
};
use ng_gateway_sdk::delivery::{
    DeliveryCompletion, DeliveryError, DeliveryFencing, DeliveryPayload,
};
use std::{
    io::{ErrorKind as StdErrorKind, Result as StdResult},
    time::Instant,
};
use tokio::sync::{Mutex, Notify};
use tokio_util::sync::CancellationToken;

/// Batch of point value updates to apply to the OPC UA address space.
///
/// Per-point source timestamps are carried inside each `PointSample.source_time`.
#[derive(Debug)]
pub struct UpdateBatch {
    pub payload: DeliveryPayload,
    pub fencing: DeliveryFencing,
    pub completion: DeliveryCompletion,
    pub deadline: Instant,
}

#[derive(Clone)]
pub struct UpdateQueueTx {
    inner: Shared<QueueInner>,
}

pub struct UpdateQueueRx {
    inner: Shared<QueueInner>,
}

/// Only descriptors live here. Payloads retain their own original delivery leases.
struct Pending {
    slots: Buffer<Option<UpdateBatch>>,
    head: usize,
    len: usize,
    fence: Option<DeliveryFencing>,
}

impl Pending {
    fn accepts(&self, next: DeliveryFencing) -> bool {
        self.fence.is_none_or(|old| {
            old.app_instance_id == next.app_instance_id
                && old.sink_session_generation == next.sink_session_generation
                && old.route_generation <= next.route_generation
                && old.repair_generation <= next.repair_generation
        })
    }

    fn pop(&mut self) -> Option<UpdateBatch> {
        if self.len == 0 {
            return None;
        }
        let value = self.slots[self.head].take();
        self.head = (self.head + 1) % self.slots.len();
        self.len -= 1;
        value
    }

    fn push(&mut self, batch: UpdateBatch) {
        self.fence = Some(batch.fencing);
        let index = (self.head + self.len) % self.slots.len();
        self.slots[index] = Some(batch);
        self.len += 1;
    }
}

struct QueueInner {
    pending: Mutex<Pending>,
    not_empty: Notify,
    not_full: Notify,
    closed: CancellationToken,
    policy: DropPolicy,
}

/// Admit the real finite ring before the server becomes visible.
pub fn create_update_queue(
    capacity: usize,
    policy: DropPolicy,
    budget: &ByteBudget,
) -> StdResult<(UpdateQueueTx, UpdateQueueRx)> {
    if capacity == 0 {
        return Err(StdErrorKind::InvalidInput.into());
    }
    let slots = Buffer::try_new(budget, capacity, |_| None)?;
    let inner = Shared::try_new(budget, || QueueInner {
        pending: Mutex::new(Pending {
            slots,
            head: 0,
            len: 0,
            fence: None,
        }),
        not_empty: Notify::new(),
        not_full: Notify::new(),
        closed: CancellationToken::new(),
        policy,
    })?;
    Ok((
        UpdateQueueTx {
            inner: inner.clone(),
        },
        UpdateQueueRx { inner },
    ))
}

impl UpdateQueueTx {
    /// Nonblocking before ownership transfer. Retire only an unapplied victim.
    pub fn try_enqueue(&self, batch: UpdateBatch) -> Result<(), ()> {
        let mut queue = self.inner.pending.try_lock().map_err(|_| ())?;
        if self.inner.closed.is_cancelled() || !queue.accepts(batch.fencing) {
            return Err(());
        }
        let victim = if queue.len == queue.slots.len() {
            if !matches!(self.inner.policy, DropPolicy::DiscardOldest) {
                return Err(());
            }
            queue.pop()
        } else {
            None
        };
        queue.push(batch);
        drop(queue);
        if let Some(old) = victim {
            old.completion.complete(Err(DeliveryError::Cancelled));
        }
        self.inner.not_empty.notify_one();
        Ok(())
    }

    pub async fn enqueue_blocking(&self, batch: UpdateBatch) -> Result<(), ()> {
        loop {
            let room = self.inner.not_full.notified();
            {
                let mut queue = self.inner.pending.lock().await;
                if self.inner.closed.is_cancelled() || !queue.accepts(batch.fencing) {
                    return Err(());
                }
                if queue.len < queue.slots.len() {
                    queue.push(batch);
                    self.inner.not_empty.notify_one();
                    return Ok(());
                }
            }
            tokio::select! { _=room=>{}, _=self.inner.closed.cancelled()=>return Err(()) }
        }
    }
}

impl UpdateQueueRx {
    /// A newer route or repair supersedes queued work before application.
    pub async fn recv(&self) -> Option<UpdateBatch> {
        loop {
            let ready = self.inner.not_empty.notified();
            let mut queue = self.inner.pending.lock().await;
            if self.inner.closed.is_cancelled() {
                return None;
            }
            if let Some(batch) = queue.pop() {
                let current = queue.fence == Some(batch.fencing);
                drop(queue);
                self.inner.not_full.notify_one();
                if current {
                    return Some(batch);
                }
                batch.completion.complete(Err(DeliveryError::Cancelled));
                continue;
            }
            drop(queue);
            tokio::select! { _=ready=>{}, _=self.inner.closed.cancelled()=>return None }
        }
    }

    /// An update may have yielded after an already committed prefix.
    pub(super) async fn current(&self, fencing: DeliveryFencing) -> bool {
        let state = self.inner.pending.lock().await;
        !self.inner.closed.is_cancelled() && state.fence == Some(fencing)
    }

    /// Close producer admission and resolve every retained, unapplied ticket.
    pub async fn close(&mut self) {
        self.inner.closed.cancel();
        let mut queue = self.inner.pending.lock().await;
        while let Some(batch) = queue.pop() {
            batch.completion.complete(Err(DeliveryError::Cancelled));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ng_gateway_sdk::{
        delivery::{DeliveryConfirmation, DeliveryTicket},
        northward::{model::TelemetryData, NorthwardData},
    };
    use std::{error::Error, sync::Arc, time::Duration};
    use uuid::Uuid;

    fn update(fencing: DeliveryFencing) -> (UpdateBatch, DeliveryTicket) {
        let (ticket, completion) = DeliveryTicket::pair(Uuid::new_v4(), None);
        let payload = Arc::new(NorthwardData::Telemetry(TelemetryData::new(
            1,
            "device",
            Vec::new(),
        )))
        .into();
        (
            UpdateBatch {
                fencing,
                payload,
                completion,
                deadline: Instant::now() + Duration::from_secs(2),
            },
            ticket,
        )
    }

    #[tokio::test]
    async fn route_replacement_and_shutdown_finish_only_unapplied_tickets(
    ) -> Result<(), Box<dyn Error>> {
        let memory = ByteBudget::try_new(1024 * 1024)?;
        let initial = memory.used_bytes();
        let (tx, mut rx) = create_update_queue(2, DropPolicy::DiscardOldest, &memory)?;
        let bytes = memory.used_bytes() - initial;
        let pin = memory
            .reserve(memory.limit() - memory.used_bytes() - bytes + 1)
            .ok_or("pin queue credit")?;
        assert!(create_update_queue(2, DropPolicy::DiscardOldest, &memory).is_err());
        drop(pin);
        let old = DeliveryFencing::initial(1);
        let mut current = old;
        current.route_generation = old
            .route_generation
            .checked_next()
            .ok_or("route overflow")?;
        let (previous, obsolete) = update(old);
        tx.try_enqueue(previous).map_err(|_| "old admission")?;
        let (next, live) = update(current);
        tx.try_enqueue(next).map_err(|_| "new admission")?;
        assert!(tx.try_enqueue(update(old).0).is_err());
        assert!(tx
            .try_enqueue(update(DeliveryFencing::initial(2)).0)
            .is_err());
        let selected = rx.recv().await.ok_or("queue closed")?;
        assert_eq!(selected.fencing, current);
        assert_eq!(obsolete.wait().await, Err(DeliveryError::Cancelled));
        selected
            .completion
            .complete(Ok(DeliveryConfirmation::AppliedLocally));
        assert_eq!(
            live.wait().await?.confirmation,
            DeliveryConfirmation::AppliedLocally
        );
        let (last, pending) = update(current);
        tx.try_enqueue(last).map_err(|_| "pending admission")?;
        rx.close().await;
        assert_eq!(pending.wait().await, Err(DeliveryError::Cancelled));
        assert!(tx.try_enqueue(update(current).0).is_err());
        assert!(rx.recv().await.is_none());
        drop((tx, rx));
        assert_eq!(memory.used_bytes(), initial);
        Ok(())
    }
}
