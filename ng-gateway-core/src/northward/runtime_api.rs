use super::router::SubscriptionRouter;
use crate::southward::NGSouthwardManager;
use async_trait::async_trait;
use ng_gateway_sdk::{
    northward::{
        model::PointMeta,
        runtime_api::{NorthwardRuntimeApi, ScopeChange},
    },
    southward::RuntimeDelta,
};
use std::sync::Arc;
use tokio::sync::broadcast;

/// Core implementation of `NorthwardRuntimeApi`.
///
/// This adapter exposes only the application's subscribed runtime metadata.
/// Point identity uses indexed lookup; subset membership uses a sorted device
/// list while all-device subscriptions use a constant-time flag.
#[derive(Clone)]
pub struct CoreNorthwardRuntimeApi {
    southward: Arc<NGSouthwardManager>,
    router: Arc<SubscriptionRouter>,
    app_id: i32,
}

impl CoreNorthwardRuntimeApi {
    /// Create a new runtime API backed by the given southward manager.
    pub fn new(
        southward: Arc<NGSouthwardManager>,
        router: Arc<SubscriptionRouter>,
        app_id: i32,
    ) -> Self {
        Self {
            southward,
            router,
            app_id,
        }
    }
}

#[async_trait]
impl NorthwardRuntimeApi for CoreNorthwardRuntimeApi {
    #[inline]
    fn get_point_meta(&self, point_id: i32) -> Option<Arc<PointMeta>> {
        let index = self.southward.runtime_index();
        let entry = index.point_entries_by_id.get(&point_id)?;
        self.router
            .permits(self.app_id, entry.value().meta.device_id)
            .then(|| Arc::clone(&entry.value().meta))
    }

    #[inline]
    fn get_point_meta_by_path(
        &self,
        channel_name: &str,
        device_name: &str,
        point_key: &str,
    ) -> Option<Arc<PointMeta>> {
        let index = self.southward.runtime_index();
        let point_id = index.find_point_id_by_path_parts(channel_name, device_name, point_key)?;
        let entry = index.point_entries_by_id.get(&point_id)?;
        self.router
            .permits(self.app_id, entry.value().meta.device_id)
            .then(|| Arc::clone(&entry.value().meta))
    }

    #[inline]
    fn subscribe_runtime_delta(&self) -> broadcast::Receiver<RuntimeDelta> {
        let index = self.southward.runtime_index();
        index.runtime_delta_tx.subscribe()
    }

    #[inline]
    fn list_point_meta(&self) -> Vec<Arc<PointMeta>> {
        let index = self.southward.runtime_index();
        index
            .point_entries_by_id
            .iter()
            .filter(|entry| {
                self.router
                    .permits(self.app_id, entry.value().meta.device_id)
            })
            .map(|e| Arc::clone(&e.value().meta))
            .collect()
    }

    fn subscribe_scope_changes(&self) -> broadcast::Receiver<ScopeChange> {
        self.router.subscribe_scope_changes()
    }
}
