//! Bounded shared serialized WebSocket body cache keyed by effective permission projection.
//!
//! All entries live inside the host's [`ByteBudget`] with hard entry-count, byte, and TTL caps.
//! - Key includes `(cache_projection_key, policy_generation, activation_generation, device_id,
//!   base_version, version, selection, fragment start, row and byte limits, format_version)` — never raw role names or user identifiers.
//! - Dropping the final active subscriber immediately purges the cache and returns every byte.
//! - Advancing `policy_generation` immediately evicts all entries from previous policy revisions.

use super::common::LimitedBuffer;
use ng_gateway_contracts::management::monitor::MonitorChange;
use ng_gateway_models::{generation::PolicyGeneration, key::SnapshotScope};
use ng_gateway_runtime::{
    admission::{ByteBudget, ByteLease},
    allocation::Shared,
};
use std::{
    alloc::Layout,
    collections::{HashMap, VecDeque},
    io::{Error as IoError, ErrorKind as StdErrorKind, Result as StdResult, Write},
    mem::size_of,
    sync::{
        atomic::{AtomicU64, AtomicUsize, Ordering},
        Arc, Mutex, MutexGuard, OnceLock,
    },
    time::{Duration, Instant},
};
use tokio::sync::Notify;

/// Default maximum serialized body entries retained simultaneously in [`SharedWsBodyCache`].
const DEFAULT_MAX_ENTRIES: usize = 1024;
/// Default maximum lifetime of any cached serialized monitor body.
const DEFAULT_ENTRY_TTL: Duration = Duration::from_secs(10);
/// Maximum single cached body size (protects cache from one oversized snapshot evicting everything).
const DEFAULT_MAX_ENTRY_BYTES: usize = 2 * 1024 * 1024;

/// Canonical lookup key for a shared serialized monitor payload body.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(super) struct SharedWsBodyKey {
    /// SHA-256 canonical digest of effective permission projection (never role name or user ID).
    pub cache_projection_key: [u8; 32],
    /// Authorization policy generation active at admission time.
    pub policy_generation: PolicyGeneration,
    /// Monotonic channel activation generation owning the device topology.
    pub activation_generation: u64,
    /// The installation and full coverage are part of a resumable body identity.
    pub channel_id: i32,
    pub totals: [u32; 4],
    /// Target device identifier.
    pub device_id: i32,
    /// `None` for full `Snapshot`, `Some(base_version)` for `Delta`.
    pub base_version: Option<u64>,
    /// Exact device state version serialized in this body.
    pub version: u64,
    /// Stable topology selection, without any private subscription data.
    pub selection: [u8; 32],
    /// First eligible relative slot.
    pub start: u32,
    pub part: u32,
    pub row_limit: usize,
    /// Exact capacity after writing the private envelope. Different capacities cannot share failures.
    pub body_limit: usize,
    /// Wire contract format version.
    pub format_version: u16,
}

/// Measured coverage of the complete records in a shared changes array.
#[derive(Debug, Clone, Copy, Default)]
pub(super) struct FragmentSpan {
    pub(super) next_slot: u32,
    pub(super) counts: [u32; 4],
    pub(super) len: u32,
}

/// Immutable comma-separated change records and the exclusive resume position.
///
/// Field drop order releases `json` before `_lease` returns credit to [`ByteBudget`].
#[derive(Debug)]
pub(super) struct CachedWsBody {
    json: String,
    pub(super) span: FragmentSpan,
    _lease: ByteLease,
}

impl CachedWsBody {
    fn for_frame(self: &Arc<Self>, limit: usize) -> StdResult<Arc<Self>> {
        if self.json.len() > limit {
            return Err(StdErrorKind::FileTooLarge.into());
        }
        Ok(Arc::clone(self))
    }

    /// Borrow the exact sequence of complete JSON records.
    pub(crate) fn as_str(&self) -> &str {
        self.json.as_ref()
    }
}

pub(super) struct CacheWriter<'a> {
    span: FragmentSpan,
    cache: &'a SharedWsBodyCache,
    buffer: LimitedBuffer,
}

