//! Runtime log level control (global + per-channel) with TTL-based overrides.
//!
//! ## Goals
//! - **Hot path safe**: lock-free fast reads for effective levels.
//! - **Operational safety**: TTL required/bounded; automatic rollback on expiry.
//! - **Driver propagation**: best-effort sink to push effective levels to `cdylib` drivers.

use crate::log::{driver::HostBridge, host, plugin::HostBridge as PluginHostBridge};
use chrono::Utc;
use dashmap::DashMap;
use ng_gateway_domain::{
    domain::system_settings::{LogLevel, TtlRange},
    error::{NGError, NGResult},
    ports::logging::{ActiveLogOverride, LogOverrideScope, LogScopeState, ScopedLogging},
    settings::LoggingControl,
};
use parking_lot::{Mutex, RwLock};
use serde::{Deserialize, Serialize};
use std::{
    sync::{
        atomic::{AtomicU64, AtomicU8, Ordering},
        Arc, Weak,
    },
    time::Duration,
};
use tokio::time;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

/// A single override lease.
#[derive(Debug, Clone)]
pub struct LogOverrideLease {
    pub id: Uuid,
    pub scope: LogOverrideScope,
    pub level: LogLevel,
    /// TTL in ms used when creating this lease. Exposed to API for countdown progress.
    pub ttl_ms: u64,
    pub expires_at_ms: i64,
}

/// Best-effort sink for observing effective level changes.
///
/// This lets the host propagate the effective level to `cdylib` drivers via
/// `ng_driver_set_max_level` (including when TTL expiry changes levels).
pub trait LogOverrideChangeSink: Send + Sync + 'static {
    fn on_effective_level_change(&self, scope: LogOverrideScope, level: LogLevel);
}

/// An override observer belongs to one run and can never receive a later run's policy changes.
pub struct SinkRegistration {
    manager: Arc<LogOverrideManager>,
    sink: Arc<dyn LogOverrideChangeSink>,
}
impl SinkRegistration {
    pub fn install(
        manager: Arc<LogOverrideManager>,
        sink: Arc<dyn LogOverrideChangeSink>,
    ) -> NGResult<Self> {
        {
            let mut current = manager.change_sink.lock();
            if current.as_ref().is_some_and(|old| old.strong_count() != 0) {
                return Err(NGError::InvalidStateError(
                    "log override sink is already installed".into(),
                ));
            }
            *current = Some(Arc::downgrade(&sink));
        }
        Ok(Self { manager, sink })
    }
}
impl Drop for SinkRegistration {
    fn drop(&mut self) {
        let mut current = self.manager.change_sink.lock();
        if current
            .as_ref()
            .is_some_and(|old| old.ptr_eq(&Arc::downgrade(&self.sink)))
        {
            current.take();
        }
    }
}

/// Log runtime settings for TTL control and driver ingest capacity.
#[derive(Debug, Clone, Copy, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct LogControlSettings {
    /// Default TTL for all override scopes in milliseconds.
    pub override_default_ttl_ms: u64,
    /// Minimum allowed TTL (ms) to avoid abusive rapid toggling.
    pub override_min_ttl_ms: u64,
    /// Maximum allowed TTL (ms) to avoid "permanent debug".
    pub override_max_ttl_ms: u64,
    /// Cleanup tick interval (ms) for expiring leases.
    pub override_cleanup_interval_ms: u64,
    /// Unified `cdylib -> host` ingest queue capacity (driver + plugin).
    ///
    /// This is a bounded queue at the FFI boundary; when it fills up, the oldest items are dropped
    /// to ensure new logs can still enter.
    pub ingest_queue_capacity: usize,
}

impl Default for LogControlSettings {
    fn default() -> Self {
        Self {
            override_default_ttl_ms: 5 * 60 * 1000,
            override_min_ttl_ms: 10 * 1000,
            override_max_ttl_ms: 30 * 60 * 1000,
            override_cleanup_interval_ms: 5_000,
            ingest_queue_capacity: 10_000,
        }
    }
}

impl From<LoggingControl> for LogControlSettings {
    fn from(v: LoggingControl) -> Self {
        Self {
            override_default_ttl_ms: v.override_default_ttl_ms,
            override_min_ttl_ms: v.override_min_ttl_ms,
            override_max_ttl_ms: v.override_max_ttl_ms,
            override_cleanup_interval_ms: v.override_cleanup_interval_ms,
            ingest_queue_capacity: v.ingest_queue_capacity,
        }
    }
}

