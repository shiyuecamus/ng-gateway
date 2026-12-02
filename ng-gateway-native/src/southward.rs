//! Metadata inspection of host-owned immutable native snapshots.

use crate::{
    artifact_abi::{ArtifactApi, ReadError},
    plugin_identity::resident::{NativeImageRegistry, ResidentImage},
};
use ng_gateway_domain::{
    domain::native_artifact::{DriverProbeInfo, NativeImageError, PluginKind},
    enums::common::SourceType,
};
use ng_gateway_sdk::{
    error::{DriverError, DriverResult},
    ui_schema::DriverSchemas,
};
use std::{path::Path, sync::Arc};

impl ResidentImage {
    /// Read verified southward metadata using the host-selected artifact source.
    pub fn driver_metadata(&self, source: SourceType) -> DriverResult<DriverProbeInfo> {
        let convert = |error: ReadError| {
            let message = format!("{}: {error}", self.source_path().display());
            if error.configuration() {
                DriverError::ConfigurationError(message)
            } else {
                DriverError::LoadError(message)
            }
        };
        let api = ArtifactApi::load(self, PluginKind::Southward, source).map_err(convert)?;
        let metadata = api.metadata::<DriverSchemas>().map_err(convert)?;
        let identity = api.into_identity();
        Ok(DriverProbeInfo {
            driver_type: metadata.component_type,
            name: metadata.name,
            description: metadata.description,
            version: metadata.version,
            boot_contract: identity.boot_contract,
            sdk_version: identity.sdk_version,
            build_id: identity.build_id,
            metadata: metadata.schemas,
            size: self.size() as i64,
            checksum: self.checksum().to_owned(),
            os_type: self.os_type(),
            os_arch: self.os_arch(),
        })
    }
}

impl NativeImageRegistry {
    /// Read metadata from an explicitly budgeted, process-resident native image.
    pub async fn probe_driver(
        self: &Arc<Self>,
        path: &Path,
        source: SourceType,
    ) -> DriverResult<DriverProbeInfo> {
        self.with_image(path, None, move |image| Ok(image.driver_metadata(source)))
            .await
            .map_err(|error| match error {
                NativeImageError::PlatformMismatch(message) => {
                    DriverError::ConfigurationError(message)
                }
                error => DriverError::LoadError(error.to_string()),
            })?
    }
}
