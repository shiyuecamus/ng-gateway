//! Metadata inspection of host-owned immutable native snapshots.

use crate::{
    artifact_abi::{ArtifactApi, ReadError},
    plugin_identity::resident::{NativeImageRegistry, ResidentImage},
};
use ng_gateway_domain::{
    domain::native_artifact::{NativeImageError, NorthwardProbeInfo, PluginKind},
    enums::common::SourceType,
};
use ng_gateway_sdk::{error::NorthwardError, ui_schema::PluginConfigSchemas};
use std::{path::Path, sync::Arc};

impl ResidentImage {
    /// Read verified northward metadata using the host-selected artifact source.
    pub fn northward_metadata(
        &self,
        source: SourceType,
    ) -> Result<NorthwardProbeInfo, NorthwardError> {
        let convert = |error: ReadError| {
            let message = format!("{}: {error}", self.source_path().display());
            if error.configuration() {
                NorthwardError::ConfigurationError { message }
            } else {
                NorthwardError::LoadError(message)
            }
        };
        let api = ArtifactApi::load(self, PluginKind::Northward, source).map_err(convert)?;
        let metadata = api.metadata::<PluginConfigSchemas>().map_err(convert)?;
        let identity = api.into_identity();
        Ok(NorthwardProbeInfo {
            plugin_type: metadata.component_type,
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
    pub async fn probe_plugin(
        self: &Arc<Self>,
        path: &Path,
        source: SourceType,
    ) -> Result<NorthwardProbeInfo, NorthwardError> {
        self.with_image(
            path,
            None,
            move |image| Ok(image.northward_metadata(source)),
        )
        .await
        .map_err(|error| match error {
            NativeImageError::PlatformMismatch(message) => {
                NorthwardError::ConfigurationError { message }
            }
            error => NorthwardError::LoadError(error.to_string()),
        })?
    }
}