impl CacheWriter<'_> {
    /// Never retain a prefix of the next record or a dangling separator.
    pub(super) fn append(
        &mut self,
        slot: u32,
        scope: SnapshotScope,
        change: &MonitorChange<'_>,
    ) -> StdResult<bool> {
        let checkpoint = self.buffer.len();
        let result = (|| {
            if self.span.len != 0 {
                self.write_all(b",")?;
            }
            serde_json::to_writer(&mut *self, change).map_err(|error| {
                IoError::from(error.io_error_kind().unwrap_or(StdErrorKind::InvalidData))
            })
        })();
        match result {
            Ok(()) => {
                self.span.next_slot = slot.checked_add(1).ok_or(StdErrorKind::InvalidData)?;
                self.span.counts[scope.index()] += 1;
                self.span.len += 1;
                Ok(true)
            }
            Err(error) if error.kind() == StdErrorKind::FileTooLarge && self.span.len != 0 => {
                self.buffer.truncate(checkpoint);
                Ok(false)
            }
            Err(error) => Err(error),
        }
    }
}
impl Write for CacheWriter<'_> {
    fn write(&mut self, bytes: &[u8]) -> StdResult<usize> {
        match self.buffer.write(bytes) {
            Err(error) if error.kind() == StdErrorKind::OutOfMemory => self
                .cache
                .lock_state()
                .admit(&self.cache.evictions, |_| self.buffer.write(bytes)),
            result => result,
        }
    }

    fn flush(&mut self) -> StdResult<()> {
        self.buffer.flush()
    }
}

/// Point-in-time observability counters for [`SharedWsBodyCache`].
#[cfg(test)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct SharedWsBodyCacheStats {
    /// Number of cache hits avoiding duplicate JSON serialization.
    pub hits: u64,
    /// Number of cache misses requiring fresh encoding.
    pub misses: u64,
    /// Number of entries evicted due to capacity, TTL, policy change, or zero subscribers.
    pub evictions: u64,
    /// Currently retained entries.
    pub entries: usize,
    /// Currently active monitor subscribers holding a [`SubscriberGuard`].
    pub active_subscribers: usize,
}

struct CacheEntry {
    body: Arc<CachedWsBody>,
    inserted_at: Instant,
    bytes: usize,
}

type EncodingResult = Result<Arc<CachedWsBody>, StdErrorKind>;

struct BodyBuild {
    ready: Notify,
    result: OnceLock<EncodingResult>,
}

impl BodyBuild {
    async fn wait(&self, limit: usize) -> StdResult<Arc<CachedWsBody>> {
        let notified = self.ready.notified();
        tokio::pin!(notified);
        notified.as_mut().enable();
        if self.result.get().is_none() {
            notified.await;
        }
        self.result
            .get()
            .ok_or(StdErrorKind::Interrupted)?
            .clone()?
            .for_frame(limit)
    }

    fn finish(&self, outcome: EncodingResult) {
        if self.result.set(outcome).is_ok() {
            self.ready.notify_waiters();
        }
    }
}

struct EncodingOwner<'a> {
    cache: &'a SharedWsBodyCache,
    key: SharedWsBodyKey,
}

impl Drop for EncodingOwner<'_> {
    fn drop(&mut self) {
        let mut state = self.cache.lock_state();
        if let Some(build) = state.building.remove(&self.key) {
            build.finish(Err(StdErrorKind::Interrupted));
        }
        if state.building.is_empty() && state.entries.is_empty() {
            state.release_storage();
        }
    }
}

struct CacheState {
    building: HashMap<SharedWsBodyKey, Shared<BodyBuild>>,
    entries: HashMap<SharedWsBodyKey, CacheEntry>,
    order: VecDeque<SharedWsBodyKey>,
    retained_bytes: usize,
    index_capacity: usize,
    index_lease: Option<ByteLease>,
    highest_policy_generation: Option<PolicyGeneration>,
}

