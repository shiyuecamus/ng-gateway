//! Driver <-> host log bridge utilities.
//!
//! This module provides:
//! - A stable C ABI `LogSink` so the host can register a callback sink into a `cdylib` driver.
//! - A driver-side `tracing_subscriber::Layer` that captures events and flushes them to the sink
//!   asynchronously in batches (to avoid blocking hot paths).
//! - A host-side sink implementation that ingests JSON/JSONL payloads and re-emits them as host
//!   `tracing` events, so they naturally flow into the unified host logger.
//!
//! # Safety contract (FFI)
//! - The driver MUST treat sink callbacks as "best-effort, non-blocking".
//! - The host sink callbacks MUST return quickly: copy + enqueue only.

use crate::{
    admission::ByteBudget,
    ffi::abi::{self, NgLogSink, NG_STATUS_INVALID_BUFFER, NG_STATUS_OK},
    log::{capture::Fields, fields, output::Output, InstalledLogSink},
};
use chrono::Utc;
use serde::Serialize;
use std::{
    fmt::Debug,
    io::Result as StdResult,
    sync::{
        atomic::{AtomicU8, Ordering},
        Arc, Once, OnceLock,
    },
};
use tokio::runtime::Handle;
use tracing::{
    field::{Field, Visit},
    span::{Attributes, Id, Record},
    subscriber::set_global_default,
    Event, Level, Metadata, Subscriber,
};
use tracing_log::LogTracer;
use tracing_subscriber::{
    layer::{Context, SubscriberExt},
    registry::{LookupSpan, SpanRef},
    Layer,
};

struct DriverLogState {
    max_level: AtomicU8,
    output: Arc<Output>,
}

static DRIVER_LOG_STATE: OnceLock<Arc<DriverLogState>> = OnceLock::new();
static DRIVER_SUBSCRIBER_SETUP: Once = Once::new();

/// Initialize driver-side log bridge state (idempotent).
fn driver_state() -> Arc<DriverLogState> {
    Arc::clone(DRIVER_LOG_STATE.get_or_init(|| {
        Arc::new(DriverLogState {
            max_level: AtomicU8::new(level_to_u8(&Level::INFO)),
            output: Arc::new(Output::default()),
        })
    }))
}

/// Set the driver log sink (host registers this after loading the library).
///
/// # Safety
/// The context and callbacks must remain valid for all flushes from this image's workers.
pub unsafe fn set_log_sink(raw: NgLogSink) -> u32 {
    // SAFETY: The host retains the native callback context for the image's lifetime.
    let Some(sink) = (unsafe { InstalledLogSink::new(raw) }) else {
        return NG_STATUS_INVALID_BUFFER;
    };
    driver_state().output.install(sink)
}

/// Set the max log level for this driver (dynamic).
///
/// Level mapping:
/// - 0=ERROR, 1=WARN, 2=INFO, 3=DEBUG, 4=TRACE
pub fn set_max_level(level: u8) -> u32 {
    let st = driver_state();
    if !st.output.accepting() {
        return abi::NG_STATUS_RESOURCE_RETIRED;
    }
    st.max_level.store(level.min(4), Ordering::Relaxed);
    0
}

/// Initialize tracing in the driver `cdylib` and install the bridge layer.
///
/// # Important
/// This function must be called by the host loader. It should not block.
pub fn init_driver_tracing(handle: Handle, original: ByteBudget, debug: bool) -> StdResult<()> {
    let st = driver_state();
    // Initialize max level according to debug flag (best-effort).
    let init_level = if debug { Level::DEBUG } else { Level::INFO };
    st.max_level
        .store(level_to_u8(&init_level), Ordering::Relaxed);

    DRIVER_SUBSCRIBER_SETUP.call_once(|| {
        // A repeated factory must not allocate a replacement registry that the
        // global subscriber will reject and immediately destroy.
        let _ = LogTracer::init();
        let layer = DriverBridgeLayer {
            st: Arc::clone(&st),
        };
        let subscriber = tracing_subscriber::registry().with(layer);
        let _ = set_global_default(subscriber);
    });

    st.output.start(&handle, original)
}

/// Fence new image events and poll the original flush task through callback return and join.
pub fn poll_log_retirement() -> u32 {
    let Some(state) = DRIVER_LOG_STATE.get() else {
        return NG_STATUS_OK;
    };
    state.output.poll()
}

/// Driver bridge layer: capture events and enqueue into an internal bounded queue.
struct DriverBridgeLayer {
    st: Arc<DriverLogState>,
}

