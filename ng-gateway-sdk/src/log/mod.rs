//! Shared structured log fields and the installed plugin-side sink.

use crate::ffi::abi::NgLogSink;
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
    pub fn map_i32(map: &Map<String, Value>, key: &str) -> Option<i32> {
        map.get(key)
            .and_then(|v| v.as_i64())
            .and_then(|v| i32::try_from(v).ok())
    }
}

/// The host has promised process-lifetime retention and thread-safe callbacks.
#[derive(Clone, Copy)]
pub(crate) struct InstalledLogSink {
    context: *mut c_void,
    event: unsafe extern "C" fn(*mut c_void, *const u8, u64),
    batch: Option<unsafe extern "C" fn(*mut c_void, *const u8, u64)>,
}

impl InstalledLogSink {
    /// # Safety
    /// The host keeps the context alive until the mapped plugin can make no further calls.
    /// Each callback accepts invocation from a plugin worker thread.
    pub(crate) unsafe fn new(sink: NgLogSink) -> Option<Self> {
        let event = sink.emit_json?;
        (!sink.user_data.is_null()).then_some(Self {
            context: sink.user_data,
            event,
            batch: sink.emit_batch_json,
        })
    }

    pub(crate) const fn batches(&self) -> bool {
        self.batch.is_some()
    }

    pub(crate) fn emit_event(&self, data: &[u8]) {
        // SAFETY: The installed host context is retained, and this slice is borrowed only for the call.
        unsafe { (self.event)(self.context, data.as_ptr(), data.len() as u64) };
    }

    pub(crate) fn emit_batch(&self, data: &[u8]) {
        if let Some(emit) = self.batch {
            // SAFETY: The batch is borrowed only for this call by the retained host context.
            unsafe { emit(self.context, data.as_ptr(), data.len() as u64) };
        }
    }
}

// SAFETY: Installation requires retention and thread-safe callbacks before this value is shared.
unsafe impl Send for InstalledLogSink {}
// SAFETY: The verified original host owns the context and accepts calls from all plugin workers.
unsafe impl Sync for InstalledLogSink {}

pub(crate) mod capture;
pub(crate) mod output;
pub(crate) mod producer;
#[cfg(test)]
#[path = "../../tests/unit/log.rs"]
mod tests;
