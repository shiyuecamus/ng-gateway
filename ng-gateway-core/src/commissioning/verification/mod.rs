//! One supervised worker per passive evidence window. Losing this worker can never
//! create a new data-plane request or authorize a production control operation.

pub(crate) mod capture;
pub(crate) mod output;

use self::{
    capture::{Page, Registration},
    output::{Delivery, Routes},
};
use super::mailbox::{Receiver, Writers};
use crate::southward::state::ChannelStateStore;
use chrono::Utc;
use ng_gateway_domain::{
    domain::commissioning::{
        limits::CommissioningSettings,
        verification::{Fact, RunId, Start},
    },
    error::{engineering::EngineeringError, NGError, NGResult},
    ports::commissioning::{CommissioningStore, Window},
};
use ng_gateway_runtime::{
    admission::{task::TaskSet, ByteBudget, ByteLease},
    execution::ProcessMemory,
};
use std::{
    future,
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc, Weak,
    },
    time::{Duration, Instant},
};
use tokio::{
    runtime::Handle,
    sync::{
        oneshot::{self, Receiver as OneshotReceiver, Sender},
        Mutex, Notify,
    },
    task,
    time::sleep_until,
};
use tokio_util::sync::CancellationToken;
use tracing::{error, warn};

/// At most 128 potentially different originals survive one publication frame.
/// Workers additionally split these by actual encoded bytes before submitting.
const BATCH: usize = 128;
const FRAMES: usize = 2048;
const DELIVERIES: usize = 128;
const PAGE_BYTES: usize = 256 * 1024;

pub(crate) struct Owner {
    store: Arc<dyn CommissioningStore>,
    budget: ByteBudget,
    runtime: Handle,
    stop: CancellationToken,
    tasks: Mutex<TaskSet<()>>,
}

struct WindowState {
    until: Instant,
    gaps: AtomicU64,
    changed: Notify,
    retained: AtomicU64,
}

impl WindowState {
    fn miss(&self, count: u64) {
        let _prior = self
            .gaps
            .try_update(Ordering::Release, Ordering::Relaxed, |n| {
                Some(n.saturating_add(count))
            });
        self.changed.notify_one();
    }

    /// A notification can be consumed by a cancelled select branch. Compare the
    /// monotone counter on every entry, including when no later samples arrive.
    async fn loss_since(&self, saved: u64, earliest: Instant) -> u64 {
        while self.gaps.load(Ordering::Acquire) == saved {
            self.changed.notified().await;
        }
        if Instant::now() < earliest {
            sleep_until(earliest.into()).await;
        }
        self.gaps.load(Ordering::Acquire)
    }
}

pub(crate) struct Pending {
    pub(crate) id: RunId,
    pub(crate) registration: Registration,
    pub(crate) ready: Sender<()>,
}

/// Failure to send the acknowledgement, including drop, never promotes a pre-Ready event.
pub(crate) fn activate(ready: Option<Sender<()>>) {
    if let Some(ready) = ready {
        if ready.send(()).is_err() {
            warn!("Verification worker retired before activation completed");
        }
    }
}

impl Owner {
    pub(crate) fn new(
        store: Arc<dyn CommissioningStore>,
        runtime: Handle,
        original: &ProcessMemory,
        limits: &CommissioningSettings,
    ) -> NGResult<Self> {
        let budget = original.category(limits.verification_bytes)?;
        Ok(Self {
            store,
            runtime,
            tasks: Mutex::new(TaskSet::new(&budget, limits.max_verifications)?),
            budget,
            stop: CancellationToken::new(),
        })
    }

    /// The same installation owns both automatic and explicitly requested windows.
    pub(crate) async fn open(&self, start: Start) -> NGResult<Option<Pending>> {
        if self.stop.is_cancelled() {
            return Err(NGError::ServiceUnavailable);
        }
        let Some(window) = self.store.begin_window(start, self.budget.clone()).await? else {
            return Ok(None);
        };
        let id = window.id;
        let result = self.supervise(window).await;
        if result.is_err() {
            if let Err(cause) = self.store.seal(id, 1, true).await {
                error!(%id,%cause,"Could not close unadmitted verification window");
            }
        }
        result.map(Some)
    }

