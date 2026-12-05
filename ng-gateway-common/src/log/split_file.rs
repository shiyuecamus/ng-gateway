//! Split file logging layer that routes logs to different files based on `source`.
//!
//! This module implements a custom tracing layer that:
//! - Routes host logs (no driver_type) to `host.log`
//! - Routes driver logs (`source=driver` + `driver_type`) to `driver_<driver_type>.log`
//! - Routes plugin logs (`source=plugin` + `plugin_type`) to `plugin_<plugin_type>.log`
//! - Uses rolling file appenders for each log file
//! - Maintains thread-safe writer handles for each route key

use super::{
    files::{FilePolicy, FileWorker},
    span_ext::ChannelIdExt,
};
use chrono::{DateTime, SecondsFormat, Utc};
use ng_gateway_domain::settings::{LoggingFileRotation, LoggingFormat, RotationMode, TimeRotation};
use ng_gateway_sdk::log::fields as log_fields;
use serde::Serialize;
use std::{
    fmt::{self, Debug, Display, Result as FmtResult, Write as FmtWrite},
    io::{ErrorKind as StdErrorKind, Result as StdResult, Write},
    mem,
    sync::Arc,
};
use tracing::{
    field::{Field, Visit},
    span::{Attributes, Id, Record},
    subscriber::Interest,
    Event, Level, Metadata, Subscriber,
};
use tracing_subscriber::{layer::Context, registry::LookupSpan, Layer};