impl CacheState {
    fn new() -> Self {
        Self {
            building: HashMap::new(),
            entries: HashMap::new(),
            order: VecDeque::new(),
            retained_bytes: 0,
            index_capacity: 0,
            index_lease: None,
            highest_policy_generation: None,
        }
    }

    fn clear(&mut self) -> u64 {
        let count = self.entries.len() as u64;
        self.entries.clear();
        self.order.clear();
        self.retained_bytes = 0;
        count
    }

    fn release_storage(&mut self) {
        self.entries = HashMap::new();
        self.order = VecDeque::new();
        self.building = HashMap::new();
        self.index_capacity = 0;
        self.index_lease = None;
    }

    /// Grow the two hash indexes and FIFO only after admitting their replacement
    /// alongside the old allocations. Two power-of-two buckets per requested
    /// slot cover the hash table load factor, with aligned control bytes.
    fn reserve_slot(
        &mut self,
        budget: &ByteBudget,
        limit: usize,
        max_bytes: usize,
    ) -> StdResult<()> {
        let needed = (self.entries.len() + self.building.len() + 1).min(limit);
        if needed <= self.index_capacity {
            return Ok(());
        }
        let cap = needed
            .checked_next_power_of_two()
            .ok_or(StdErrorKind::OutOfMemory)?
            .min(limit);
        let buckets = cap
            .max(4)
            .checked_next_power_of_two()
            .and_then(|n| n.checked_mul(2))
            .ok_or(StdErrorKind::OutOfMemory)?;
        let paths = size_of::<(SharedWsBodyKey, CacheEntry)>()
            + size_of::<(SharedWsBodyKey, Shared<BodyBuild>)>()
            + 2;
        let bytes = buckets
            .checked_mul(paths)
            .and_then(|n| n.checked_add(64))
            .and_then(|n| n.checked_add(cap.checked_mul(size_of::<SharedWsBodyKey>())?))
            .ok_or(StdErrorKind::OutOfMemory)?;
        if bytes > max_bytes {
            return Err(StdErrorKind::OutOfMemory.into());
        }
        let credit = budget.reserve(bytes).ok_or(StdErrorKind::OutOfMemory)?;
        let mut entries = HashMap::new();
        let mut building = HashMap::new();
        let mut order = VecDeque::new();
        entries
            .try_reserve(cap)
            .map_err(|_| StdErrorKind::OutOfMemory)?;
        building
            .try_reserve(cap)
            .map_err(|_| StdErrorKind::OutOfMemory)?;
        order
            .try_reserve_exact(cap)
            .map_err(|_| StdErrorKind::OutOfMemory)?;
        entries.extend(self.entries.drain());
        building.extend(self.building.drain());
        order.append(&mut self.order);
        self.entries = entries;
        self.building = building;
        self.order = order;
        self.index_capacity = cap;
        self.index_lease = Some(credit);
        Ok(())
    }

    fn remove_key(&mut self, key: &SharedWsBodyKey) -> bool {
        if let Some(entry) = self.entries.remove(key) {
            self.retained_bytes = self.retained_bytes.saturating_sub(entry.bytes);
            true
        } else {
            false
        }
    }

    fn evict_expired(&mut self, now: Instant, ttl: Duration) -> u64 {
        let mut evicted = 0u64;
        while let Some(&front) = self.order.front() {
            let expired = match self.entries.get(&front) {
                Some(entry) => now.saturating_duration_since(entry.inserted_at) >= ttl,
                None => {
                    self.order.pop_front();
                    continue;
                }
            };
            if !expired {
                break;
            }
            self.order.pop_front();
            if self.remove_key(&front) {
                evicted += 1;
            }
        }
        evicted
    }

    /// Refuse only after every reclaimable ready entry has had a chance to release credit.
    /// The operation must return an allocation error before publishing any new entry.
    fn admit<T>(
        &mut self,
        evictions: &AtomicU64,
        mut attempt: impl FnMut(&mut Self) -> StdResult<T>,
    ) -> StdResult<T> {
        loop {
            match attempt(self) {
                Err(error) if error.kind() == StdErrorKind::OutOfMemory && self.evict_oldest() => {
                    evictions.fetch_add(1, Ordering::Relaxed);
                }
                result => return result,
            }
        }
    }

