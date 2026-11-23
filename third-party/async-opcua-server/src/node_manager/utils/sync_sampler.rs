use std::{
    alloc::Layout,
    collections::hash_map::RandomState,
    hash::BuildHasher,
    sync::Arc,
    time::{Duration, Instant},
};

use ng_gateway_runtime::{
    admission::{ByteBudget, ByteLease},
    cancellation::Cancellation,
};
use opcua_core::sync::Mutex;
use opcua_nodes::allocation::table::AdmittedTable;
use opcua_types::{
    admission::{buffer::StagedVec, shared::SharedDecoded, DecodeScope, Decoded},
    AttributeId, DataValue, EncodingResult, Error, MonitoringMode, NodeId, StatusCode,
};

use crate::{MonitoredItemHandle, SubscriptionCache};

/// A single monitored item's committed sampling parameters.
struct ItemRef {
    handle: MonitoredItemHandle,
    mode: MonitoringMode,
    sampling_interval: Duration,
}

/// The actual type-erased callback allocation retains its original layout charge.
struct Callback {
    value: Box<dyn FnMut() -> Option<Decoded<DataValue>> + Send>,
    _lease: ByteLease,
}

impl Callback {
    /// Reserve the concrete closure layout before allocating its type-erased Box.
    fn new<F: FnMut() -> Option<Decoded<DataValue>> + Send + 'static>(
        budget: &ByteBudget,
        value: F,
    ) -> EncodingResult<Self> {
        let lease = budget.reserve(Layout::new::<F>().size()).ok_or_else(|| {
            Error::new(
                StatusCode::BadEncodingLimitsExceeded,
                "Sampler callback exceeds original admission",
            )
        })?;
        Ok(Self {
            value: Box::new(value),
            _lease: lease,
        })
    }
}

/// Parameters remain independently mutable while application code executes outside registry locks.
struct Schedule {
    items: AdmittedTable<ItemRef>,
    sampling_interval: Duration,
    last_sample: Instant,
    enabled: bool,
    active: bool,
}

impl Schedule {
    /// Derive the fastest enabled committed period without allocating temporary keys.
    fn refresh(&mut self) {
        self.sampling_interval = self
            .items
            .iter()
            .filter(|item| item.mode != MonitoringMode::Disabled)
            .map(|item| item.sampling_interval)
            .min()
            .unwrap_or(Duration::MAX);
        self.enabled = self.sampling_interval != Duration::MAX;
    }

    /// Bound references by their minimum real resident bytes as well as the aggregate byte limit.
    fn register(&mut self, item: ItemRef, hashes: &RandomState) -> EncodingResult<()> {
        let hash = hashes.hash_one(item.handle);
        if let Some(old) = self.items.find_mut(hash, |old| old.handle == item.handle) {
            *old = item;
        } else {
            let limit = self.items.allocation_budget().limit() / std::mem::size_of::<ItemRef>();
            if self.items.len() >= limit {
                return Err(Error::new(
                    StatusCode::BadEncodingLimitsExceeded,
                    "Sampler item count exceeds its original domain",
                ));
            }
            self.items
                .insert_with(hash, |value| hashes.hash_one(value.handle), || Ok(item))?;
        }
        self.refresh();
        Ok(())
    }
}

/// A retained source registration; snapshots keep its real backing admitted during callbacks.
struct SamplerItem {
    node_id: Decoded<NodeId>,
    attribute: AttributeId,
    callback: Mutex<Callback>,
    schedule: Mutex<Schedule>,
}

/// The one original-domain registry and its randomized borrowed-key index.
struct Registry {
    values: AdmittedTable<SharedDecoded<SamplerItem>>,
    hashes: RandomState,
}

/// Periodic sampling bound to the original server allocation authority.
/// Application callbacks and their destructors never run under the registry lock.
pub struct SyncSampler {
    samplers: SharedDecoded<Mutex<Registry>>,
    worker: tokio::sync::Mutex<Worker>,
    token: Cancellation,
}

/// Task ownership remains resident while a shutdown waiter is cancelled or retried.
enum Worker {
    NotStarted,
    Running(tokio::task::JoinHandle<()>),
    Finished(Result<(), StatusCode>),
}

