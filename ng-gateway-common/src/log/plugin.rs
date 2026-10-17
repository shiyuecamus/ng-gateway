//! Plugin -> host log bridge (host side).
//!
//! This module implements the host-side log sink for dynamically loaded `cdylib` northward
//! plugins:
//! - FFI callback functions that **only copy + enqueue** (never block)
//! - A background ingest loop that parses JSON/JSONL and re-emits as host `tracing` events
//!
//! # Notes
//! - Unlike drivers, a northward plugin library may serve multiple app instances.
//!   Therefore we rely on `app_id` propagated through spans by the plugin-side bridge.
//! - Queue capacity is governed by unified `logging.control.ingest_queue_capacity`.

use crate::log::control;
use dashmap::DashMap;
use ng_gateway_sdk::log::{fields as log_fields, LogSink};
use once_cell::sync::OnceCell;
use serde::Deserialize;
use serde_json::{Map, Value};
use std::{
    collections::VecDeque,
    ffi::c_void,
    slice,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex,
    },
};
use tokio::sync::Notify;
use tracing::{Instrument, Span};

/// Host-side sink handle that keeps the callback context alive.
pub struct HostPluginLogSinkHandle {
    ctx: Box<HostPluginSinkContext>,
}

impl HostPluginLogSinkHandle {
    pub fn sink(&self) -> LogSink {
        LogSink {
            user_data: (&*self.ctx) as *const HostPluginSinkContext as *mut c_void,
            emit_json: host_emit_json,
            emit_batch_json: Some(host_emit_batch_json),
            flush: None,
        }
    }
}

#[derive(Clone)]
struct HostPluginSinkContext {
    plugin_id: i32,
    /// Immutable type verified before this context is exposed to the native image.
    plugin_type: Arc<str>,
    /// Cached spans keyed by app id (and a sentinel for no-app events).
    span_cache: Arc<DashMap<i32, Span>>,
}

struct HostIngestItem {
    ctx: HostPluginSinkContext,
    bytes: Vec<u8>,
}

struct HostBridge {
    queue: Mutex<VecDeque<HostIngestItem>>,
    notify: Notify,
    started: AtomicBool,
}

static HOST_BRIDGE: OnceCell<Arc<HostBridge>> = OnceCell::new();

#[inline]
fn current_queue_capacity() -> usize {
    control::global()
        .map(|rt| rt.settings().ingest_queue_capacity)
        .unwrap_or(10_000)
        .max(1)
}

fn host_bridge() -> Arc<HostBridge> {
    HOST_BRIDGE
        .get_or_init(|| {
            Arc::new(HostBridge {
                queue: Mutex::new(VecDeque::new()),
                notify: Notify::new(),
                started: AtomicBool::new(false),
            })
        })
        .clone()
}

/// Ensure the host ingest loop is started (idempotent).
///
/// # Important
/// Must be called from within a Tokio runtime context.
pub fn ensure_ingest_started() {
    let bridge = host_bridge();
    if bridge.started.swap(true, Ordering::SeqCst) {
        return;
    }
    let b = Arc::clone(&bridge);
    tokio::spawn(async move { host_ingest_loop(b).await }.in_current_span());
}

/// Create a host log sink handle for a specific plugin library.
pub fn create_sink(plugin_id: i32, plugin_type: String) -> HostPluginLogSinkHandle {
    let _ = host_bridge();
    HostPluginLogSinkHandle {
        ctx: Box::new(HostPluginSinkContext {
            plugin_id,
            plugin_type: Arc::from(plugin_type),
            span_cache: Arc::new(DashMap::new()),
        }),
    }
}

extern "C" fn host_emit_json(user_data: *mut c_void, ptr: *const u8, len: usize) {
    host_enqueue(user_data, ptr, len);
}

extern "C" fn host_emit_batch_json(user_data: *mut c_void, ptr: *const u8, len: usize) {
    host_enqueue(user_data, ptr, len);
}