/// Span extension: cached `channel_id` for host-side filtering.
#[derive(Debug, Clone, Copy, Default)]
struct ChannelIdExt(Option<i32>);

#[derive(Default)]
struct ChannelIdVisitor {
    channel_id: Option<i32>,
}

impl Visit for ChannelIdVisitor {
    fn record_i64(&mut self, field: &Field, value: i64) {
        if field.name() == fields::CHANNEL_ID {
            self.channel_id = Some(value.clamp(i32::MIN as i64, i32::MAX as i64) as i32);
        }
    }

    fn record_u64(&mut self, field: &Field, value: u64) {
        if field.name() == fields::CHANNEL_ID {
            self.channel_id = Some((value.min(i32::MAX as u64)) as i32);
        }
    }

    fn record_debug(&mut self, _field: &Field, _value: &dyn Debug) {}
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct DriverWireSpan<'a> {
    name: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    channel_id: Option<i32>,
}
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct DriverWireEvent<'a> {
    ts: i64,
    level_u8: u8,
    target: &'a str,
    message: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    fields: Option<&'a Fields>,
    #[serde(skip_serializing_if = "Option::is_none")]
    span: Option<DriverWireSpan<'a>>,
}

impl<S> Layer<S> for DriverBridgeLayer
where
    S: Subscriber + for<'a> LookupSpan<'a>,
{
    fn enabled(&self, metadata: &Metadata<'_>, _ctx: Context<'_, S>) -> bool {
        if !self.st.output.accepting() {
            return false;
        }
        let max = self.st.max_level.load(Ordering::Relaxed);
        level_to_u8(metadata.level()) <= max
    }

    fn on_new_span(&self, attrs: &Attributes<'_>, id: &Id, ctx: Context<'_, S>) {
        let Some(span) = ctx.span(id) else { return };
        let mut v = ChannelIdVisitor::default();
        attrs.record(&mut v);

        // Inherit `channel_id` from ancestors so host-side per-channel filtering stays reliable
        // even when dependencies create nested spans that don't repeat the field.
        if v.channel_id.is_none() {
            let mut p = span.parent();
            while let Some(ps) = p {
                if let Some(ext) = ps.extensions().get::<ChannelIdExt>() {
                    if ext.0.is_some() {
                        v.channel_id = ext.0;
                        break;
                    }
                }
                p = ps.parent();
            }
        }

        span.extensions_mut().insert(ChannelIdExt(v.channel_id));
    }

    fn on_record(&self, id: &Id, values: &Record<'_>, ctx: Context<'_, S>) {
        let Some(span) = ctx.span(id) else { return };
        let mut v = ChannelIdVisitor::default();
        values.record(&mut v);
        if v.channel_id.is_none() {
            return;
        }
        let mut exts = span.extensions_mut();
        if let Some(ext) = exts.get_mut::<ChannelIdExt>() {
            ext.0 = v.channel_id;
        } else {
            exts.insert(ChannelIdExt(v.channel_id));
        }
    }

    fn on_event(&self, event: &Event<'_>, ctx: Context<'_, S>) {
        // Fast-path filter (in case enabled() wasn't checked by registry for some callsites).
        if !self.st.output.accepting() {
            return;
        }
        let meta = event.metadata();
        let max = self.st.max_level.load(Ordering::Relaxed);
        if level_to_u8(meta.level()) > max {
            return;
        }

        let Some(mut capture) = self.st.output.capture(meta.fields().len()) else {
            return;
        };
        event.record(&mut capture.fields);
        capture.fields.order();
        let current_span: Option<SpanRef<'_, S>> = ctx.lookup_current();
        let span = current_span.as_ref().map(|s| {
            let channel_id = s.extensions().get::<ChannelIdExt>().and_then(|e| e.0);
            DriverWireSpan {
                name: s.metadata().name(),
                channel_id,
            }
        });

        let wire = DriverWireEvent {
            ts: Utc::now().timestamp_millis(),
            level_u8: level_to_u8(meta.level()),
            target: meta.target(),
            message: &capture.fields.message,
            fields: (!capture.fields.is_empty()).then_some(&capture.fields),
            span,
        };
        capture.publish(&wire);
    }
}

fn level_to_u8(level: &Level) -> u8 {
    if *level == Level::ERROR {
        0
    } else if *level == Level::WARN {
        1
    } else if *level == Level::INFO {
        2
    } else if *level == Level::DEBUG {
        3
    } else {
        4
    }
}