impl Drop for SyncSampler {
    fn drop(&mut self) {
        self.token.cancel();
        if let Worker::Running(task) = self.worker.get_mut() {
            task.abort();
        }
    }
}

impl SyncSampler {
    /// Admit shared registry and cancellation state before allocating either owner.
    pub fn new(budget: &ByteBudget) -> EncodingResult<Self> {
        let samplers = SharedDecoded::build(DecodeScope::new(budget), |_| {
            Ok(Mutex::new(Registry {
                values: AdmittedTable::new(budget),
                hashes: RandomState::new(),
            }))
        })?;
        let token = Cancellation::scope(None, budget.clone()).map_err(|_| {
            Error::new(
                StatusCode::BadEncodingLimitsExceeded,
                "Sampler cancellation exceeds original admission",
            )
        })?;
        Ok(Self {
            samplers,
            worker: tokio::sync::Mutex::new(Worker::NotStarted),
            token,
        })
    }

    /// Start periodic work under both this registry's and the original server's cancellation.
    pub fn run(
        &self,
        interval: Duration,
        subscriptions: Arc<SubscriptionCache>,
    ) -> EncodingResult<()> {
        if interval.is_zero() || Instant::now().checked_add(interval).is_none() {
            return Err(Error::new(
                StatusCode::BadOutOfRange,
                "Periodic sampling interval cannot be scheduled",
            ));
        }
        if !ng_gateway_runtime::admission::ByteBudget::is_same_domain(
            self.samplers.allocation_budget(),
            subscriptions.allocation_budget(),
        ) {
            return Err(Error::new(
                StatusCode::BadInvalidArgument,
                "Sampler and subscription cache belong to different allocation domains",
            ));
        }
        let mut worker = self.worker.try_lock().map_err(|_| {
            Error::new(
                StatusCode::BadInvalidState,
                "Sampler lifecycle is already being changed",
            )
        })?;
        if !matches!(*worker, Worker::NotStarted) {
            return Err(Error::new(
                StatusCode::BadInvalidState,
                "Sampler worker can only start once",
            ));
        }
        let stop = subscriptions.stop_token.clone();
        if stop.is_cancelled() || self.token.is_cancelled() {
            return Err(Error::new(
                StatusCode::BadInvalidState,
                "Periodic sampling cannot start after cancellation",
            ));
        }
        let token = self.token.clone();
        let worker_token = token.clone();
        let samplers = self.samplers.clone();
        *worker = Worker::Running(tokio::spawn(async move {
            tokio::select! {
                biased;
                _ = stop.cancelled() => {},
                _ = token.cancelled() => {},
                _ = Self::run_internal(samplers, interval, subscriptions, worker_token) => {},
            }
        }));
        Ok(())
    }

    /// Cancel and join the original worker before retiring registered application captures.
    /// Cancelling this waiter keeps the JoinHandle in its owner so a later caller can finish joining.
    pub async fn shutdown(&self) -> EncodingResult<()> {
        self.token.cancel();
        let result = {
            let mut worker = self.worker.lock().await;
            let result = match &mut *worker {
                Worker::NotStarted => Ok(()),
                Worker::Running(task) => task.await.map_err(|_| StatusCode::BadUnexpectedError),
                Worker::Finished(result) => *result,
            };
            *worker = Worker::Finished(result);
            result
        };
        let retired = {
            let mut registry = self.samplers.lock();
            std::mem::replace(
                &mut registry.values,
                AdmittedTable::new(self.samplers.allocation_budget()),
            )
        };
        drop(retired);
        result.map_err(|status| Error::new(status, "Periodic sampler worker did not exit normally"))
    }