impl LogControlSettings {
    pub fn clamp_override_ttl_ms(&self, ttl_ms: u64) -> u64 {
        let min = self.override_min_ttl_ms.max(1);
        let max = self.override_max_ttl_ms.max(min);
        ttl_ms.clamp(min, max)
    }

    pub fn validate_override_ttl_ms(&self, ttl_ms: u64) -> NGResult<()> {
        let min = self.override_min_ttl_ms.max(1);
        let max = self.override_max_ttl_ms.max(min);
        if ttl_ms < min || ttl_ms > max {
            return Err(NGError::from(format!(
                "Invalid ttlMs: must be within [{min}, {max}] ms"
            )));
        }
        Ok(())
    }
}

/// Runtime log override manager.
///
/// - `base_level`: baseline max level (non-lease), typically controlled by host logger.
/// - `leases`: temporary overrides with TTL.
/// - `global_level` / `channel_levels`: cached effective levels for fast reads.
pub struct LogOverrideManager {
    change_sink: Mutex<Option<Weak<dyn LogOverrideChangeSink>>>,
    base_level: AtomicU8,
    global_level: AtomicU8,
    channel_levels: DashMap<i32, u8>,
    app_levels: DashMap<i32, u8>,
    leases: DashMap<Uuid, LogOverrideLease>,

    cleanup_interval_ms: AtomicU64,
}

impl LogOverrideManager {
    fn notify_change(&self, scope: LogOverrideScope, level: u8) {
        let sink = self.change_sink.lock().as_ref().and_then(Weak::upgrade);
        if let Some(sink) = sink {
            sink.on_effective_level_change(scope, LogLevel::from(level));
        }
    }

    pub fn new(settings: &LogControlSettings) -> Self {
        let base: u8 = LogLevel::Info.into();
        Self {
            base_level: AtomicU8::new(base),
            global_level: AtomicU8::new(base),
            change_sink: Mutex::new(None),
            channel_levels: DashMap::new(),
            app_levels: DashMap::new(),
            leases: DashMap::new(),
            cleanup_interval_ms: AtomicU64::new(settings.override_cleanup_interval_ms),
        }
    }

    pub fn update_settings(&self, settings: &LogControlSettings) {
        self.cleanup_interval_ms
            .store(settings.override_cleanup_interval_ms, Ordering::Relaxed);
    }

    /// Clear all active leases (best-effort).
    pub fn clear_all(&self) {
        self.leases.clear();
        self.channel_levels.clear();
        self.app_levels.clear();
        self.recompute_global();
    }

    /// Set baseline max level (non-lease).
    pub fn set_base_level(&self, level: LogLevel) {
        self.base_level.store(level.into(), Ordering::Relaxed);
        self.recompute_global();
        self.recompute_all_channels();
        self.recompute_all_apps();
    }

    /// Effective global max level.
    pub fn effective_global_level(&self) -> LogLevel {
        LogLevel::from(self.global_level.load(Ordering::Relaxed))
    }

    /// Effective max level for a channel (fallback to global).
    pub fn effective_channel_level(&self, channel_id: i32) -> LogLevel {
        if let Some(v) = self.channel_levels.get(&channel_id) {
            return LogLevel::from(*v);
        }
        self.effective_global_level()
    }

    /// Effective max level for an app (fallback to global).
    pub fn effective_app_level(&self, app_id: i32) -> LogLevel {
        if let Some(v) = self.app_levels.get(&app_id) {
            return LogLevel::from(*v);
        }
        self.effective_global_level()
    }

    /// Set a temporary override for a scope.
    ///
    /// Semantics: **replace** all existing leases for the same scope, then create a new lease.
    pub fn set_temporary_override(
        &self,
        scope: LogOverrideScope,
        level: LogLevel,
        ttl_ms: u64,
    ) -> LogOverrideLease {
        // Remove existing leases for this scope to keep behavior deterministic for UI.
        let to_remove: Vec<Uuid> = self
            .leases
            .iter()
            .filter(|e| e.scope == scope)
            .map(|e| *e.key())
            .collect();
        for id in to_remove {
            let _ = self.leases.remove(&id);
        }

        let now = Utc::now().timestamp_millis();
        let expires_at_ms = now + ttl_ms as i64;
        let id = Uuid::new_v4();
        let lease = LogOverrideLease {
            id,
            scope,
            level,
            ttl_ms,
            expires_at_ms,
        };
        self.leases.insert(id, lease.clone());
        self.recompute_scope(scope);
        lease
    }

