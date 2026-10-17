//! Public log bridge contract for `cdylib` libraries (drivers + plugins).
//!
//! # Goals
//! - Provide a **single** stable module (`ng_gateway_sdk::log`) for all cross-boundary log contracts.
//! - Keep schema + ABI types in one place (`fields`, `LogSink`).
//! - Keep shared ABI types here; driver and plugin bridge functions live in their defining modules.
//!
//! # Notes
//! - Driver-side bridge functions live under `ng_gateway_sdk::southward::log`.
//! - Plugin-side bridge functions live under `ng_gateway_sdk::northward::log`.

use serde_json::{Map, Value};
use std::ffi::c_void;

/// Shared log field keys used by the unified logging bridge.
///
/// Keep these as a single source of truth so host/driver/plugin agree on the schema.
pub mod fields {
    use super::{Map, Value};

    /// Field key for channel attribution.
    pub const CHANNEL_ID: &str = "channel_id";
    /// Field key for app attribution (northward plugin span context).
    pub const APP_ID: &str = "app_id";
    /// Synthetic field key used by `tracing` for event body.
    pub const MESSAGE: &str = "message";

    /// Field key that marks a log as originating from a driver/plugin/host.
    pub const SOURCE: &str = "source";
    /// The `SOURCE` value used by the driver->host bridge.
    pub const SOURCE_DRIVER: &str = "driver";
    /// The `SOURCE` value used by the plugin->host bridge.
    pub const SOURCE_PLUGIN: &str = "plugin";
    /// The `SOURCE` value used by host logs (optional; host may omit this field).
    pub const SOURCE_HOST: &str = "host";

    /// Field key for driver type attribution (e.g. "modbus", "opcua", "s7").
    pub const DRIVER_TYPE: &str = "driver_type";
    /// Field key for plugin type attribution (e.g. "kafka", "pulsar").
    pub const PLUGIN_TYPE: &str = "plugin_type";

    /// Stable tracing target for driver logs re-emitted by the host.
    pub const TARGET_DRIVER: &str = "driver";
    /// Stable tracing target for plugin logs re-emitted by the host.
    pub const TARGET_PLUGIN: &str = "plugin";

    /// Stable span name used by the host-side driver ingest bridge.
    pub const SPAN_DRIVER_LOG: &str = "driver";
    /// Stable span name used by the host-side plugin ingest bridge.
    pub const SPAN_PLUGIN_LOG: &str = "plugin";

    /// Extract an `i32` from a JSON map field.
    #[inline]
    pub fn map_i32(map: &Map<String, Value>, key: &str) -> Option<i32> {
        map.get(key)
            .and_then(|v| v.as_i64())
            .and_then(|v| i32::try_from(v).ok())
    }
}

/// Log sink emit function signature.
pub type LogEmitFn = extern "C" fn(user_data: *mut c_void, ptr: *const u8, len: usize);

/// Optional sink flush function signature.
pub type LogFlushFn = extern "C" fn(user_data: *mut c_void);

/// A stable log sink ABI for `cdylib` -> host log streaming.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct LogSink {
    pub user_data: *mut c_void,
    pub emit_json: LogEmitFn,
    pub emit_batch_json: Option<LogEmitFn>,
    pub flush: Option<LogFlushFn>,
}

// SAFETY:
// `LogSink` is a plain C-ABI struct containing raw pointers and function pointers.
// The host/cdylib contract ensures `user_data` remains valid for the duration of usage.
unsafe impl Send for LogSink {}
unsafe impl Sync for LogSink {}
