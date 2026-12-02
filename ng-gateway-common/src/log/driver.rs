//! Driver -> host log bridge (host side).
//!
//! This module implements the host-side log sink for dynamically loaded `cdylib` drivers:
//! - FFI callbacks admit the payload before copying it into the host queue
//! - A background ingest loop that parses JSON/JSONL and re-emits as host `tracing` events
//!
//! # Why this lives in `ng-gateway-common::log`
//! Driver logs are part of the gateway's single authoritative logging system:
//! they must go through the same console/file pipeline as host logs.

use super::{control, ingress::Ingress};
use dashmap::DashMap;
use ng_gateway_runtime::{admission::ByteBudget, allocation::Buffer};
use ng_gateway_sdk::{ffi::abi::NgLogSink, log::fields as log_fields};
use serde::Deserialize;
use serde_json::{Map, Value};
use std::{
    ffi::c_void,
    num::NonZeroUsize,
    slice,
    sync::{Arc, OnceLock},
};
use tokio::runtime::Handle;
use tracing::Span;

/// Host-side sink handle that keeps the callback context alive.
pub struct HostLogSinkHandle {
    ctx: Arc<HostSinkContext>,
}

impl HostLogSinkHandle {
    fn new(
        driver_id: i32,
        driver_type: String,
        original: &ByteBudget,
        bridge: Arc<HostBridge>,
    ) -> Self {
        Self {
            ctx: Arc::new(HostSinkContext {
                original: original.clone(),
                bridge,
                source: HostLogSource {
                    driver_id,
                    driver_type: Arc::from(driver_type),
                    span_cache: Arc::new(DashMap::new()),
                },
            }),
        }
    }

    /// Build a `LogSink` struct to register into a driver.
    pub fn sink(&self) -> NgLogSink {
        NgLogSink {
            // NativeImageRegistry retains this Arc while the image may invoke the callback.
            user_data: Arc::as_ptr(&self.ctx).cast_mut().cast(),
            emit_json: Some(host_emit),
            emit_batch_json: Some(host_emit),
        }
    }
}

struct HostSinkContext {
    original: ByteBudget,
    bridge: Arc<HostBridge>,
    source: HostLogSource,
}

#[derive(Clone)]
struct HostLogSource {
    driver_id: i32,
    /// Immutable type verified before this context is exposed to the native image.
    driver_type: Arc<str>,
    /// Cached spans keyed by channel id (and a sentinel for no-channel events).
    span_cache: Arc<DashMap<i32, Span>>,
}

pub(super) struct HostIngestItem {
    ctx: HostLogSource,
    bytes: Buffer<u8>,
}

pub(super) type HostBridge = Ingress<HostIngestItem>;

static HOST_BRIDGE: OnceLock<Arc<HostBridge>> = OnceLock::new();

/// Resolve current driver ingest queue capacity from runtime settings.
///
/// # Semantics
/// - If log-control runtime is not initialized, falls back to a safe default.
/// - Always returns a value >= 1.
fn current_queue_capacity() -> NonZeroUsize {
    let capacity = control::global().map_or(10_000, |rt| rt.settings().ingest_queue_capacity);
    NonZeroUsize::new(capacity).unwrap_or(NonZeroUsize::MIN)
}

pub(super) fn host_bridge() -> Arc<HostBridge> {
    Arc::clone(HOST_BRIDGE.get_or_init(|| Arc::new(HostBridge::default())))
}

/// Read cumulative host payload admission failures without starting the ingest bridge.
pub(crate) fn payload_refused_total() -> u64 {
    HOST_BRIDGE
        .get()
        .map_or(0, |bridge| bridge.payload_refused_total())
}

/// Read cumulative FIFO backing admission failures without starting the ingest bridge.
pub(crate) fn queue_refused_total() -> u64 {
    HOST_BRIDGE
        .get()
        .map_or(0, |bridge| bridge.queue_refused_total())
}

/// Start the role worker and prepare its context after the image has been verified.
/// A retired role exposes a valid sink whose callback admission stays closed.
pub fn create_sink(
    driver_id: i32,
    driver_type: String,
    original: &ByteBudget,
    executor: &Handle,
) -> HostLogSinkHandle {
    let bridge = host_bridge();
    bridge.ensure_started(
        executor,
        HostIngestItem::ingest,
        "Driver log ingress worker started",
    );
    HostLogSinkHandle::new(driver_id, driver_type, original, bridge)
}