    /// Clear all overrides for a scope.
    pub fn clear_scope(&self, scope: LogOverrideScope) {
        let to_remove: Vec<Uuid> = self
            .leases
            .iter()
            .filter(|e| e.scope == scope)
            .map(|e| *e.key())
            .collect();
        for id in to_remove {
            let _ = self.leases.remove(&id);
        }
        self.recompute_scope(scope);
    }

    /// Get the active lease for a scope (if any). If multiple exist, returns the one with max
    /// level then max expiry.
    pub fn active_scope_lease(&self, scope: LogOverrideScope) -> Option<LogOverrideLease> {
        let mut best: Option<LogOverrideLease> = None;
        for e in self.leases.iter() {
            if e.scope != scope {
                continue;
            }
            let cand = e.value().clone();
            best = match best {
                None => Some(cand),
                Some(prev) => {
                    if cand.level > prev.level
                        || (cand.level == prev.level && cand.expires_at_ms > prev.expires_at_ms)
                    {
                        Some(cand)
                    } else {
                        Some(prev)
                    }
                }
            };
        }
        best
    }

    /// Drive lease expiry in the application's registered log owner until its explicit stop.
    pub(super) async fn expire(&self, token: CancellationToken) {
        loop {
            let interval =
                Duration::from_millis(self.cleanup_interval_ms.load(Ordering::Relaxed).max(200));
            tokio::select! {
                biased;
                _ = token.cancelled() => return,
                _ = time::sleep(interval) => self.cleanup_expired(),
            }
        }
    }

    fn cleanup_expired(&self) {
        let now = Utc::now().timestamp_millis();
        let ids: Vec<Uuid> = self
            .leases
            .iter()
            .filter(|e| e.expires_at_ms <= now)
            .map(|e| *e.key())
            .collect();

        let mut changed: Vec<LogOverrideScope> = Vec::new();
        for id in ids {
            if let Some((_, lease)) = self.leases.remove(&id) {
                changed.push(lease.scope);
            }
        }
        for scope in changed {
            self.recompute_scope(scope);
        }
    }

    fn recompute_scope(&self, scope: LogOverrideScope) {
        match scope {
            LogOverrideScope::Global => self.recompute_global(),
            LogOverrideScope::Channel(id) => self.recompute_channel(id),
            LogOverrideScope::App(id) => self.recompute_app(id),
        }
    }

    fn recompute_global(&self) {
        let old = self.global_level.load(Ordering::Relaxed);
        let base = self.base_level.load(Ordering::Relaxed);
        let mut max = base;
        for e in self.leases.iter() {
            if matches!(e.scope, LogOverrideScope::Global) {
                max = max.max(u8::from(e.level));
            }
        }
        self.global_level.store(max, Ordering::Relaxed);
        if max != old {
            self.notify_change(LogOverrideScope::Global, max);
        }
    }

    fn recompute_channel(&self, channel_id: i32) {
        let old: u8 = self.effective_channel_level(channel_id).into();

        // Semantics: channel override **overrides** global level for this channel
        // (it can both raise and lower verbosity). If no lease exists, fall back to global.
        let global: u8 = self.global_level.load(Ordering::Relaxed);
        let mut chosen: Option<u8> = None;
        for e in self.leases.iter() {
            if matches!(e.scope, LogOverrideScope::Channel(id) if id == channel_id) {
                let v = u8::from(e.level);
                chosen = Some(chosen.map_or(v, |prev| prev.max(v)));
            }
        }

        let new = chosen.unwrap_or(global);
        if new == global {
            self.channel_levels.remove(&channel_id);
        } else {
            self.channel_levels.insert(channel_id, new);
        }

        if new != old {
            self.notify_change(LogOverrideScope::Channel(channel_id), new);
        }
    }

