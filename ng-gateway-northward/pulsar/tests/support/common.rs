use async_trait::async_trait;
use ng_gateway_sdk::{
    error::{NorthwardError, NorthwardResult},
    northward::{
        model::{PointMeta, PointSnapshot},
        runtime_api::{NorthwardRuntimeApi, PointChanges, PointList, ScopeChanges},
    },
};

use std::{collections::HashMap, sync::Arc};

#[derive(Clone)]
pub struct MockRuntime {
    pub points: HashMap<i32, Arc<PointMeta>>,
}

impl MockRuntime {
    pub fn new() -> Self {
        Self {
            points: HashMap::new(),
        }
    }

    pub fn with_point(mut self, point: PointMeta) -> Self {
        self.points.insert(point.point_id, Arc::new(point));
        self
    }
}

impl Default for MockRuntime {
    fn default() -> Self {
        Self::new()
    }
}

#[async_trait]
impl NorthwardRuntimeApi for MockRuntime {
    fn get_point_meta(&self, point_id: i32) -> NorthwardResult<Option<PointSnapshot>> {
        Ok(self
            .points
            .get(&point_id)
            .cloned()
            .map(PointSnapshot::Local))
    }

    fn get_point_meta_by_path(
        &self,
        _channel_name: &str,
        _device_name: &str,
        _point_key: &str,
    ) -> NorthwardResult<Option<PointSnapshot>> {
        Ok(None)
    }

    fn subscribe_point_changes(&self) -> NorthwardResult<PointChanges> {
        Err(NorthwardError::NotConnected)
    }

    fn list_point_meta(&self) -> NorthwardResult<PointList> {
        Ok(PointList::Local(
            self.points
                .values()
                .cloned()
                .map(PointSnapshot::Local)
                .collect(),
        ))
    }

    fn subscribe_scope_changes(&self) -> NorthwardResult<ScopeChanges> {
        Err(NorthwardError::NotConnected)
    }
}