unsafe extern "C" fn host_emit(user_data: *mut c_void, ptr: *const u8, length: u64) {
    let Ok(len) = usize::try_from(length) else {
        return;
    };
    if user_data.is_null() || ptr.is_null() || len == 0 || len > isize::MAX as usize {
        return;
    }
    // SAFETY: The process owner retains this context, and the plugin keeps its bytes through this call.
    let ctx = unsafe { &*(user_data as *const HostSinkContext) };
    let Some(admission) = ctx.bridge.try_enter() else {
        return;
    };
    let Ok(mut payload) = Buffer::try_with_capacity(&ctx.original, len) else {
        admission.refuse_payload();
        return;
    };
    // SAFETY: The image lends the entire initialized input until this call returns.
    let bytes = unsafe { slice::from_raw_parts(ptr, len) };
    for &byte in bytes {
        if payload.try_push_with(|| byte).is_err() {
            return;
        }
    }

    let _ = admission.enqueue(
        &ctx.original,
        current_queue_capacity(),
        HostIngestItem {
            ctx: ctx.source.clone(),
            bytes: payload,
        },
    );
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
struct HostWireSpan {
    #[serde(rename = "name")]
    _name: String,
    #[serde(default)]
    channel_id: Option<i32>,
    #[serde(default)]
    fields: Map<String, Value>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct HostWireEvent {
    #[serde(rename = "ts")]
    _ts: i64,
    level_u8: u8,
    target: String,
    message: String,
    #[serde(default)]
    fields: Map<String, Value>,
    #[serde(default)]
    span: Option<HostWireSpan>,
}

impl HostIngestItem {
    fn ingest(self) {
        for mut line in self.bytes.split(|&b| b == b'\n') {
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
            reemit_as_tracing(&self.ctx, ev);
        }
    }
}

fn reemit_as_tracing(ctx: &HostLogSource, ev: HostWireEvent) {
    let Some(level) = parse_level_u8(ev.level_u8) else {
        return;
    };
    // Resolve channel attribution (best-effort):
    // 1) explicit `span.channel_id` (preferred)
    // 2) `channel_id` recorded into span fields
    // 3) `channel_id` recorded into event fields (some callers log it on the event, not span)
    let channel_id = ev
        .span
        .as_ref()
        .and_then(|s| {
            s.channel_id
                .or(log_fields::map_i32(&s.fields, log_fields::CHANNEL_ID))
        })
        .or(log_fields::map_i32(&ev.fields, log_fields::CHANNEL_ID));

    // Use a sentinel key to avoid span allocation for no-channel events.
    // Channel ids are expected to be positive; this sentinel is reserved for "no channel".
    const NO_CHANNEL_KEY: i32 = i32::MIN;
    let key = channel_id.unwrap_or(NO_CHANNEL_KEY);

    // Avoid allocating a new span per log event (hot path).
    let span = ctx
        .span_cache
        .get(&key)
        .map(|s| s.clone())
        .unwrap_or_else(|| {
            let dt_str: &str = &ctx.driver_type;

            let span = if key == NO_CHANNEL_KEY {
                tracing::info_span!(
                    log_fields::SPAN_DRIVER_LOG,
                    source = log_fields::SOURCE_DRIVER,
                    driver_id = ctx.driver_id,
                    driver_type = dt_str
                )
            } else {
                tracing::info_span!(
                    log_fields::SPAN_DRIVER_LOG,
                    source = log_fields::SOURCE_DRIVER,
                    driver_id = ctx.driver_id,
                    driver_type = dt_str,
                    // Use i64 so downstream span visitors can capture reliably.
                    channel_id = i64::from(key)
                )
            };
            ctx.span_cache.insert(key, span.clone());
            span
        });
    let _enter = span.enter();
    emit_driver_event(level, &ev, ctx);
}

fn emit_driver_event(level: tracing::Level, ev: &HostWireEvent, ctx: &HostLogSource) {
    // Keep a stable callsite target and attach original driver target as a field.
    // Avoid pre-serializing JSON fields on the hot path; formatting only happens if enabled.
    match level {
        tracing::Level::ERROR => tracing::error!(
            target: log_fields::TARGET_DRIVER,
            source = log_fields::SOURCE_DRIVER,
            driver_id = ctx.driver_id,
            driver_target = %ev.target,
            driver_fields = ?ev.fields,
            "{}",
            ev.message
        ),
        tracing::Level::WARN => tracing::warn!(
            target: log_fields::TARGET_DRIVER,
            source = log_fields::SOURCE_DRIVER,
            driver_id = ctx.driver_id,
            driver_target = %ev.target,
            driver_fields = ?ev.fields,
            "{}",
            ev.message
        ),
        tracing::Level::INFO => tracing::info!(
            target: log_fields::TARGET_DRIVER,
            source = log_fields::SOURCE_DRIVER,
            driver_id = ctx.driver_id,
            driver_target = %ev.target,
            driver_fields = ?ev.fields,
            "{}",
            ev.message
        ),
        tracing::Level::DEBUG => tracing::debug!(
            target: log_fields::TARGET_DRIVER,
            source = log_fields::SOURCE_DRIVER,
            driver_id = ctx.driver_id,
            driver_target = %ev.target,
            driver_fields = ?ev.fields,
            "{}",
            ev.message
        ),
        tracing::Level::TRACE => tracing::trace!(
            target: log_fields::TARGET_DRIVER,
            source = log_fields::SOURCE_DRIVER,
            driver_id = ctx.driver_id,
            driver_target = %ev.target,
            driver_fields = ?ev.fields,
            "{}",
            ev.message
        ),
    }
}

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
    use super::{HostBridge, HostIngestItem, HostLogSinkHandle, HostWireEvent};
    use ng_gateway_runtime::admission::ByteBudget;
    use std::{io, sync::Arc};

    #[test]
    fn refusal_keeps_queued_credit() -> io::Result<()> {
        let original = ByteBudget::try_new(4096)?;
        let baseline = original.used_bytes();
        let bridge = Arc::new(HostBridge::default());
        let owner = HostLogSinkHandle::new(19, "fixture".into(), &original, Arc::clone(&bridge));
        let sink = owner.sink();
        let retained = Box::new(owner);
        assert_eq!(
            Arc::as_ptr(&retained.ctx)
                .cast_mut()
                .cast::<std::ffi::c_void>(),
            sink.user_data
        );
        let event = sink
            .emit_json
            .ok_or_else(|| io::Error::other("missing event callback"))?;
        let batch = sink
            .emit_batch_json
            .ok_or_else(|| io::Error::other("missing batch callback"))?;
        let first = br#"{"ts":1,"levelU8":2,"target":"fixture","message":"first"}"#;
        let second = b"{\"ts\":2,\"levelU8\":2,\"target\":\"fixture\",\"message\":\"second\"}\n";

        let emit = |as_batch: bool, bytes: &[u8]| {
            let callback = if as_batch { batch } else { event };
            // SAFETY: The sink owner and initialized input live through the synchronous call.
            unsafe { callback(sink.user_data, bytes.as_ptr(), bytes.len() as u64) };
        };

        // Leave room for the payload only. Its backing must retire when the FIFO refuses.
        let payload_only = original
            .reserve(original.limit() - original.used_bytes() - first.len())
            .ok_or_else(|| io::Error::other("could not reserve backing fixture credit"))?;
        let held = original.used_bytes();
        emit(false, first);
        assert_eq!(original.used_bytes(), held);
        assert_eq!(bridge.payload_refused_total(), 0);
        assert_eq!(bridge.queue_refused_total(), 1);
        drop(payload_only);

        emit(false, first);
        let backing = bridge.with_test_queue(|queue| queue.backing_bytes());
        assert!(backing > 0);
        assert_eq!(original.used_bytes(), baseline + backing + first.len());
        assert_eq!(bridge.payload_refused_total(), 0);
        let occupied = original
            .reserve(original.limit() - original.used_bytes())
            .ok_or_else(|| io::Error::other("could not occupy remaining original credit"))?;
        emit(true, second);
        assert_eq!(bridge.payload_refused_total(), 1);
        let pending = bridge
            .with_test_queue(|queue| {
                assert_eq!(queue.len(), 1);
                queue.pop_front()
            })
            .ok_or_else(|| io::Error::other("lost oldest log"))?;
        assert_eq!(&*pending.bytes, first);
        assert_eq!(original.used_bytes(), original.limit());
        drop(occupied);
        assert_eq!(original.used_bytes(), baseline + backing + first.len());

        emit(true, second);
        assert_eq!(bridge.payload_refused_total(), 1);
        let recovered = bridge
            .with_test_queue(|queue| {
                assert_eq!(queue.len(), 1);
                queue.pop_front()
            })
            .ok_or_else(|| io::Error::other("missing admitted retry"))?;
        assert_eq!(&*recovered.bytes, second);
        assert_eq!(
            original.used_bytes(),
            baseline + backing + first.len() + second.len()
        );
        drop(pending);
        assert_eq!(original.used_bytes(), baseline + backing + second.len());
        drop(recovered);
        assert_eq!(original.used_bytes(), baseline + backing);

        let occupied = original
            .reserve(original.limit() - original.used_bytes())
            .ok_or_else(|| io::Error::other("could not occupy original credit"))?;
        bridge.set_test_payload_refusals(u64::MAX - 1);
        emit(true, second);
        emit(true, second);
        assert_eq!(bridge.payload_refused_total(), u64::MAX);
        drop(occupied);
        bridge.set_test_payload_refusals(1);
        emit(false, first);
        let occupied = original
            .reserve(original.limit() - original.used_bytes())
            .ok_or_else(|| io::Error::other("could not occupy credit before close"))?;
        bridge.close();
        emit(false, second);
        emit(true, second);
        assert_eq!(bridge.payload_refused_total(), 1);
        assert_eq!(bridge.queue_refused_total(), 1);
        assert_eq!(original.used_bytes(), original.limit());
        let preclose = bridge
            .with_test_queue(|queue| {
                assert_eq!(queue.len(), 1);
                queue.pop_front()
            })
            .ok_or_else(|| io::Error::other("lost admitted payload during close"))?;
        assert_eq!(&*preclose.bytes, first);
        drop((preclose, occupied));
        assert_eq!(original.used_bytes(), baseline + backing);
        drop(retained);
        drop(bridge);
        assert_eq!(original.used_bytes(), baseline);
        Ok(())
    }

    #[tokio::test]
    async fn queued_batches_release_credit() -> io::Result<()> {
        let original = ByteBudget::try_new(4 * 1024 * 1024)?;
        let baseline = original.used_bytes();
        let bridge = Arc::new(HostBridge::default());
        let source = HostLogSinkHandle::new(19, "fixture".into(), &original, Arc::clone(&bridge));
        let payload = br#"{"ts":1,"levelU8":2,"target":"fixture","message":"queued"}"#;
        let batch = 2050;
        let cap = std::num::NonZeroUsize::new(batch).ok_or(io::ErrorKind::InvalidInput)?;
        for _ in 0..batch {
            bridge
                .try_enter()
                .ok_or(io::ErrorKind::BrokenPipe)?
                .enqueue(
                    &original,
                    cap,
                    HostIngestItem {
                        ctx: source.ctx.source.clone(),
                        bytes: super::Buffer::try_new(&original, payload.len(), |i| payload[i])?,
                    },
                )?;
        }
        let backing = bridge.with_test_queue(|queue| queue.backing_bytes());
        assert_eq!(
            original.used_bytes(),
            baseline + backing + batch * payload.len()
        );
        assert!(bridge.ensure_started(
            &tokio::runtime::Handle::current(),
            HostIngestItem::ingest,
            "Driver log ingress worker started"
        ));
        let retired = tokio::time::timeout(std::time::Duration::from_secs(2), async {
            while original.used_bytes() != baseline + backing {
                tokio::task::yield_now().await;
            }
        })
        .await;
        let remaining = bridge.with_test_queue(|queue| queue.len());
        if retired.is_err() {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                format!(
                    "{remaining} queued payloads still retain {} bytes after a single wake",
                    original.used_bytes().saturating_sub(baseline + backing)
                ),
            ));
        }
        assert_eq!(remaining, 0);
        bridge.close();
        let joined = tokio::time::timeout(std::time::Duration::from_secs(2), bridge.join())
            .await
            .map_err(io::Error::other)?
            .map_err(io::Error::other)?;
        assert!(joined);
        assert_eq!(original.used_bytes(), baseline);
        Ok(())
    }

    #[test]
    fn driver_log_numeric_level() {
        let old = r#"{"ts":1,"level":"INFO","target":"driver","message":"old"}"#;
        let mixed = r#"{"ts":1,"level": "INFO", "levelU8":2,"target":"driver","message":"old"}"#;
        assert!(serde_json::from_str::<HostWireEvent>(old).is_err());
        assert!(serde_json::from_str::<HostWireEvent>(mixed).is_err());
    }

    #[test]
    fn wire_requires_metadata() {
        let valid =
            r#"{"ts":1,"levelU8":2,"target":"driver","message":"message","span":{"name":"span"}}"#;
        assert!(serde_json::from_str::<HostWireEvent>(valid).is_ok());
        for token in [r#""ts":1,"#, r#""name":"span""#] {
            let missing = valid.replace(token, "");
            assert!(serde_json::from_str::<HostWireEvent>(&missing).is_err());
        }
    }
}