    async fn supervise(&self, window: Window) -> NGResult<Pending> {
        let mut tasks = self.tasks.lock().await;
        while let Some(joined) = tasks.try_join_next() {
            if let Err(cause) = joined {
                error!(%cause,"Unexpected verification worker termination");
            }
        }
        if self.stop.is_cancelled() || tasks.len() >= tasks.capacity() {
            return Err(EngineeringError::Capacity("concurrent verification windows").into());
        }
        let remaining = window
            .deadline_ms
            .saturating_sub(Utc::now().timestamp_millis());
        if remaining <= 0 {
            return Err(EngineeringError::Deadline.into());
        }
        let until = Instant::now() + Duration::from_millis(u64::try_from(remaining)?);
        let state = Arc::new(WindowState {
            until,
            gaps: AtomicU64::new(0),
            changed: Notify::new(),
            retained: AtomicU64::new(0),
        });
        let id = window.id;
        let overhead = self
            .budget
            .reserve(PAGE_BYTES * 4)
            .ok_or(EngineeringError::Capacity("verification serialization"))?;
        let (queue, rx) = Writers::Serialized.open(&self.budget, FRAMES)?;
        let downstream = if window.applications.is_empty() {
            None
        } else {
            match Destinations::open(&window, &state, &self.budget) {
                Ok(routes) => Some(routes),
                Err(cause) => {
                    state.miss(1);
                    warn!(run_id=%id,%cause,"Downstream observation was not admitted");
                    None
                }
            }
        };
        let routes = downstream.as_ref().map(|d| Arc::clone(&d.routes));
        let (attach, store) = oneshot::channel();
        let (ready, ack) = oneshot::channel();
        let worker = Worker {
            downstream,
            store: Arc::clone(&self.store),
            id,
            expected: window.points.len(),
            qualified: 0,
            persisted: 0,
            state: Arc::clone(&state),
            stop: self.stop.clone(),
            rx,
            _overhead: overhead,
        };
        tasks.try_spawn_on(&self.runtime, move || worker.run(store, ack))?;
        Ok(Pending {
            id,
            registration: Registration {
                window,
                state,
                attach,
                queue,
                routes,
            },
            ready,
        })
    }

    pub(crate) async fn shutdown(&self) -> NGResult<()> {
        self.stop.cancel();
        let mut tasks = self.tasks.lock().await;
        let mut failed = false;
        while let Some(outcome) = tasks.join_next().await {
            if let Err(cause) = outcome {
                error!(%cause,"Verification shutdown failed");
                failed = true;
            }
        }
        tasks.close()?;
        if failed {
            return Err(NGError::ShutdownError(
                "verification worker interrupted".into(),
            ));
        }
        Ok(())
    }
}

/// Only a window with downstream members reserves an output mailbox.
struct Destinations {
    routes: Arc<Routes>,
    outputs: Receiver<Delivery>,
}

impl Destinations {
    fn open(window: &Window, state: &Arc<WindowState>, budget: &ByteBudget) -> NGResult<Self> {
        let (queue, outputs) = Writers::Concurrent.open(budget, DELIVERIES)?;
        let routes = Routes::new(
            &window.points,
            &window.applications,
            Arc::clone(state),
            budget,
            queue,
        )?;
        Ok(Self {
            routes: Arc::new(routes),
            outputs,
        })
    }
}

struct Worker {
    store: Arc<dyn CommissioningStore>,
    id: RunId,
    expected: usize,
    qualified: usize,
    persisted: u64,
    state: Arc<WindowState>,
    stop: CancellationToken,
    rx: Receiver<Page>,
    downstream: Option<Destinations>,
    _overhead: ByteLease,
}

impl Worker {
    async fn write(&mut self, entries: &mut Vec<Fact>) -> NGResult<()> {
        if entries.is_empty() {
            return Ok(());
        }
        self.store.record(self.id, entries).await?;
        self.qualified += entries.iter().filter(|e| e.qualified).count();
        self.persisted += entries.len() as u64;
        entries.clear();
        Ok(())
    }

    /// A detached frame retains its bytes through encoding. The worker's
    /// serialization reserve owns the resulting bounded originals until commit.
    async fn persist(&mut self, frames: &mut Vec<Page>) -> NGResult<()> {
        let mut entries = Vec::with_capacity(BATCH);
        let mut bytes = 0;
        for page in frames.drain(..) {
            let frame = page.detach()?;
            for row in &frame.rows {
                let entry = row.original()?;
                let len = entry.fact.get().len() + entry.sample_key.len() + 128;
                if entries.len() >= BATCH || bytes + len > PAGE_BYTES {
                    self.write(&mut entries).await?;
                    bytes = 0;
                }
                bytes += len;
                entries.push(entry);
            }
        }
        self.write(&mut entries).await
    }