fn host_enqueue(user_data: *mut c_void, ptr: *const u8, len: usize) {
    if user_data.is_null() || ptr.is_null() || len == 0 {
        return;
    }
    let ctx = unsafe { &*(user_data as *const HostPluginSinkContext) };
    let bytes = unsafe { slice::from_raw_parts(ptr, len) };

    let mut payload = Vec::with_capacity(len.min(1024 * 1024));
    payload.extend_from_slice(bytes);

    let cap = current_queue_capacity();
    let bridge = host_bridge();
    let mut q = bridge.queue.lock().unwrap_or_else(|e| e.into_inner());
    q.push_back(HostIngestItem {
        ctx: ctx.clone(),
        bytes: payload,
    });
    while q.len() > cap {
        q.pop_front();
    }
    drop(q);
    bridge.notify.notify_one();
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
struct HostWireSpan {
    #[allow(unused)]
    name: String,
    #[serde(default)]
    app_id: Option<i32>,
    #[serde(default)]
    fields: Map<String, Value>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct HostWireEvent {
    #[allow(unused)]
    ts: i64,
    level_u8: u8,
    target: String,
    message: String,
    #[serde(default)]
    fields: Map<String, Value>,
    #[serde(default)]
    span: Option<HostWireSpan>,
}

async fn host_ingest_loop(bridge: Arc<HostBridge>) {
    loop {
        bridge.notify.notified().await;

        let mut items: Vec<HostIngestItem> = Vec::new();
        {
            let mut q = bridge.queue.lock().unwrap_or_else(|e| e.into_inner());
            while let Some(it) = q.pop_front() {
                items.push(it);
                if items.len() >= 1024 {
                    break;
                }
            }
        }

        for item in items.into_iter() {
            ingest_one_payload(&item.ctx, &item.bytes);
        }
    }
}

fn ingest_one_payload(ctx: &HostPluginSinkContext, bytes: &[u8]) {
    for mut line in bytes.split(|&b| b == b'\n') {
        if line.is_empty() {
            continue;
        }
        if let Some(b'\r') = line.last() {
            line = &line[..line.len().saturating_sub(1)];
        }
        if line.is_empty() {
            continue;
        }
        let Ok(ev) = serde_json::from_slice::<HostWireEvent>(line) else {
            continue;
        };
        reemit_as_tracing(ctx, ev);
    }
}

fn reemit_as_tracing(ctx: &HostPluginSinkContext, ev: HostWireEvent) {
    let Some(level) = parse_level_u8(ev.level_u8) else {
        return;
    };

    // Resolve app attribution (best-effort):
    // 1) explicit `span.app_id` (preferred)
    // 2) `app_id` recorded into span fields
    // 3) `app_id` recorded into event fields (some callers log it on the event, not span)
    let app_id = ev
        .span
        .as_ref()
        .and_then(|s| {
            s.app_id
                .or(log_fields::map_i32(&s.fields, log_fields::APP_ID))
        })
        .or(log_fields::map_i32(&ev.fields, log_fields::APP_ID));

    // Use a sentinel key to avoid span allocation for no-app events.
    const NO_APP_KEY: i32 = i32::MIN;
    let key = app_id.unwrap_or(NO_APP_KEY);

    let span = ctx
        .span_cache
        .get(&key)
        .map(|s| s.clone())
        .unwrap_or_else(|| {
            let pt_str: &str = &ctx.plugin_type;
            let span = if key == NO_APP_KEY {
                tracing::info_span!(
                    log_fields::SPAN_PLUGIN_LOG,
                    source = log_fields::SOURCE_PLUGIN,
                    plugin_id = ctx.plugin_id,
                    plugin_type = pt_str
                )
            } else {
                tracing::info_span!(
                    log_fields::SPAN_PLUGIN_LOG,
                    source = log_fields::SOURCE_PLUGIN,
                    plugin_id = ctx.plugin_id,
                    plugin_type = pt_str,
                    // Use i64 so downstream span visitors can capture reliably.
                    app_id = i64::from(key)
                )
            };
            ctx.span_cache.insert(key, span.clone());
            span
        });

    let _enter = span.enter();
    emit_plugin_event(level, &ev, ctx);
}

fn emit_plugin_event(level: tracing::Level, ev: &HostWireEvent, ctx: &HostPluginSinkContext) {
    match level {
        tracing::Level::ERROR => tracing::error!(
            target: log_fields::TARGET_PLUGIN,
            source = log_fields::SOURCE_PLUGIN,
            plugin_id = ctx.plugin_id,
            plugin_target = %ev.target,
            plugin_fields = ?ev.fields,
            "{}",
            ev.message
        ),
        tracing::Level::WARN => tracing::warn!(
            target: log_fields::TARGET_PLUGIN,
            source = log_fields::SOURCE_PLUGIN,
            plugin_id = ctx.plugin_id,
            plugin_target = %ev.target,
            plugin_fields = ?ev.fields,
            "{}",
            ev.message
        ),
        tracing::Level::INFO => tracing::info!(
            target: log_fields::TARGET_PLUGIN,
            source = log_fields::SOURCE_PLUGIN,
            plugin_id = ctx.plugin_id,
            plugin_target = %ev.target,
            plugin_fields = ?ev.fields,
            "{}",
            ev.message
        ),
        tracing::Level::DEBUG => tracing::debug!(
            target: log_fields::TARGET_PLUGIN,
            source = log_fields::SOURCE_PLUGIN,
            plugin_id = ctx.plugin_id,
            plugin_target = %ev.target,
            plugin_fields = ?ev.fields,
            "{}",
            ev.message
        ),
        tracing::Level::TRACE => tracing::trace!(
            target: log_fields::TARGET_PLUGIN,
            source = log_fields::SOURCE_PLUGIN,
            plugin_id = ctx.plugin_id,
            plugin_target = %ev.target,
            plugin_fields = ?ev.fields,
            "{}",
            ev.message
        ),
    }
}

#[inline]
fn parse_level_u8(v: u8) -> Option<tracing::Level> {
    match v {
        0 => Some(tracing::Level::ERROR),
        1 => Some(tracing::Level::WARN),
        2 => Some(tracing::Level::INFO),
        3 => Some(tracing::Level::DEBUG),
        4 => Some(tracing::Level::TRACE),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::HostWireEvent;

    #[test]
    fn plugin_log_rejects_legacy_string_level() {
        let old = r#"{"ts":1,"level":"INFO","target":"plugin","message":"old"}"#;
        let mixed = r#"{"ts":1,"level":"INFO","levelU8":2,"target":"plugin","message":"old"}"#;
        assert!(serde_json::from_str::<HostWireEvent>(old).is_err());
        assert!(serde_json::from_str::<HostWireEvent>(mixed).is_err());
    }
}