    /// Admit the source key, closure, shared owner and both real table capacities before publication.
    /// Existing sources retain their original callback; duplicate captures retire outside locks.
    pub fn add_sampler(
        &self,
        node_id: &NodeId,
        attribute: AttributeId,
        sampler: impl FnMut() -> Option<Decoded<DataValue>> + Send + 'static,
        mode: MonitoringMode,
        handle: MonitoredItemHandle,
        sampling_interval: Duration,
    ) -> EncodingResult<()> {
        if self.token.is_cancelled() || Instant::now().checked_add(sampling_interval).is_none() {
            return Err(Error::new(
                StatusCode::BadInvalidState,
                "Sampler registration is no longer schedulable",
            ));
        }
        let budget = self.samplers.allocation_budget();
        let item = ItemRef {
            handle,
            mode,
            sampling_interval,
        };
        let existing = {
            let registry = self.samplers.lock();
            let hash = registry.hashes.hash_one((node_id, attribute));
            registry
                .values
                .find(hash, |old| {
                    old.node_id.as_ref() == node_id && old.attribute == attribute
                })
                .map(|old| old.schedule.lock().register(item, &registry.hashes))
        };
        if let Some(result) = existing {
            return result;
        }
        let item = ItemRef {
            handle,
            mode,
            sampling_interval,
        };
        let candidate = SharedDecoded::build(DecodeScope::new(budget), |_| {
            Ok(SamplerItem {
                node_id: Decoded::cloned(node_id, DecodeScope::new(budget))?,
                attribute,
                callback: Mutex::new(Callback::new(budget, sampler)?),
                schedule: Mutex::new(Schedule {
                    items: AdmittedTable::new(budget),
                    sampling_interval,
                    last_sample: Instant::now(),
                    enabled: false,
                    active: true,
                }),
            })
        })?;
        // The staged callback stays outside the lock's scope on every admission failure.
        let mut candidate = Some(candidate);
        let result = {
            let mut registry = self.samplers.lock();
            let hashes = registry.hashes.clone();
            let hash = hashes.hash_one((node_id, attribute));
            if let Some(existing) = registry.values.find(hash, |old| {
                old.node_id.as_ref() == node_id && old.attribute == attribute
            }) {
                existing.schedule.lock().register(item, &hashes)
            } else {
                let limit = budget.limit() / std::mem::size_of::<SharedDecoded<SamplerItem>>();
                (|| {
                    if registry.values.len() >= limit {
                        return Err(Error::new(
                            StatusCode::BadEncodingLimitsExceeded,
                            "Sampler source count exceeds original admission",
                        ));
                    }
                    registry.values.reserve(1, |value| {
                        hashes.hash_one((value.node_id.as_ref(), value.attribute))
                    })?;
                    let staged = candidate.as_ref().ok_or_else(|| {
                        Error::new(
                            StatusCode::BadInternalError,
                            "Sampler staging owner is absent",
                        )
                    })?;
                    staged.schedule.lock().register(item, &hashes)?;
                    registry.values.insert_with(
                        hash,
                        |value| hashes.hash_one((value.node_id.as_ref(), value.attribute)),
                        || {
                            candidate.take().ok_or_else(|| {
                                Error::new(
                                    StatusCode::BadInternalError,
                                    "Sampler staging owner is already consumed",
                                )
                            })
                        },
                    )
                })()
            }
        };
        drop(candidate);
        result
    }

    /// Change one committed period without cloning a variable node key or allocating storage.
    pub fn update_sampler(
        &self,
        node_id: &NodeId,
        attribute: AttributeId,
        handle: MonitoredItemHandle,
        sampling_interval: Duration,
    ) {
        let registry = self.samplers.lock();
        let hash = registry.hashes.hash_one((node_id, attribute));
        if let Some(source) = registry.values.find(hash, |old| {
            old.node_id.as_ref() == node_id && old.attribute == attribute
        }) {
            let mut schedule = source.schedule.lock();
            let item_hash = registry.hashes.hash_one(handle);
            if let Some(item) = schedule
                .items
                .find_mut(item_hash, |old| old.handle == handle)
            {
                item.sampling_interval = sampling_interval;
                schedule.refresh();
            }
        }
    }

