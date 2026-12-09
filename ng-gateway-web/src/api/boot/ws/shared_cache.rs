//! Bounded shared serialized WebSocket body cache keyed by effective permission projection (P06.16–18, P06.20).
//!
//! All entries live inside the host's [`ByteBudget`] with hard entry-count, byte, and TTL caps.
//! - Key includes `(cache_projection_key, policy_generation, activation_generation, device_id,
//!   base_version, version, format_version)` — never raw role names or user identifiers.
//! - Dropping the final active subscriber immediately purges the cache and returns every byte.
//! - Advancing `policy_generation` immediately evicts all entries from previous policy revisions.

use ng_gateway_runtime::admission::{ByteBudget, ByteLease};
use std::{
    collections::{HashMap, VecDeque},
    io::{ErrorKind as StdErrorKind, Result as StdResult},
    mem::size_of,
    sync::{
        atomic::{AtomicU64, AtomicUsize, Ordering},
        Arc, Mutex, MutexGuard,
    },
    time::{Duration, Instant},
};

/// Default maximum serialized body entries retained simultaneously in [`SharedWsBodyCache`].
const DEFAULT_MAX_ENTRIES: usize = 1024;
/// Default maximum lifetime of any cached serialized monitor body.
const DEFAULT_ENTRY_TTL: Duration = Duration::from_secs(10);
/// Maximum single cached body size (protects cache from one oversized snapshot evicting everything).
const DEFAULT_MAX_ENTRY_BYTES: usize = 2 * 1024 * 1024;

/// Canonical lookup key for a shared serialized monitor payload body (P06.16).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) struct SharedWsBodyKey {
    /// SHA-256 canonical digest of effective permission projection (never role name or user ID).
    pub cache_projection_key: [u8; 32],
    /// Authorization policy generation active at admission time.
    pub policy_generation: i64,
    /// Monotonic channel activation generation owning the device topology.
    pub activation_generation: u64,
    /// Target device identifier.
    pub device_id: i32,
    /// `None` for full `Snapshot`, `Some(base_version)` for `Delta`.
    pub base_version: Option<u64>,
    /// Exact device state version serialized in this body.
    pub version: u64,
    /// Wire contract format version.
    pub format_version: u16,
}

/// Immutable shared serialized JSON body (`{"activation_generation":...}`) with exact byte lease.
///
/// Field drop order releases `json` before `_lease` returns credit to [`ByteBudget`].
#[derive(Debug)]
pub(crate) struct CachedWsBody {
    json: Arc<str>,
    _lease: ByteLease,
}