    fn evict_oldest(&mut self) -> bool {
        while let Some(front) = self.order.pop_front() {
            if self.remove_key(&front) {
                return true;
            }
        }
        false
    }
}

/// Process-wide bounded cache sharing serialized monitor bodies across authorized subscribers.
pub(crate) struct SharedWsBodyCache {
    budget: ByteBudget,
    max_entries: usize,
    max_bytes: usize,
    max_entry_bytes: usize,
    ttl: Duration,
    state: Mutex<CacheState>,
    active_subscribers: AtomicUsize,
    hits: AtomicU64,
    misses: AtomicU64,
    evictions: AtomicU64,
}

/// RAII subscriber registration guaranteeing immediate cache purge when active subscribers reach `0`.
pub(crate) struct SubscriberGuard {
    cache: Arc<SharedWsBodyCache>,
}

impl Drop for SubscriberGuard {
    fn drop(&mut self) {
        let mut state = self.cache.lock_state();
        let previous = self.cache.active_subscribers.fetch_sub(1, Ordering::AcqRel);
        if previous == 1 {
            // Last subscriber left: purge all retained bodies immediately so idle fan-out holds 0 bytes.
            self.cache
                .evictions
                .fetch_add(state.clear(), Ordering::Relaxed);
            if state.building.is_empty() {
                state.release_storage();
            }
        }
    }
}

impl SharedWsBodyCache {
    /// Construct a bounded cache charging physical retained JSON bytes to `budget`.
    pub(crate) fn new(parent: &ByteBudget, max_bytes: usize) -> StdResult<Self> {
        Self::with_limits(
            parent,
            DEFAULT_MAX_ENTRIES,
            max_bytes,
            DEFAULT_MAX_ENTRY_BYTES.min(max_bytes),
            DEFAULT_ENTRY_TTL,
        )
    }

    /// Construct a cache with explicit entry-count, byte, per-entry, and TTL bounds.
    pub(crate) fn with_limits(
        parent: &ByteBudget,
        max_entries: usize,
        max_bytes: usize,
        max_entry_bytes: usize,
        ttl: Duration,
    ) -> StdResult<Self> {
        Ok(Self {
            budget: parent.category(max_bytes)?,
            max_entries: max_entries.max(1),
            max_bytes,
            max_entry_bytes,
            ttl,
            state: Mutex::new(CacheState::new()),
            active_subscribers: AtomicUsize::new(0),
            hits: AtomicU64::new(0),
            misses: AtomicU64::new(0),
            evictions: AtomicU64::new(0),
        })
    }

    /// Register one active monitor subscriber and return its RAII retirement guard.
    pub(crate) fn register_subscriber(self: &Arc<Self>) -> SubscriberGuard {
        let _registration = self.lock_state();
        self.active_subscribers.fetch_add(1, Ordering::AcqRel);
        SubscriberGuard {
            cache: Arc::clone(self),
        }
    }

    /// Acquire cache state lock, recovering gracefully if a prior holder panicked.
    fn lock_state(&self) -> MutexGuard<'_, CacheState> {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Evict all cached entries whose `policy_generation` differs from `current_policy_generation`.
    pub(crate) fn invalidate_for_policy_generation(
        &self,
        current_policy_generation: PolicyGeneration,
    ) {
        let mut guard = self.lock_state();
        let state = &mut *guard;
        if state.highest_policy_generation > Some(current_policy_generation) {
            return;
        }
        if state.entries.is_empty() {
            state.highest_policy_generation = state
                .highest_policy_generation
                .max(Some(current_policy_generation));
            return;
        }
        let mut evicted = 0u64;
        let retained_bytes = &mut state.retained_bytes;
        state.entries.retain(|key, entry| {
            let keep = key.policy_generation == current_policy_generation;
            if !keep {
                *retained_bytes = retained_bytes.saturating_sub(entry.bytes);
                evicted += 1;
            }
            keep
        });
        let entries = &state.entries;
        state.order.retain(|key| entries.contains_key(key));
        if state.entries.is_empty() && state.building.is_empty() {
            state.release_storage();
        }
        state.highest_policy_generation = state
            .highest_policy_generation
            .max(Some(current_policy_generation));
        if evicted > 0 {
            self.evictions.fetch_add(evicted, Ordering::Relaxed);
        }
    }