    /// Each asynchronous message retains borrowed sample originals and output frames until
    /// their evidence is persisted. Capture failures do not spend a control completion slot.
    async fn delivered(&mut self, delivery: Delivery) {
        let (rows, _credit) = match delivery.facts() {
            Ok(facts) => facts,
            Err(cause) => {
                self.state.miss(1);
                warn!(run_id=%self.id,%cause,"Could not associate encoded output with the selected sample");
                return;
            }
        };
        let mut rest = rows.as_slice();
        while !rest.is_empty() {
            let mut size = 0;
            let mut count = 0;
            for row in rest.iter().take(BATCH) {
                let len = row.fact.get().len() + row.field.len() + row.sample_key.len() + 128;
                if size + len > PAGE_BYTES && count != 0 {
                    break;
                }
                count += 1;
                size += len;
            }
            let (page, next) = rest.split_at(count);
            if let Err(cause) = self.store.record(self.id, page).await {
                self.state.miss(rest.len() as u64);
                warn!(run_id=%self.id,%cause,"Downstream proof could not be retained");
                break;
            }
            rest = next;
        }
    }

    async fn run(
        mut self,
        mut installed: OneshotReceiver<Weak<ChannelStateStore>>,
        mut ack: OneshotReceiver<()>,
    ) {
        let deadline = self.state.until;
        let store = tokio::select! {
            biased;
            store=&mut installed=>store.ok(),
            _=self.stop.cancelled()=>None,
            _=sleep_until(deadline.into())=>None,
        };
        let mut interrupted = store.is_none();
        let mut active = false;
        let mut frames = Vec::with_capacity(8);
        let mut failed = false;
        let mut downstream = self.downstream.take();
        let mut saved_gaps = 0;
        let mut checkpoint_after = Instant::now();
        while !interrupted
            && (!active
                || self.qualified < self.expected
                || downstream.as_ref().is_some_and(|d| d.routes.pending()))
        {
            tokio::select! {
                biased;
                _=self.stop.cancelled()=>{interrupted=true;}
                result = &mut ack, if !active => {
                    active = result.is_ok();
                    interrupted = !active;
                }
                _=sleep_until(deadline.into())=>break,
                gaps = self.state.loss_since(saved_gaps, checkpoint_after) => {
                    // At most one additional transaction per second under sustained
                    // loss. An idle, lossless window never wakes for a checkpoint.
                    match self.store.checkpoint_gaps(self.id, gaps).await {
                        Ok(()) => saved_gaps = gaps,
                        Err(cause) => {
                            warn!(run_id=%self.id, %cause, gaps,"Verification loss checkpoint failed");
                        }
                    }
                    checkpoint_after = Instant::now() + Duration::from_secs(1);
                }
                Some(delivery) = async {
                    match &mut downstream {
                        Some(d) => d.outputs.channel.recv().await,
                        None => future::pending().await,
                    }
                } => self.delivered(delivery).await,
                received=self.rx.channel.recv_many(&mut frames,8)=>{
                    if received==0{interrupted=true;}
                    else if let Err(cause)=self.persist(&mut frames).await{
                        error!(run_id=%self.id,%cause,"Verification storage failed");
                        interrupted=true;
                        failed=true;
                    }
                }
            }
        }
        // Disarm under the original publication lock. A queue slot reserved before
        // this fence cannot be lost between the last receive and the gap read.
        if let Some(owner) = store.and_then(|store| store.upgrade()) {
            owner.disarm(self.id);
        }
        self.rx.channel.close();
        if let Some(destinations) = &mut downstream {
            destinations.routes.close();
            destinations.outputs.channel.close();
        }
        while !failed && self.rx.channel.recv_many(&mut frames, 8).await != 0 {
            if let Err(cause) = self.persist(&mut frames).await {
                error!(run_id=%self.id,%cause,"Verification tail could not be persisted");
                interrupted = true;
                failed = true;
            }
        }
        if let Some(mut destinations) = downstream {
            // Tokio lets a sender complete a reservation made before close().
            while let Some(delivery) = destinations.outputs.channel.recv().await {
                self.delivered(delivery).await;
            }
        }
        let gaps = self.state.gaps.load(Ordering::Acquire).saturating_add(
            self.state
                .retained
                .load(Ordering::Acquire)
                .saturating_sub(self.persisted),
        );
        if let Err(cause) = self.store.seal(self.id, gaps, interrupted || !active).await {
            error!(run_id=%self.id,%cause,"Verification terminal state unconfirmed");
            return;
        }
        // The terminal fact is already durable. Make progress only between
        // bounded pages and leave the remaining work queued across shutdown.
        while !self.stop.is_cancelled() {
            match self.store.reclaim(false).await {
                Ok(true) => task::yield_now().await,
                Ok(false) => break,
                Err(cause) => {
                    warn!(run_id=%self.id,%cause,"Verification compaction deferred");
                    break;
                }
            }
        }
    }
}

#[cfg(test)]
#[path = "../../../tests/unit/commissioning_capture.rs"]
pub(crate) mod fixture;