    /// Update the mode under the source's publication fence without cloning its key.
    pub fn set_sampler_mode(
        &self,
        node_id: &NodeId,
        attribute: AttributeId,
        handle: MonitoredItemHandle,
        mode: MonitoringMode,
    ) {
        let registry = self.samplers.lock();
        let hash = registry.hashes.hash_one((node_id, attribute));
        if let Some(source) = registry.values.find(hash, |old| {
            old.node_id.as_ref() == node_id && old.attribute == attribute
        }) {
            let mut schedule = source.schedule.lock();
            let item_hash = registry.hashes.hash_one(handle);
            if let Some(item) = schedule
                .items
                .find_mut(item_hash, |old| old.handle == handle)
            {
                item.mode = mode;
                schedule.refresh();
            }
        }
    }

    /// Revoke a source before returning its last registration; in-flight output cannot publish.
    /// Final application capture destruction occurs after the registry lock has retired.
    pub fn remove_sampler(
        &self,
        node_id: &NodeId,
        attribute: AttributeId,
        handle: MonitoredItemHandle,
    ) {
        let retired = {
            let mut registry = self.samplers.lock();
            let hash = registry.hashes.hash_one((node_id, attribute));
            let empty = if let Some(source) = registry.values.find(hash, |old| {
                old.node_id.as_ref() == node_id && old.attribute == attribute
            }) {
                let mut schedule = source.schedule.lock();
                let item_hash = registry.hashes.hash_one(handle);
                schedule.items.remove(item_hash, |old| old.handle == handle);
                schedule.refresh();
                if schedule.items.is_empty() {
                    schedule.active = false;
                    true
                } else {
                    false
                }
            } else {
                false
            };
            if empty {
                registry.values.remove(hash, |old| {
                    old.node_id.as_ref() == node_id && old.attribute == attribute
                })
            } else {
                None
            }
        };
        drop(retired);
    }

    /// Snapshot only admitted shared registrations, then execute user callbacks without registry locks.
    fn sample(
        samplers: &SharedDecoded<Mutex<Registry>>,
        subscriptions: &SubscriptionCache,
        token: &Cancellation,
    ) -> EncodingResult<()> {
        let scope = DecodeScope::new(samplers.allocation_budget());
        let snapshot = {
            let registry = samplers.lock();
            let mut values = StagedVec::new(&scope, registry.values.len())?;
            for value in registry.values.iter() {
                values.push_with(|| Ok(value.clone()))?;
            }
            values
        };
        let now = Instant::now();
        for source in snapshot {
            if token.is_cancelled() || subscriptions.stop_token.is_cancelled() {
                return Ok(());
            }
            {
                let mut schedule = source.schedule.lock();
                if !schedule.active
                    || !schedule.enabled
                    || schedule
                        .last_sample
                        .checked_add(schedule.sampling_interval)
                        .is_none_or(|due| due > now)
                {
                    continue;
                }
                schedule.last_sample = now;
            }
            let value = (source.callback.lock().value)();
            let Some(value) = value else {
                continue;
            };
            if !ng_gateway_runtime::admission::ByteBudget::is_same_domain(
                value.allocation_budget(),
                samplers.allocation_budget(),
            ) {
                return Err(Error::new(
                    StatusCode::BadInvalidArgument,
                    "Sampler output belongs to another allocation domain",
                ));
            }
            // Removal shares this fence; no user callback or destructor runs inside it.
            let schedule = source.schedule.lock();
            if schedule.active
                && schedule.enabled
                && !token.is_cancelled()
                && !subscriptions.stop_token.is_cancelled()
            {
                subscriptions
                    .notify_data_change(std::iter::once((
                        value,
                        source.node_id.as_ref(),
                        source.attribute,
                    )))?
                    .ensure_success()?;
            }
        }
        Ok(())
    }

    /// Sample on the actual backend cadence; resource pressure remains an explicit typed failure.
    async fn run_internal(
        samplers: SharedDecoded<Mutex<Registry>>,
        interval: Duration,
        subscriptions: Arc<SubscriptionCache>,
        token: Cancellation,
    ) {
        let mut tick = tokio::time::interval(interval);
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            tick.tick().await;
            if token.is_cancelled() || subscriptions.stop_token.is_cancelled() {
                return;
            }
            if let Err(error) = Self::sample(&samplers, &subscriptions, &token) {
                tracing::warn!(status = %error.status(), "Periodic sample notification admission failed");
            }
        }
    }
}
