//! Read configuration keys from the actual installed topology.

use crate::error::StorageResult;
use async_trait::async_trait;

/// Check the uniqueness of configured device names and per-device point keys.
#[async_trait]
pub trait ConfigurationConflicts: Send + Sync {
    /// Check a device name, excluding the existing device on update.
    async fn device_name_exists(&self, name: &str, excluded: Option<i32>) -> StorageResult<bool>;

    /// Check a point key in one device, excluding the existing point on update.
    async fn point_key_exists(
        &self,
        device_id: i32,
        key: &str,
        excluded: Option<i32>,
    ) -> StorageResult<bool>;
}
