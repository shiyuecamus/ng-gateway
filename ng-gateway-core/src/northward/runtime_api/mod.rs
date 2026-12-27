use super::router::SubscriptionRouter;
use crate::southward::NGSouthwardManager;
use ng_gateway_native::runtime_changes::ScopedRuntimeChanges;
use ng_gateway_sdk::{
    admission::ByteBudget,
    error::NorthwardResult,
    northward::{
        model::PointSnapshot,
        runtime_api::{NorthwardRuntimeApi, PointChanges, PointList, ScopeChanges},
    },
};
use std::sync::Arc;

#[cfg(test)]
#[path = "../../../tests/unit/northward/native_runtime_scope.rs"]
mod tests;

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
    app_revision: u64,
    original: ByteBudget,
}

impl CoreNorthwardRuntimeApi {
    /// Create a new runtime API backed by the given southward manager.
    pub fn new(
        southward: Arc<NGSouthwardManager>,
        router: Arc<SubscriptionRouter>,
        app_id: i32,
        app_revision: u64,
        original: ByteBudget,
    ) -> Self {
        Self {
            southward,
            router,
            app_id,
            app_revision,
            original,
        }
    }
}

impl ScopedRuntimeChanges for CoreNorthwardRuntimeApi {
    fn app_id(&self) -> i32 {
        self.app_id
    }
}

impl NorthwardRuntimeApi for CoreNorthwardRuntimeApi {
    fn get_point_meta(&self, point_id: i32) -> NorthwardResult<Option<PointSnapshot>> {
        let index = self.southward.runtime_index();
        let Some(entry) = index.point_entries_by_id.get(&point_id) else {
            return Ok(None);
        };
        Ok(self
            .router
            .permits(self.app_id, entry.value().meta.device_id)
            .then(|| index.application_meta(entry.value(), self.app_id, self.app_revision))
            .flatten()
            .map(PointSnapshot::Local))
    }

    fn get_point_meta_by_path(
        &self,
        channel_name: &str,
        device_name: &str,
        point_key: &str,
    ) -> NorthwardResult<Option<PointSnapshot>> {
        let index = self.southward.runtime_index();
        let Some(point_id) = index.lookup_point_path_id(channel_name, device_name, point_key)
        else {
            return Ok(None);
        };
        let Some(entry) = index.point_entries_by_id.get(&point_id) else {
            return Ok(None);
        };
        Ok(self
            .router
            .permits(self.app_id, entry.value().meta.device_id)
            .then(|| index.application_meta(entry.value(), self.app_id, self.app_revision))
            .flatten()
            .map(PointSnapshot::Local))
    }

    fn subscribe_point_changes(&self) -> NorthwardResult<PointChanges> {
        let receiver = self.southward.runtime_index().runtime_delta_tx.subscribe();
        let router = Arc::clone(&self.router);
        let app_id = self.app_id;
        Ok(PointChanges::Local {
            receiver,
            original: self.original.clone(),
            permits: Arc::new(move |device_id| router.permits(app_id, device_id)),
        })
    }

    fn list_point_meta(&self) -> NorthwardResult<PointList> {
        let index = self.southward.runtime_index();
        Ok(PointList::Local(
            index
                .point_entries_by_id
                .iter()
                .filter(|entry| {
                    self.router
                        .permits(self.app_id, entry.value().meta.device_id)
                })
                .filter_map(|e| {
                    index
                        .application_meta(e.value(), self.app_id, self.app_revision)
                        .map(PointSnapshot::Local)
                })
                .collect(),
        ))
    }

    fn subscribe_scope_changes(&self) -> NorthwardResult<ScopeChanges> {
        Ok(ScopeChanges::Local {
            app_id: self.app_id,
            receiver: self.router.subscribe_scope_changes(),
        })
    }
}