    /// Look up a valid cached body or encode once outside the cache lock and admit into the cache.
    ///
    /// Never caches while `active_subscribers == 0`. Fails closed with `OutOfMemory` if
    /// the host [`ByteBudget`] cannot admit the encoded body.
    pub(super) async fn get_or_encode(
        &self,
        key: SharedWsBodyKey,
        encode: impl FnOnce(&mut CacheWriter<'_>) -> StdResult<()>,
    ) -> StdResult<Arc<CachedWsBody>> {
        let limit = key.body_limit;
        let waiter = {
            let mut state = self.lock_state();
            if Some(key.policy_generation) > state.highest_policy_generation {
                self.evictions.fetch_add(state.clear(), Ordering::Relaxed);
                state.highest_policy_generation = Some(key.policy_generation);
            }
            if Some(key.policy_generation) < state.highest_policy_generation {
                return Err(StdErrorKind::PermissionDenied.into());
            }
            self.evictions.fetch_add(
                state.evict_expired(Instant::now(), self.ttl),
                Ordering::Relaxed,
            );
            if let Some(hit) = state.entries.get(&key) {
                self.hits.fetch_add(1, Ordering::Relaxed);
                return hit.body.for_frame(limit);
            }
            if let Some(flight) = state.building.get(&key) {
                Some(flight.clone())
            } else {
                if state.building.len() >= self.max_entries {
                    return Err(StdErrorKind::WouldBlock.into());
                }
                state.admit(&self.evictions, |state| {
                    state.reserve_slot(&self.budget, self.max_entries, self.max_bytes)
                })?;
                let available = self
                    .max_bytes
                    .saturating_sub(state.index_lease.as_ref().map_or(0, ByteLease::bytes));
                while state.retained_bytes > available && state.evict_oldest() {
                    self.evictions.fetch_add(1, Ordering::Relaxed);
                }
                let build = state.admit(&self.evictions, |_| {
                    Shared::try_new(&self.budget, || BodyBuild {
                        ready: Notify::new(),
                        result: OnceLock::new(),
                    })
                })?;
                state.building.insert(key, build);
                None
            }
        };
        if let Some(waiter) = waiter {
            self.hits.fetch_add(1, Ordering::Relaxed);
            return waiter.wait(limit).await;
        }

        let _owner = EncodingOwner { cache: self, key };
        self.misses.fetch_add(1, Ordering::Relaxed);
        let result = self.build_body(limit, encode);
        let mut state = self.lock_state();
        let result = if Some(key.policy_generation) < state.highest_policy_generation {
            Err(StdErrorKind::PermissionDenied.into())
        } else {
            result
        };
        if let Ok(body) = &result {
            let available = self
                .max_bytes
                .saturating_sub(state.index_lease.as_ref().map_or(0, ByteLease::bytes));
            let charge = body._lease.bytes();
            if self.active_subscribers.load(Ordering::Acquire) != 0
                && charge <= self.max_entry_bytes.min(available)
            {
                let mut evicted = 0;
                while (state.entries.len() >= self.max_entries
                    || state.retained_bytes.saturating_add(charge) > available)
                    && state.evict_oldest()
                {
                    evicted += 1;
                }
                self.evictions.fetch_add(evicted, Ordering::Relaxed);
                state.retained_bytes += charge;
                state.entries.insert(
                    key,
                    CacheEntry {
                        body: Arc::clone(body),
                        inserted_at: Instant::now(),
                        bytes: charge,
                    },
                );
                state.order.push_back(key);
            }
        }
        if let Some(flight) = state.building.get(&key) {
            flight.finish(result.as_ref().map(Arc::clone).map_err(IoError::kind));
        }
        drop(state);
        result
    }

    fn build_body(
        &self,
        limit: usize,
        encode: impl FnOnce(&mut CacheWriter<'_>) -> StdResult<()>,
    ) -> StdResult<Arc<CachedWsBody>> {
        let overhead = Layout::new::<[usize; 2]>()
            .extend(Layout::new::<CachedWsBody>())
            .map_err(|_| StdErrorKind::OutOfMemory)?
            .0
            .pad_to_align()
            .size();
        let credit = self.lock_state().admit(&self.evictions, |_| {
            self.budget
                .reserve(overhead)
                .ok_or_else(|| StdErrorKind::OutOfMemory.into())
        })?;
        let mut writer = CacheWriter {
            span: FragmentSpan::default(),
            cache: self,
            buffer: LimitedBuffer::admitted(limit, credit),
        };
        encode(&mut writer)?;
        let (json, lease) = writer.buffer.into_admitted_text()?;
        Ok(Arc::new(CachedWsBody {
            json,
            span: writer.span,
            _lease: lease,
        }))
    }

    /// Joining the last subscriber must release both the index and any
    /// shared body still pinned by an encoder or the outgoing transport.
    pub(crate) fn is_idle(&self) -> bool {
        let state = self.lock_state();
        self.active_subscribers.load(Ordering::Acquire) == 0
            && state.entries.is_empty()
            && state.order.is_empty()
            && state.building.is_empty()
            && state.index_capacity == 0
            && state.retained_bytes == 0
            && self.budget.used_bytes() == 0
    }

    /// Snapshot current cache statistics for diagnostics and verification.
    #[cfg(test)]
    pub(crate) fn stats(&self) -> SharedWsBodyCacheStats {
        let entries = self.lock_state().entries.len();
        SharedWsBodyCacheStats {
            hits: self.hits.load(Ordering::Relaxed),
            misses: self.misses.load(Ordering::Relaxed),
            evictions: self.evictions.load(Ordering::Relaxed),
            entries,
            active_subscribers: self.active_subscribers.load(Ordering::Acquire),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{error::Error, sync::mpsc};
    use tokio::{
        runtime::Handle,
        sync::oneshot,
        task::{spawn_blocking, yield_now, JoinSet},
        time::timeout,
    };

    fn sample_key(proj: u8, policy_gen: i64, version: u64) -> SharedWsBodyKey {
        SharedWsBodyKey {
            cache_projection_key: [proj; 32],
            policy_generation: policy_gen.try_into().expect("positive test revision"),
            activation_generation: 1,
            device_id: 7,
            channel_id: 1,
            totals: [1, 0, 0, 0],
            base_version: None,
            version,
            selection: [0; 32],
            start: 0,
            part: 0,
            row_limit: 4096,
            body_limit: 1024,
            format_version: 1,
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn concurrent_cold_readers_encode_once_and_quota_failure_can_retry(
    ) -> Result<(), Box<dyn Error>> {
        const CLIENTS: usize = 128;
        let budget = ByteBudget::try_new(128 * 1024)?;
        let cache = Arc::new(SharedWsBodyCache::new(&budget, 64 * 1024)?);
        let baseline = budget.used_bytes();
        let guard = cache.register_subscriber();
        let calls = Arc::new(AtomicUsize::new(0));
        let key = sample_key(1, 1, 1);
        let (entered, started) = oneshot::channel();
        let (release, proceed) = mpsc::channel();
        let runtime = Handle::current();
        let first = Arc::clone(&cache);
        let first_calls = Arc::clone(&calls);
        let leader = spawn_blocking(move || {
            runtime.block_on(first.get_or_encode(
                SharedWsBodyKey {
                    body_limit: 1024,
                    ..key
                },
                |out| {
                    first_calls.fetch_add(1, Ordering::Relaxed);
                    entered.send(()).map_err(|_| StdErrorKind::Interrupted)?;
                    proceed
                        .recv_timeout(Duration::from_secs(10))
                        .map_err(|_| StdErrorKind::TimedOut)?;
                    out.write_all(b"{}")
                },
            ))
        });
        started.await?;
        // The narrow producer is still blocked. A different envelope limit, filter
        // or topology must not wait for, or share the outcome of, that flight.
        for alternative in [
            SharedWsBodyKey {
                body_limit: 2048,
                ..key
            },
            SharedWsBodyKey {
                selection: [7; 32],
                ..key
            },
            SharedWsBodyKey {
                channel_id: 2,
                ..key
            },
            SharedWsBodyKey {
                totals: [2, 0, 0, 0],
                ..key
            },
            SharedWsBodyKey { start: 1, ..key },
            SharedWsBodyKey { part: 1, ..key },
        ] {
            let body = timeout(
                Duration::from_secs(1),
                cache.get_or_encode(alternative, |out| out.write_all(b"independent")),
            )
            .await??;
            assert_eq!(body.as_str(), "independent");
        }
        let mut tasks = JoinSet::new();
        for _ in 1..CLIENTS {
            let cache = Arc::clone(&cache);
            let calls = Arc::clone(&calls);
            tasks.spawn(async move {
                cache
                    .get_or_encode(
                        SharedWsBodyKey {
                            body_limit: 1024,
                            ..key
                        },
                        |out| {
                            calls.fetch_add(1, Ordering::Relaxed);
                            out.write_all(b"{}")
                        },
                    )
                    .await
            });
        }
        timeout(Duration::from_secs(5), async {
            while cache.hits.load(Ordering::Relaxed) != (CLIENTS - 1) as u64 {
                yield_now().await;
            }
        })
        .await?;
        release.send(())?;
        assert_eq!(leader.await??.as_str(), "{}");
        while let Some(result) = tasks.join_next().await {
            assert_eq!(result??.as_str(), "{}");
        }
        assert_eq!(calls.load(Ordering::Relaxed), 1);
        let new_key = sample_key(1, 1, 2);
        let error = cache
            .get_or_encode(
                SharedWsBodyKey {
                    body_limit: 1,
                    ..new_key
                },
                |out| out.write_all(b"{}"),
            )
            .await
            .expect_err("frame exceeds limit");
        assert_eq!(error.kind(), StdErrorKind::FileTooLarge);
        assert_eq!(
            cache
                .get_or_encode(
                    SharedWsBodyKey {
                        body_limit: 2,
                        ..new_key
                    },
                    |out| out.write_all(b"{}")
                )
                .await?
                .as_str(),
            "{}"
        );
        drop(guard);
        assert_eq!(budget.used_bytes(), baseline);
        Ok(())
    }

    #[tokio::test]
    async fn cache_quota_reclaims() -> Result<(), Box<dyn Error>> {
        let parent = ByteBudget::try_new(128 * 1024)?;
        let original = parent.used_bytes();
        let cache = Arc::new(SharedWsBodyCache::new(&parent, 16 * 1024)?);
        let guard = cache.register_subscriber();
        let contents = [b'x'; 8000];
        let first = cache
            .get_or_encode(
                SharedWsBodyKey {
                    body_limit: contents.len(),
                    ..sample_key(1, 1, 1)
                },
                |out| out.write_all(&contents),
            )
            .await?;
        let second = sample_key(1, 1, 2);
        let encode = |out: &mut CacheWriter<'_>| out.write_all(&contents);
        assert_eq!(
            cache
                .get_or_encode(
                    SharedWsBodyKey {
                        body_limit: contents.len(),
                        ..second
                    },
                    encode
                )
                .await
                .expect_err("external reader retains quota")
                .kind(),
            StdErrorKind::OutOfMemory
        );
        drop(first);
        drop(
            cache
                .get_or_encode(
                    SharedWsBodyKey {
                        body_limit: contents.len(),
                        ..second
                    },
                    encode,
                )
                .await?,
        );
        let third = cache
            .get_or_encode(
                SharedWsBodyKey {
                    body_limit: contents.len(),
                    ..sample_key(1, 1, 3)
                },
                encode,
            )
            .await?;
        assert_eq!(third.as_str().len(), contents.len());
        assert!(cache.stats().evictions >= 2);
        assert!(!cache.is_idle());
        drop(guard);
        assert_eq!(cache.stats().entries, 0);
        assert!(
            !cache.is_idle(),
            "the last outgoing body still owns its charge"
        );
        drop(third);
        assert!(cache.is_idle());
        drop(cache);
        assert_eq!(parent.used_bytes(), original);
        Ok(())
    }

    /// 128 subscribers with identical effective permission projection serialize once and reuse 127 times;
    /// policy change and zero-subscriber retirement immediately release every physical byte.
    #[tokio::test]
    async fn shared_body_cache_shares_across_128_subscribers_and_reclaims_on_policy_or_idle(
    ) -> Result<(), Box<dyn Error>> {
        let budget = ByteBudget::try_new(1024 * 1024)?;
        let cache = Arc::new(SharedWsBodyCache::new(&budget, 256 * 1024)?);
        let baseline = budget.used_bytes();

        // 0 subscribers: must never retain cached entries after caller drops the body.
        let uncached = cache
            .get_or_encode(
                SharedWsBodyKey {
                    body_limit: 4096,
                    ..sample_key(1, 1, 10)
                },
                |out| out.write_all(b"{\"v\":10}"),
            )
            .await?;
        assert_eq!(cache.stats().entries, 0);
        drop(uncached);
        assert_eq!(budget.used_bytes(), baseline);

        // 128 subscribers sharing identical projection key: 1 miss + 127 hits!
        let mut guards = Vec::with_capacity(128);
        for _ in 0..128 {
            guards.push(cache.register_subscriber());
        }
        let mut encode_calls = 0usize;
        let key = sample_key(1, 1, 10);
        for _ in 0..128 {
            let body = cache
                .get_or_encode(
                    SharedWsBodyKey {
                        body_limit: 4096,
                        ..key
                    },
                    |out| {
                        encode_calls += 1;
                        out.write_all(b"{\"activation_generation\":\"1\",\"version\":\"10\"}")
                    },
                )
                .await?;
            assert_eq!(
                body.as_str(),
                "{\"activation_generation\":\"1\",\"version\":\"10\"}"
            );
        }
        assert_eq!(encode_calls, 1, "128 subscribers must serialize only once");
        assert_eq!(cache.stats().hits, 127);
        assert_eq!(cache.stats().entries, 1);

        // Distinct permission projection never aliases cached body.
        let other = cache
            .get_or_encode(
                SharedWsBodyKey {
                    body_limit: 4096,
                    ..sample_key(2, 1, 10)
                },
                |out| {
                    encode_calls += 1;
                    out.write_all(b"{\"restricted\":true}")
                },
            )
            .await?;
        assert_eq!(other.as_str(), "{\"restricted\":true}");
        assert_eq!(encode_calls, 2);
        assert_eq!(cache.stats().entries, 2);
        drop(other);

        // Policy generation advance immediately invalidates all old-generation entries.
        cache.invalidate_for_policy_generation(2_i64.try_into()?);
        assert_eq!(cache.stats().entries, 0);
        assert_eq!(budget.used_bytes(), baseline);

        // Re-populate under policy_gen=2, then drop all 128 subscribers -> immediate full reclaim.
        let body = cache
            .get_or_encode(
                SharedWsBodyKey {
                    body_limit: 4096,
                    ..sample_key(1, 2, 11)
                },
                |out| out.write_all(b"{\"v\":11}"),
            )
            .await?;
        drop(body);
        assert_eq!(cache.stats().entries, 1);
        assert!(budget.used_bytes() > baseline);
        drop(guards);
        assert_eq!(cache.stats().active_subscribers, 0);
        assert_eq!(cache.stats().entries, 0);
        assert_eq!(budget.used_bytes(), baseline);
        Ok(())
    }
}
