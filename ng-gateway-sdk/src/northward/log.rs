//! Northward plugin <-> host log bridge utilities.
//!
//! This is the northward-plugin counterpart to `southward::log`:
//! - A plugin-side `tracing_subscriber::Layer` that captures events and flushes them to a host sink
//! - A stable C ABI `LogSink` (re-used from `crate::log`) registered by the host loader
//!
//! # Design notes
//! - The sink is **per dynamic library**, not per plugin instance.
//! - We MUST propagate `app_id` via span inheritance so app-level overrides work reliably.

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

struct PluginLogState {
    max_level: AtomicU8,
    output: Arc<Output>,
}

static PLUGIN_LOG_STATE: OnceLock<Arc<PluginLogState>> = OnceLock::new();
static PLUGIN_SUBSCRIBER_SETUP: Once = Once::new();

fn plugin_state() -> Arc<PluginLogState> {
    Arc::clone(PLUGIN_LOG_STATE.get_or_init(|| {
        Arc::new(PluginLogState {
            max_level: AtomicU8::new(level_to_u8(&Level::INFO)),
            output: Arc::new(Output::default()),
        })
    }))
}

/// Set the plugin log sink (host registers this after loading the library).
///
/// # Safety
/// The context and callbacks must remain valid for all flushes from this image's workers.
pub unsafe fn set_log_sink(raw: NgLogSink) -> u32 {
    // SAFETY: The host retains the native callback context for the image's lifetime.
    let Some(sink) = (unsafe { InstalledLogSink::new(raw) }) else {
        return NG_STATUS_INVALID_BUFFER;
    };
    plugin_state().output.install(sink)
}

/// Set the max log level for this plugin library (dynamic).
///
/// Level mapping:
/// - 0=ERROR, 1=WARN, 2=INFO, 3=DEBUG, 4=TRACE
pub fn set_max_level(level: u8) -> u32 {
    let st = plugin_state();
    if !st.output.accepting() {
        return abi::NG_STATUS_RESOURCE_RETIRED;
    }
    st.max_level.store(level.min(4), Ordering::Relaxed);
    0
}

/// Initialize tracing in the plugin `cdylib` and install the bridge layer.
///
/// # Important
/// This function is called by the host loader. It should not block.
pub fn init_plugin_tracing(handle: Handle, original: ByteBudget, debug: bool) -> StdResult<()> {
    let st = plugin_state();

    let init_level = if debug { Level::DEBUG } else { Level::INFO };
    st.max_level
        .store(level_to_u8(&init_level), Ordering::Relaxed);

    PLUGIN_SUBSCRIBER_SETUP.call_once(|| {
        // Keep subscriber construction with its sole library initialization owner.
        let _ = LogTracer::init();
        let layer = PluginBridgeLayer {
            st: Arc::clone(&st),
        };
        let subscriber = tracing_subscriber::registry().with(layer);
        let _ = set_global_default(subscriber);
    });

    st.output.start(&handle, original)
}

struct PluginBridgeLayer {
    st: Arc<PluginLogState>,
}

/// Fence new image events and poll the original flush task through callback return and join.
pub fn poll_log_retirement() -> u32 {
    let Some(state) = PLUGIN_LOG_STATE.get() else {
        return NG_STATUS_OK;
    };
    state.output.poll()
}

/// Span extension: cached `app_id` for host-side filtering.
#[derive(Debug, Clone, Copy, Default)]
struct AppIdExt(Option<i32>);

#[derive(Default)]
struct AppIdVisitor {
    app_id: Option<i32>,
}

impl Visit for AppIdVisitor {
    fn record_i64(&mut self, field: &Field, value: i64) {
        if field.name() == fields::APP_ID {
            self.app_id = Some(value.clamp(i32::MIN as i64, i32::MAX as i64) as i32);
        }
    }

    fn record_u64(&mut self, field: &Field, value: u64) {
        if field.name() == fields::APP_ID {
            self.app_id = Some((value.min(i32::MAX as u64)) as i32);
        }
    }

    fn record_debug(&mut self, _field: &Field, _value: &dyn Debug) {}
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct PluginWireSpan<'a> {
    name: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    app_id: Option<i32>,
}
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct PluginWireEvent<'a> {
    ts: i64,
    level_u8: u8,
    target: &'a str,
    message: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    fields: Option<&'a Fields>,
    #[serde(skip_serializing_if = "Option::is_none")]
    span: Option<PluginWireSpan<'a>>,
}

impl<S> Layer<S> for PluginBridgeLayer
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
        let mut v = AppIdVisitor::default();
        attrs.record(&mut v);

        // Inherit `app_id` from ancestors so host-side per-app filtering stays reliable
        // even when dependencies create nested spans that don't repeat the field.
        if v.app_id.is_none() {
            let mut p = span.parent();
            while let Some(ps) = p {
                if let Some(ext) = ps.extensions().get::<AppIdExt>() {
                    if ext.0.is_some() {
                        v.app_id = ext.0;
                        break;
                    }
                }
                p = ps.parent();
            }
        }

        span.extensions_mut().insert(AppIdExt(v.app_id));
    }

    fn on_record(&self, id: &Id, values: &Record<'_>, ctx: Context<'_, S>) {
        let Some(span) = ctx.span(id) else { return };
        let mut v = AppIdVisitor::default();
        values.record(&mut v);
        if v.app_id.is_none() {
            return;
        }
        let mut exts = span.extensions_mut();
        if let Some(ext) = exts.get_mut::<AppIdExt>() {
            ext.0 = v.app_id;
        } else {
            exts.insert(AppIdExt(v.app_id));
        }
    }

    fn on_event(&self, event: &Event<'_>, ctx: Context<'_, S>) {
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
            let app_id = s.extensions().get::<AppIdExt>().and_then(|e| e.0);
            PluginWireSpan {
                name: s.metadata().name(),
                app_id,
            }
        });

        let wire = PluginWireEvent {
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
