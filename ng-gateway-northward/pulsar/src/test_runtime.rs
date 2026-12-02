//! Test runtime with explicitly absent metadata and host storage services.

use ng_gateway_sdk::{
    error::{NorthwardError, NorthwardResult},
    northward::{
        extension::ExtensionStore,
        model::PointSnapshot,
        runtime_api::{NorthwardRuntimeApi, PointChanges, PointList, ScopeChanges},
    },
};
use std::collections::HashMap;

/// Supply no host metadata or persistence to isolated handle and supervisor tests.
pub(crate) struct NoMetadataRuntime;

#[async_trait::async_trait]
impl ExtensionStore for NoMetadataRuntime {
    async fn delete(&self, _: &str) -> NorthwardResult<bool> {
        Err(NorthwardError::NotConnected)
    }
    async fn exists(&self, _: &str) -> NorthwardResult<bool> {
        Err(NorthwardError::NotConnected)
    }
    async fn keys(&self) -> NorthwardResult<Vec<String>> {
        Err(NorthwardError::NotConnected)
    }
    async fn clear(&self) -> NorthwardResult<u64> {
        Err(NorthwardError::NotConnected)
    }
    async fn len(&self) -> NorthwardResult<usize> {
        Err(NorthwardError::NotConnected)
    }
    async fn get_raw(&self, _: &str) -> NorthwardResult<Option<serde_json::Value>> {
        Err(NorthwardError::NotConnected)
    }
    async fn set_raw(&self, _: &str, _: serde_json::Value) -> NorthwardResult<()> {
        Err(NorthwardError::NotConnected)
    }
    async fn get_many_raw(
        &self,
        _: &[&str],
    ) -> NorthwardResult<HashMap<String, serde_json::Value>> {
        Err(NorthwardError::NotConnected)
    }
}

#[async_trait::async_trait]
impl NorthwardRuntimeApi for NoMetadataRuntime {
    fn get_point_meta(&self, _: i32) -> NorthwardResult<Option<PointSnapshot>> {
        Ok(None)
    }
    fn get_point_meta_by_path(
        &self,
        _: &str,
        _: &str,
        _: &str,
    ) -> NorthwardResult<Option<PointSnapshot>> {
        Ok(None)
    }
    fn subscribe_point_changes(&self) -> NorthwardResult<PointChanges> {
        Err(NorthwardError::NotConnected)
    }
    fn list_point_meta(&self) -> NorthwardResult<PointList> {
        Ok(PointList::Local(Vec::new()))
    }
    fn subscribe_scope_changes(&self) -> NorthwardResult<ScopeChanges> {
        Err(NorthwardError::NotConnected)
    }
}