    fn recompute_app(&self, app_id: i32) {
        let old: u8 = self.effective_app_level(app_id).into();

        // Semantics: app override **overrides** global level for this app
        // (it can both raise and lower verbosity). If no lease exists, fall back to global.
        let global: u8 = self.global_level.load(Ordering::Relaxed);
        let mut chosen: Option<u8> = None;
        for e in self.leases.iter() {
            if matches!(e.scope, LogOverrideScope::App(id) if id == app_id) {
                let v = u8::from(e.level);
                chosen = Some(chosen.map_or(v, |prev| prev.max(v)));
            }
        }

        let new = chosen.unwrap_or(global);
        if new == global {
            self.app_levels.remove(&app_id);
        } else {
            self.app_levels.insert(app_id, new);
        }

        if new != old {
            self.notify_change(LogOverrideScope::App(app_id), new);
        }
    }

    fn recompute_all_channels(&self) {
        let channel_ids: Vec<i32> = self
            .leases
            .iter()
            .filter_map(|e| match e.scope {
                LogOverrideScope::Channel(id) => Some(id),
                _ => None,
            })
            .collect();
        for id in channel_ids {
            self.recompute_channel(id);
        }
    }

    fn recompute_all_apps(&self) {
        let app_ids: Vec<i32> = self
            .leases
            .iter()
            .filter_map(|e| match e.scope {
                LogOverrideScope::App(id) => Some(id),
                _ => None,
            })
            .collect();
        for id in app_ids {
            self.recompute_app(id);
        }
    }
}

/// Override settings and both native ingest queues for a single installed run.
pub struct LogControlRuntime {
    pub(super) driver: Arc<HostBridge>,
    pub(super) plugin: Arc<PluginHostBridge>,
    settings: RwLock<LogControlSettings>,
    overrides: Arc<LogOverrideManager>,
}

/// Current tracing generation for process-level diagnostics.
pub fn global() -> Option<Arc<LogControlRuntime>> {
    host::current_control()
}

impl LogControlRuntime {
    /// Install isolated control and callback owners for one application run.
    pub fn new(settings: LogControlSettings) -> Arc<Self> {
        let driver = Arc::new(HostBridge::default());
        let plugin = Arc::new(PluginHostBridge::default());
        driver.set_capacity(settings.ingest_queue_capacity);
        plugin.set_capacity(settings.ingest_queue_capacity);
        Arc::new(Self {
            overrides: Arc::new(LogOverrideManager::new(&settings)),
            settings: RwLock::new(settings),
            driver,
            plugin,
        })
    }
    pub fn settings(&self) -> LogControlSettings {
        *self.settings.read()
    }

    pub fn overrides(&self) -> Arc<LogOverrideManager> {
        Arc::clone(&self.overrides)
    }

    pub fn apply_settings(&self, new_settings: LogControlSettings) {
        self.driver.set_capacity(new_settings.ingest_queue_capacity);
        self.plugin.set_capacity(new_settings.ingest_queue_capacity);
        *self.settings.write() = new_settings;
        self.overrides.update_settings(&new_settings);
    }
}

impl ScopedLogging for LogControlRuntime {
    fn scope_state(&self, scope: LogOverrideScope) -> LogScopeState {
        let effective = match scope {
            LogOverrideScope::Global => self.overrides.effective_global_level(),
            LogOverrideScope::Channel(id) => self.overrides.effective_channel_level(id),
            LogOverrideScope::App(id) => self.overrides.effective_app_level(id),
        };
        let active_override =
            self.overrides
                .active_scope_lease(scope)
                .map(|lease| ActiveLogOverride {
                    level: lease.level,
                    ttl_ms: lease.ttl_ms,
                    expires_at_ms: lease.expires_at_ms,
                });
        let settings = self.settings();
        LogScopeState {
            effective,
            active_override,
            ttl: TtlRange {
                min_ms: settings.override_min_ttl_ms,
                max_ms: settings.override_max_ttl_ms,
                default_ms: settings.override_default_ttl_ms,
            },
        }
    }

    fn set_override(
        &self,
        scope: LogOverrideScope,
        level: LogLevel,
        ttl_ms: Option<u64>,
    ) -> NGResult<()> {
        let settings = self.settings();
        let ttl_ms = ttl_ms.unwrap_or(settings.override_default_ttl_ms);
        settings.validate_override_ttl_ms(ttl_ms)?;
        self.overrides.set_temporary_override(scope, level, ttl_ms);
        Ok(())
    }

    fn clear_override(&self, scope: LogOverrideScope) {
        self.overrides.clear_scope(scope);
    }
}