/// Sanitize a log label into a safe file stem component.
///
/// # Security
/// `driver_type` / `plugin_type` can originate from external `cdylib`s. We must prevent:
/// - path traversal (`../`)
/// - path separators (`/`, `\`)
/// - control characters
///
/// # Rules
/// - Keep only ASCII `[a-z0-9_-]` (lowercased)
/// - Replace other characters with `_`
/// - Trim `_` on both ends
/// - Trim to a reasonable length to avoid filesystem/path issues
fn sanitize_file_stem_label(raw: &str) -> Arc<str> {
    const MAX_LEN: usize = 64;
    let mut out = String::with_capacity(raw.len().min(MAX_LEN));
    for ch in raw.chars() {
        if out.len() >= MAX_LEN {
            break;
        }
        let c = ch.to_ascii_lowercase();
        if matches!(c, 'a'..='z' | '0'..='9' | '-' | '_') {
            out.push(c);
        } else {
            out.push('_');
        }
    }
    let out = out.trim_matches('_').to_string();
    if out.is_empty() {
        Arc::<str>::from("unknown")
    } else {
        Arc::<str>::from(out)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LogSource {
    Driver,
    Plugin,
}

/// Extension to store routing info in span extensions for efficient lookup.
#[derive(Debug, Clone, Default)]
struct LogRouteExt {
    source: Option<LogSource>,
    driver_type: Option<Arc<str>>,
    plugin_type: Option<Arc<str>>,
}

/// Visitor to extract `source` + (`driver_type`/`plugin_type`) from span/event fields.
#[derive(Default)]
struct LogRouteVisitor {
    source: Option<LogSource>,
    driver_type: Option<Arc<str>>,
    plugin_type: Option<Arc<str>>,
}

impl Visit for LogRouteVisitor {
    fn record_str(&mut self, field: &Field, value: &str) {
        match field.name() {
            log_fields::DRIVER_TYPE => {
                self.driver_type = Some(sanitize_file_stem_label(value));
            }
            log_fields::PLUGIN_TYPE => {
                self.plugin_type = Some(sanitize_file_stem_label(value));
            }
            log_fields::SOURCE => {
                if value == log_fields::SOURCE_DRIVER {
                    self.source = Some(LogSource::Driver);
                } else if value == log_fields::SOURCE_PLUGIN {
                    self.source = Some(LogSource::Plugin);
                }
            }
            _ => {}
        }
    }

    fn record_debug(&mut self, field: &Field, value: &dyn Debug) {
        if !matches!(
            field.name(),
            log_fields::DRIVER_TYPE | log_fields::PLUGIN_TYPE | log_fields::SOURCE
        ) {
            return;
        }
        let mut text = Text::new(256);
        if write!(text, "{value:?}").is_ok() {
            self.record_str(field, text.value.trim_matches('"'));
        }
    }
}

/// Layer that extracts `source` and routing labels from spans and caches them.
#[derive(Default)]
pub struct LogRouteExtractorLayer;

impl<S> Layer<S> for LogRouteExtractorLayer
where
    S: Subscriber + for<'a> LookupSpan<'a>,
{
    fn on_new_span(&self, attrs: &Attributes<'_>, id: &Id, ctx: Context<'_, S>) {
        let Some(span) = ctx.span(id) else {
            return;
        };
        let mut visitor = LogRouteVisitor::default();
        attrs.record(&mut visitor);
        if visitor.source.is_some()
            || visitor.driver_type.is_some()
            || visitor.plugin_type.is_some()
        {
            span.extensions_mut().insert(LogRouteExt {
                source: visitor.source,
                driver_type: visitor.driver_type,
                plugin_type: visitor.plugin_type,
            });
        }
    }

    fn on_record(&self, id: &Id, values: &Record<'_>, ctx: Context<'_, S>) {
        let Some(span) = ctx.span(id) else {
            return;
        };
        let mut visitor = LogRouteVisitor::default();
        values.record(&mut visitor);
        if visitor.source.is_some()
            || visitor.driver_type.is_some()
            || visitor.plugin_type.is_some()
        {
            let mut exts = span.extensions_mut();
            if let Some(ext) = exts.get_mut::<LogRouteExt>() {
                if visitor.source.is_some() {
                    ext.source = visitor.source;
                }
                if visitor.driver_type.is_some() {
                    ext.driver_type = visitor.driver_type;
                }
                if visitor.plugin_type.is_some() {
                    ext.plugin_type = visitor.plugin_type;
                }
            } else {
                exts.insert(LogRouteExt {
                    source: visitor.source,
                    driver_type: visitor.driver_type,
                    plugin_type: visitor.plugin_type,
                });
            }
        }
    }
}

pub(super) fn rotation_has_size(mode: &RotationMode) -> bool {
    matches!(mode, RotationMode::Size | RotationMode::Both)
}

fn rotation_has_time(mode: &RotationMode) -> bool {
    matches!(mode, RotationMode::Time | RotationMode::Both)
}

pub(super) fn compute_active_name(
    stem: &str,
    rotation: &LoggingFileRotation,
    now: DateTime<Utc>,
) -> String {
    if rotation_has_time(&rotation.mode) {
        let suffix = match rotation.time {
            TimeRotation::Hourly => now.format("%Y-%m-%d-%H").to_string(),
            TimeRotation::Daily => now.format("%Y-%m-%d").to_string(),
        };
        format!("{stem}.{suffix}")
    } else {
        stem.to_string()
    }
}

/// A refused formatter never spills to a second, unaccounted allocation.
struct Text {
    value: String,
    limit: usize,
    failed: bool,
}
impl Text {
    fn new(limit: usize) -> Self {
        Self {
            value: String::new(),
            limit,
            failed: false,
        }
    }
}
impl FmtWrite for Text {
    fn write_str(&mut self, value: &str) -> FmtResult {
        let wanted = self.value.len().saturating_add(value.len());
        if self.failed || wanted > self.limit {
            self.failed = true;
            return Err(fmt::Error);
        }
        if wanted > self.value.capacity() {
            let capacity = wanted
                .max(self.value.capacity().saturating_mul(2))
                .min(self.limit);
            if self
                .value
                .try_reserve_exact(capacity - self.value.len())
                .is_err()
                || self.value.capacity() > self.limit
            {
                self.failed = true;
                return Err(fmt::Error);
            }
        }
        self.value.push_str(value);
        Ok(())
    }
}
struct Line {
    bytes: Vec<u8>,
    limit: usize,
}
impl Write for Line {
    fn flush(&mut self) -> StdResult<()> {
        Ok(())
    }
    fn write(&mut self, value: &[u8]) -> StdResult<usize> {
        let wanted = self
            .bytes
            .len()
            .checked_add(value.len())
            .ok_or(StdErrorKind::OutOfMemory)?;
        if wanted > self.limit {
            return Err(StdErrorKind::OutOfMemory.into());
        }
        if wanted > self.bytes.capacity() {
            let cap = wanted
                .max(self.bytes.capacity().saturating_mul(2))
                .min(self.limit);
            self.bytes
                .try_reserve_exact(cap - self.bytes.len())
                .map_err(|_| StdErrorKind::OutOfMemory)?;
            if self.bytes.capacity() > self.limit {
                return Err(StdErrorKind::OutOfMemory.into());
            }
        }
        self.bytes.extend_from_slice(value);
        Ok(value.len())
    }
}

struct EventFieldsFormatter {
    /// Best-effort extracted message. May be empty if the event doesn't carry a message.
    message: Text,
    /// Formatted `key=value` pairs for all non-message fields.
    ///
    /// We keep this as a single `String` to avoid per-field heap allocations.
    fields: Text,
    /// Whether at least one non-message field was recorded.
    has_fields: bool,
}

impl EventFieldsFormatter {
    fn push_kv(&mut self, key: &str, value: impl Display) {
        if key == log_fields::MESSAGE {
            // `message` is handled separately to keep output stable.
            return;
        }

        if !self.has_fields {
            self.has_fields = true;
        } else {
            let _ = self.fields.write_str(", ");
        }

        let _ = write!(&mut self.fields, "{}={}", key, value);
    }
}

impl Visit for EventFieldsFormatter {
    fn record_str(&mut self, field: &Field, value: &str) {
        if field.name() == log_fields::MESSAGE {
            self.message.value.clear();
            let _ = self.message.write_str(value);
            return;
        }
        // Quote string-ish fields for readability and to match common tracing output style.
        self.push_kv(field.name(), format_args!("{value:?}"));
    }

    fn record_i64(&mut self, field: &Field, value: i64) {
        self.push_kv(field.name(), value);
    }

    fn record_u64(&mut self, field: &Field, value: u64) {
        self.push_kv(field.name(), value);
    }

    fn record_bool(&mut self, field: &Field, value: bool) {
        self.push_kv(field.name(), value);
    }

    fn record_debug(&mut self, field: &Field, value: &dyn Debug) {
        if field.name() == log_fields::MESSAGE {
            self.message.value.clear();
            let _ = write!(self.message, "{value:?}");
            return;
        }
        self.push_kv(field.name(), format_args!("{value:?}"));
    }
}

/// Split file layer that routes logs to different files based on driver_type.
pub(crate) struct SplitFileLayer {
    writer: Arc<FileWorker>,
    policy: Arc<FilePolicy>,
    format: LoggingFormat,
    include_span_fields: bool,
}

impl SplitFileLayer {
    pub(super) fn new(
        writer: Arc<FileWorker>,
        policy: Arc<FilePolicy>,
        format: LoggingFormat,
        include_span_fields: bool,
    ) -> Self {
        Self {
            writer,
            policy,
            format,
            include_span_fields,
        }
    }
}

#[derive(Serialize)]
struct JsonLine<'a> {
    ts: String,
    level: &'a str,
    target: &'a str,
    message: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    fields: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    channel_id: Option<i32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    spans: Option<&'a [&'static str]>,
}