impl CachedWsBody {
    /// Borrow the serialized JSON object body (starting with `{` and ending with `}`).
    pub(crate) fn as_str(&self) -> &str {
        self.json.as_ref()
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

struct CacheState {
    entries: HashMap<SharedWsBodyKey, CacheEntry>,
    order: VecDeque<SharedWsBodyKey>,
    retained_bytes: usize,
    highest_policy_generation: i64,
}

impl CacheState {
    fn new() -> Self {
        Self {
            entries: HashMap::new(),
            order: VecDeque::new(),
            retained_bytes: 0,
            highest_policy_generation: i64::MIN,
        }
    }

    fn clear(&mut self) -> u64 {
        let count = self.entries.len() as u64;
        self.entries.clear();
        self.order.clear();
        self.retained_bytes = 0;
        count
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
        let previous = self.cache.active_subscribers.fetch_sub(1, Ordering::AcqRel);
        if previous == 1 {
            // Last subscriber left: purge all retained bodies immediately so idle fan-out holds 0 bytes (P06.18, P06.20).
            self.cache.clear();
        }
    }
}

impl SharedWsBodyCache {
    /// Construct a bounded cache charging physical retained JSON bytes to `budget`.
    pub(crate) fn new(budget: ByteBudget, max_bytes: usize) -> Self {
        Self::with_limits(
            budget,
            DEFAULT_MAX_ENTRIES,
            max_bytes,
            DEFAULT_MAX_ENTRY_BYTES.min(max_bytes),
            DEFAULT_ENTRY_TTL,
        )
    }

    /// Construct a cache with explicit entry-count, byte, per-entry, and TTL bounds.
    pub(crate) fn with_limits(
        budget: ByteBudget,
        max_entries: usize,
        max_bytes: usize,
        max_entry_bytes: usize,
        ttl: Duration,
    ) -> Self {
        Self {
            budget,
            max_entries: max_entries.max(1),
            max_bytes,
            max_entry_bytes,
            ttl,
            state: Mutex::new(CacheState::new()),
            active_subscribers: AtomicUsize::new(0),
            hits: AtomicU64::new(0),
            misses: AtomicU64::new(0),
            evictions: AtomicU64::new(0),
        }
    }

    /// Register one active monitor subscriber and return its RAII retirement guard.
    pub(crate) fn register_subscriber(self: &Arc<Self>) -> SubscriberGuard {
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

    /// Purge every cached entry immediately and return all physical leases to [`ByteBudget`].
    pub(crate) fn clear(&self) {
        let evicted = self.lock_state().clear();
        if evicted > 0 {
            self.evictions.fetch_add(evicted, Ordering::Relaxed);
        }
    }

    /// Evict all cached entries whose `policy_generation` differs from `current_policy_generation`.
    pub(crate) fn invalidate_for_policy_generation(&self, current_policy_generation: i64) {
        let mut guard = self.lock_state();
        let state = &mut *guard;
        if state.entries.is_empty() {
            state.highest_policy_generation = state
                .highest_policy_generation
                .max(current_policy_generation);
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
        state.highest_policy_generation = state
            .highest_policy_generation
            .max(current_policy_generation);
        if evicted > 0 {
            self.evictions.fetch_add(evicted, Ordering::Relaxed);
        }
    }

    /// Look up a valid cached body or encode once outside the cache lock and admit into the cache.
    ///
    /// Never caches while `active_subscribers == 0` (P06.18). Fails closed with `OutOfMemory` if
    /// the host [`ByteBudget`] cannot admit the encoded body.
    pub(crate) fn get_or_encode<E>(
        &self,
        key: SharedWsBodyKey,
        encode: impl FnOnce() -> Result<String, E>,
    ) -> Result<StdResult<Arc<CachedWsBody>>, E> {
        let now = Instant::now();
        if self.active_subscribers.load(Ordering::Acquire) > 0 {
            let mut state = self.lock_state();
            if key.policy_generation > state.highest_policy_generation {
                let evicted = state.clear();
                if evicted > 0 {
                    self.evictions.fetch_add(evicted, Ordering::Relaxed);
                }
                state.highest_policy_generation = key.policy_generation;
            }
            let expired = state.evict_expired(now, self.ttl);
            if expired > 0 {
                self.evictions.fetch_add(expired, Ordering::Relaxed);
            }
            if let Some(entry) = state.entries.get(&key) {
                self.hits.fetch_add(1, Ordering::Relaxed);
                return Ok(Ok(Arc::clone(&entry.body)));
            }
        }

        // Encode outside the cache lock so slow serialization never blocks other subscribers.
        self.misses.fetch_add(1, Ordering::Relaxed);
        let raw = encode()?;
        let charge = match entry_charge_bytes(raw.len()) {
            Some(bytes) => bytes,
            None => return Ok(Err(StdErrorKind::OutOfMemory.into())),
        };
        let Some(lease) = self.budget.reserve(charge) else {
            // Reclaim cache headroom once before rejecting admission.
            self.clear();
            let Some(retry_lease) = self.budget.reserve(charge) else {
                return Ok(Err(StdErrorKind::OutOfMemory.into()));
            };
            let body = Arc::new(CachedWsBody {
                json: Arc::from(raw),
                _lease: retry_lease,
            });
            return Ok(Ok(body));
        };
        let body = Arc::new(CachedWsBody {
            json: Arc::from(raw),
            _lease: lease,
        });

        // Do not retain entries when no subscribers are active or when the entry exceeds cache cap.
        if self.active_subscribers.load(Ordering::Acquire) == 0
            || charge > self.max_entry_bytes
            || charge > self.max_bytes
        {
            return Ok(Ok(body));
        }

        let mut state = self.lock_state();
        if key.policy_generation < state.highest_policy_generation {
            return Ok(Ok(body));
        }
        if key.policy_generation > state.highest_policy_generation {
            let evicted = state.clear();
            if evicted > 0 {
                self.evictions.fetch_add(evicted, Ordering::Relaxed);
            }
            state.highest_policy_generation = key.policy_generation;
        }
        let expired = state.evict_expired(now, self.ttl);
        if expired > 0 {
            self.evictions.fetch_add(expired, Ordering::Relaxed);
        }
        if let Some(existing) = state.entries.get(&key) {
            // Concurrent writer won the race; share the already-admitted body and drop duplicate.
            return Ok(Ok(Arc::clone(&existing.body)));
        }
        let mut evicted = 0u64;
        while (state.entries.len() >= self.max_entries
            || state.retained_bytes.saturating_add(charge) > self.max_bytes)
            && state.evict_oldest()
        {
            evicted += 1;
        }
        if evicted > 0 {
            self.evictions.fetch_add(evicted, Ordering::Relaxed);
        }
        if state.entries.len() < self.max_entries
            && state.retained_bytes.saturating_add(charge) <= self.max_bytes
        {
            state.retained_bytes = state.retained_bytes.saturating_add(charge);
            state.entries.insert(
                key,
                CacheEntry {
                    body: Arc::clone(&body),
                    inserted_at: now,
                    bytes: charge,
                },
            );
            state.order.push_back(key);
        }
        Ok(Ok(body))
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

/// Exact physical heap charge for one `Arc<CachedWsBody>` + `Arc<str>` + map bookkeeping.
fn entry_charge_bytes(json_len: usize) -> Option<usize> {
    json_len
        .checked_add(size_of::<CachedWsBody>())?
        .checked_add(size_of::<SharedWsBodyKey>())?
        .checked_add(size_of::<CacheEntry>())?
        .checked_add(64)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::error::Error;

    fn sample_key(proj: u8, policy_gen: i64, version: u64) -> SharedWsBodyKey {
        SharedWsBodyKey {
            cache_projection_key: [proj; 32],
            policy_generation: policy_gen,
            activation_generation: 1,
            device_id: 7,
            base_version: None,
            version,
            format_version: 1,
        }
    }

    /// 128 subscribers with identical effective permission projection serialize once and reuse 127 times;
    /// policy change and zero-subscriber retirement immediately release every physical byte.
    #[test]
    fn shared_body_cache_shares_across_128_subscribers_and_reclaims_on_policy_or_idle(
    ) -> Result<(), Box<dyn Error>> {
        let budget = ByteBudget::try_new(1024 * 1024)?;
        let baseline = budget.used_bytes();
        let cache = Arc::new(SharedWsBodyCache::new(budget.clone(), 256 * 1024));

        // 0 subscribers: must never retain cached entries after caller drops the body.
        let uncached = cache
            .get_or_encode::<()>(sample_key(1, 1, 10), || Ok("{\"v\":10}".into()))
            .map_err(|_| "encode")??;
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
                .get_or_encode::<()>(key, || {
                    encode_calls += 1;
                    Ok("{\"activation_generation\":\"1\",\"version\":\"10\"}".into())
                })
                .map_err(|_| "encode")??;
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
            .get_or_encode::<()>(sample_key(2, 1, 10), || {
                encode_calls += 1;
                Ok("{\"restricted\":true}".into())
            })
            .map_err(|_| "encode")??;
        assert_eq!(other.as_str(), "{\"restricted\":true}");
        assert_eq!(encode_calls, 2);
        assert_eq!(cache.stats().entries, 2);
        drop(other);

        // Policy generation advance immediately invalidates all old-generation entries.
        cache.invalidate_for_policy_generation(2);
        assert_eq!(cache.stats().entries, 0);
        assert_eq!(budget.used_bytes(), baseline);

        // Re-populate under policy_gen=2, then drop all 128 subscribers -> immediate full reclaim.
        let body = cache
            .get_or_encode::<()>(sample_key(1, 2, 11), || Ok("{\"v\":11}".into()))
            .map_err(|_| "encode")??;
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
