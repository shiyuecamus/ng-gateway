use crate::{northward::model::PointMeta, southward::RuntimeDelta};
use async_trait::async_trait;
use std::sync::Arc;
use tokio::sync::broadcast;

/// A control-plane subscription change; lagged receivers must rescan their scope.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScopeChange {
    App(i32),
    All,
}

/// Read-only runtime API for northward plugins.
///
/// # Goals
/// - Keep plugins decoupled from gateway core internal structures
/// - Enforce the receiving application's live subscription on every metadata lookup.
/// - Provide a stable extension surface for future evolution
///
/// # Performance notes
/// - Prefer returning `Arc<PointMeta>` so clones are cheap and avoid per-call allocations.
/// - Implementations should use indexed lookup and bounded scope checks.
#[async_trait]
pub trait NorthwardRuntimeApi: Send + Sync {
    /// Get metadata only when this application currently subscribes to its device.
    fn get_point_meta(&self, point_id: i32) -> Option<Arc<PointMeta>>;

    /// Reverse lookup by `(channel_name, device_name, point_key)`.
    ///
    /// This is primarily used by write-back callbacks and topic/route based protocols.
    /// The same application scope applies to reverse lookups.
    fn get_point_meta_by_path(
        &self,
        channel_name: &str,
        device_name: &str,
        point_key: &str,
    ) -> Option<Arc<PointMeta>>;

    /// Subscribe to runtime topology deltas.
    ///
    /// Plugins can use this stream to keep local caches fresh without polling.
    fn subscribe_runtime_delta(&self) -> broadcast::Receiver<RuntimeDelta>;

    /// List only point metadata currently visible to this application.
    ///
    /// This is a non-hot-path API intended for plugins that must build an initial
    /// topology (e.g., OPC UA AddressSpace). Implementations should prefer a
    /// zero-copy approach and avoid DB queries.
    fn list_point_meta(&self) -> Vec<Arc<PointMeta>>;

    /// Observe scope edits so a plugin can remove revoked nodes and add points
    /// that have never produced a sample. The metadata methods above are scoped
    /// to the receiving application, including during this notification.
    fn subscribe_scope_changes(&self) -> broadcast::Receiver<ScopeChange>;
}
