//! Borrowed latest-value observations from the installed monitor owner.

use chrono::{DateTime, Utc};
use ng_gateway_models::sample::PointSample;
use std::{ops::ControlFlow, sync::Arc};

/// The key may be absent when the original point identity is no longer available.
pub type MonitorPointVisitor<'a> =
    dyn FnMut(Option<&Arc<str>>, &PointSample) -> ControlFlow<()> + 'a;

/// One borrowed group in the authoritative snapshot's existing iteration order.
pub trait MonitorPoints {
    /// Number of entries before attempting to resolve any point identity.
    fn entry_count(&self) -> usize;

    /// Visit the original samples, stopping immediately when the consumer breaks.
    fn visit(&self, point: &mut MonitorPointVisitor<'_>);
}

/// Read-only facts admitted by a monitor snapshot observation.
pub struct MonitorSnapshot<'a> {
    /// The current entry's borrowed device name.
    pub device_name: &'a Arc<str>,
    /// Current telemetry points.
    pub telemetry: &'a dyn MonitorPoints,
    /// Current attributes owned by clients, shared, or owned by the server.
    pub client_attributes: &'a dyn MonitorPoints,
    pub shared_attributes: &'a dyn MonitorPoints,
    pub server_attributes: &'a dyn MonitorPoints,
    /// The original snapshot update time.
    pub last_update: DateTime<Utc>,
}

/// Synchronous consumer of one observed snapshot, including absence.
pub type MonitorSnapshotVisitor<'a> =
    dyn for<'snapshot> FnMut(Option<MonitorSnapshot<'snapshot>>) + 'a;

/// The monitor's identity and value reads from the installed Southward runtime.
pub trait MonitorSnapshots: Send + Sync {
    /// Resolve the original runtime's current device-to-channel identity.
    fn device_channel_id(&self, device_id: i32) -> Option<i32>;

    /// Invoke the observer exactly once. The observer runs synchronously under the
    /// original snapshot guards and must not block or perform I/O.
    fn inspect(&self, device_id: i32, visit: &mut MonitorSnapshotVisitor<'_>);
}