impl<S> Layer<S> for SplitFileLayer
where
    S: Subscriber + for<'a> LookupSpan<'a>,
{
    fn on_event(&self, event: &Event<'_>, ctx: Context<'_, S>) {
        let Some(ticket) = self.writer.begin() else {
            self.writer.refusal();
            return;
        };
        let limit = self.writer.max_event_bytes();
        // Determine which file to write to.
        //
        // Hot path: routing info is cached in span extensions.
        let route_ext: Option<LogRouteExt> = ctx
            .lookup_current()
            .and_then(|span| span.extensions().get::<LogRouteExt>().cloned())
            .or(None);

        let mut source: Option<LogSource> = route_ext.as_ref().and_then(|e| e.source);
        let mut driver_type: Option<Arc<str>> = route_ext
            .as_ref()
            .and_then(|e| e.driver_type.as_ref().map(Arc::clone));
        let mut plugin_type: Option<Arc<str>> = route_ext
            .as_ref()
            .and_then(|e| e.plugin_type.as_ref().map(Arc::clone));

        // Fallback: if extensions are missing/incomplete, parse event fields directly.
        if source.is_none() || (driver_type.is_none() && plugin_type.is_none()) {
            let mut v = LogRouteVisitor::default();
            event.record(&mut v);
            if source.is_none() {
                source = v.source;
            }
            if driver_type.is_none() {
                driver_type = v.driver_type;
            }
            if plugin_type.is_none() {
                plugin_type = v.plugin_type;
            }
        }

        // Get appropriate writer
        let file = match (source, driver_type, plugin_type) {
            (Some(LogSource::Driver), Some(name), _) => format!("driver_{name}.log"),
            (Some(LogSource::Plugin), _, Some(name)) => format!("plugin_{name}.log"),
            _ => "host.log".to_owned(),
        };
        let now = Utc::now();
        let level = event.metadata().level();
        let target = event.metadata().target();
        let mut ev_visitor = EventFieldsFormatter {
            message: Text::new(limit),
            fields: Text::new(limit),
            has_fields: false,
        };
        event.record(&mut ev_visitor);
        if ev_visitor.message.failed || ev_visitor.fields.failed {
            self.writer.refusal();
            return;
        }

        // Optional span fields (best-effort): channel_id + span stack names.
        let (channel_id, spans) = if self.include_span_fields {
            let mut names: Vec<&'static str> = Vec::new();
            let mut chan: Option<i32> = None;
            if let Some(span) = ctx.lookup_current() {
                // Walk from current to root.
                let mut cur = Some(span);
                while let Some(s) = cur {
                    let maximum = limit / mem::size_of::<&str>();
                    if names.len() >= maximum {
                        self.writer.refusal();
                        return;
                    }
                    if names.capacity() == names.len() {
                        let target = names.capacity().saturating_mul(2).max(4).min(maximum);
                        if names.try_reserve_exact(target - names.len()).is_err() {
                            self.writer.refusal();
                            return;
                        }
                    }
                    names.push(s.metadata().name());
                    if chan.is_none() {
                        let exts = s.extensions();
                        chan = exts.get::<ChannelIdExt>().and_then(|e| e.0);
                    }
                    cur = s.parent();
                }
            }
            names.reverse();
            (chan, Some(names))
        } else {
            (None, None)
        };

        let mut line = Line {
            bytes: Vec::new(),
            limit,
        };
        let formatted = (|| -> StdResult<()> {
            match self.format {
                LoggingFormat::Text => {
                    write!(
                        line,
                        "{} [{}] {}: {}",
                        now.format("%Y-%m-%d %H:%M:%S%.3f"),
                        level.as_str(),
                        target,
                        ev_visitor.message.value
                    )?;
                    if ev_visitor.has_fields {
                        write!(line, " {{{}}}", ev_visitor.fields.value)?;
                    }
                    if let Some(names) = spans
                        .as_deref()
                        .filter(|names| !names.is_empty() || channel_id.is_some())
                    {
                        write!(line, " [spans=")?;
                        for (index, name) in names.iter().enumerate() {
                            if index != 0 {
                                write!(line, "->")?;
                            }
                            write!(line, "{name}")?;
                        }
                        write!(line, "]")?;
                        if let Some(id) = channel_id {
                            write!(line, " channel_id={id}")?;
                        }
                    }
                }
                LoggingFormat::Json => serde_json::to_writer(
                    &mut line,
                    &JsonLine {
                        ts: now.to_rfc3339_opts(SecondsFormat::Millis, true),
                        level: level.as_str(),
                        target,
                        message: &ev_visitor.message.value,
                        fields: ev_visitor
                            .has_fields
                            .then_some(ev_visitor.fields.value.as_str()),
                        channel_id,
                        spans: spans.as_deref(),
                    },
                )?,
            }
            line.write_all(b"\n")
        })();
        if formatted.is_err() {
            self.writer.refusal();
            return;
        }
        self.writer.submit(ticket, &self.policy, file, line.bytes);
    }

    fn enabled(&self, metadata: &Metadata<'_>, _ctx: Context<'_, S>) -> bool {
        // Always enabled (filtering is done by the filter layer)
        metadata.level() <= &Level::TRACE
    }

    fn register_callsite(&self, _metadata: &'static Metadata<'static>) -> Interest {
        Interest::sometimes()
    }
}
