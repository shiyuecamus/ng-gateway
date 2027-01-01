//! Native artifact startup belongs to runtime assembly; protected mutations use repositories.
use ng_gateway_domain::{
    domain::{control::ControlCapacity, driver::NewDriver, plugin::NewPlugin},
    enums::common::SourceType,
    error::{NGError, NGResult},
    ports::builtin_artifacts::{BuiltinArtifactStore, DiscoveredArtifacts},
    settings::{BUILTIN_DIR, DRIVER_DIR, PLUGIN_DIR},
};
use ng_gateway_models::artifact_platform::BinaryOsType;
use ng_gateway_native::plugin_identity::resident::NativeImageRegistry;
use ng_gateway_runtime::{admission::DataLease, allocation::Shared};
use ng_gateway_sdk::error::{DriverError, NorthwardError};
use std::{
    path::{Path, PathBuf},
    sync::Arc,
};
use tokio::fs::{metadata, read_dir, try_exists};

/// Keep the native probe's cause alongside the path it inspected.
#[derive(Debug, thiserror::Error)]
enum InspectError {
    #[error("Failed to inspect builtin {}: {source}", path.display())]
    Driver { path: PathBuf, source: DriverError },
    #[error("Failed to inspect builtin {}: {source}", path.display())]
    Plugin {
        path: PathBuf,
        source: NorthwardError,
    },
}

impl From<InspectError> for NGError {
    fn from(source: InspectError) -> Self {
        Self::StdError(Box::new(source))
    }
}

/// Discover native packages and publish their protected definitions before runtime activation.
pub(crate) struct BuiltinArtifacts;

impl BuiltinArtifacts {
    pub(crate) async fn sync(
        store: &dyn BuiltinArtifactStore,
        images: Arc<NativeImageRegistry>,
        limits: &ControlCapacity,
        receiving: &Shared<DataLease>,
    ) -> NGResult<()> {
        tracing::info!("Starting builtin artifacts synchronization...");

        // Complete both bounded native scans before opening the database transaction.
        let drivers = Self::scan_builtin_drivers(
            &images,
            &images.paths().resolve(DRIVER_DIR).join(BUILTIN_DIR),
        )
        .await?;
        let plugins = Self::scan_builtin_plugins(
            &images,
            &images.paths().resolve(PLUGIN_DIR).join(BUILTIN_DIR),
        )
        .await?;
        store
            .synchronize(DiscoveredArtifacts { drivers, plugins }, limits, receiving)
            .await?;
        tracing::info!("Builtin artifacts synchronization completed.");
        Ok(())
    }

    async fn scan_builtin_drivers(
        images: &Arc<NativeImageRegistry>,
        directory: &Path,
    ) -> NGResult<Vec<NewDriver>> {
        if !try_exists(directory).await? {
            return Ok(Vec::new());
        }
        let mut entries = read_dir(directory).await?;
        let mut records = Vec::new();
        while let Some(entry) = entries.next_entry().await? {
            let path = entry.path();
            if !metadata(&path).await?.is_file()
                || path.extension().and_then(|extension| extension.to_str())
                    != Some(BinaryOsType::current().expected_driver_ext())
            {
                continue;
            }
            let probe = images
                .probe_driver(&path, SourceType::BuiltIn)
                .await
                .map_err(|source| InspectError::Driver {
                    path: path.clone(),
                    source,
                })?;
            let metadata = serde_json::to_value(&probe.metadata)?;
            records.push(NewDriver {
                name: probe.name,
                description: probe.description,
                driver_type: probe.driver_type,
                source: SourceType::BuiltIn,
                version: probe.version,
                boot_contract: probe.boot_contract,
                sdk_version: probe.sdk_version,
                os_type: probe.os_type.into(),
                os_arch: probe.os_arch.into(),
                size: probe.size,
                path: Path::new(DRIVER_DIR)
                    .join(BUILTIN_DIR)
                    .join(entry.file_name())
                    .into_os_string()
                    .into_string()
                    .map_err(|_| {
                        NGError::ConfigurationError(
                            "Builtin artifact registration path must be UTF-8".into(),
                        )
                    })?,
                checksum: probe.checksum,
                metadata,
            });
        }
        Ok(records)
    }

    async fn scan_builtin_plugins(
        images: &Arc<NativeImageRegistry>,
        directory: &Path,
    ) -> NGResult<Vec<NewPlugin>> {
        if !try_exists(directory).await? {
            return Ok(Vec::new());
        }
        let mut entries = read_dir(directory).await?;
        let mut records = Vec::new();
        while let Some(entry) = entries.next_entry().await? {
            let path = entry.path();
            if !metadata(&path).await?.is_file()
                || path.extension().and_then(|extension| extension.to_str())
                    != Some(BinaryOsType::current().expected_driver_ext())
            {
                continue;
            }
            let probe = images
                .probe_plugin(&path, SourceType::BuiltIn)
                .await
                .map_err(|source| InspectError::Plugin {
                    path: path.clone(),
                    source,
                })?;
            let metadata = serde_json::to_value(&probe.metadata)?;
            records.push(NewPlugin {
                name: probe.name,
                description: probe.description,
                plugin_type: probe.plugin_type,
                source: SourceType::BuiltIn,
                version: probe.version,
                boot_contract: probe.boot_contract,
                sdk_version: probe.sdk_version,
                os_type: probe.os_type.into(),
                os_arch: probe.os_arch.into(),
                size: probe.size,
                path: Path::new(PLUGIN_DIR)
                    .join(BUILTIN_DIR)
                    .join(entry.file_name())
                    .into_os_string()
                    .into_string()
                    .map_err(|_| {
                        NGError::ConfigurationError(
                            "Builtin artifact registration path must be UTF-8".into(),
                        )
                    })?,
                checksum: probe.checksum,
                metadata,
            });
        }
        Ok(records)
    }
}

#[cfg(test)]
mod tests {
    use super::{BuiltinArtifacts, InspectError, NGError, NativeImageRegistry};
    use ng_gateway_domain::{
        domain::native_artifact::NativeImageLimits, lifecycle::installation::RuntimePaths,
    };
    use ng_gateway_models::artifact_platform::BinaryOsType;
    use ng_gateway_runtime::execution::ProcessMemory;
    use ng_gateway_sdk::error::{DriverError, NorthwardError};
    use ng_gateway_test_support::native_budget;
    use std::{error::Error, io::ErrorKind as StdErrorKind};
    use tempfile::TempDir;
    use tokio::fs;

    #[tokio::test]
    async fn scan_preserves_original_causes() -> Result<(), Box<dyn Error>> {
        let directory = TempDir::new()?;
        let images = NativeImageRegistry::process(
            NativeImageLimits {
                max_images: 2,
                max_total_bytes: 64 * 1024 * 1024,
                max_image_bytes: 32 * 1024 * 1024,
                max_concurrent_loads: 1,
            },
            &ProcessMemory::from(native_budget::original()),
            Default::default(),
            &RuntimePaths::capture(".").expect("absolute test installation root"),
        )?;
        let file = directory.path().join("not-a-directory");
        fs::write(&file, b"not a directory").await?;
        let error = BuiltinArtifacts::scan_builtin_drivers(&images, &file)
            .await
            .err()
            .ok_or("the directory scan accepted an ordinary file")?;
        assert!(
            matches!(error, NGError::IoError(error) if error.kind() == StdErrorKind::NotADirectory)
        );

        let artifact = directory
            .path()
            .join("invalid-native")
            .with_extension(BinaryOsType::current().expected_driver_ext());
        fs::write(&artifact, b"not a native artifact").await?;
        let driver = BuiltinArtifacts::scan_builtin_drivers(&images, directory.path())
            .await
            .err()
            .ok_or("the driver scan accepted invalid metadata")?;
        let plugin = BuiltinArtifacts::scan_builtin_plugins(&images, directory.path())
            .await
            .err()
            .ok_or("the plugin scan accepted invalid metadata")?;
        let driver = driver
            .source()
            .and_then(|error| error.downcast_ref::<InspectError>());
        let plugin = plugin
            .source()
            .and_then(|error| error.downcast_ref::<InspectError>());
        assert!(matches!(
            driver,
            Some(InspectError::Driver { path, source: DriverError::ConfigurationError(reason) })
                if path == &artifact && reason.contains("Driver OS mismatch")
        ));
        assert!(matches!(
            plugin,
            Some(InspectError::Plugin { path, source: NorthwardError::ConfigurationError { message } })
                if path == &artifact && message.contains("Driver OS mismatch")
        ));
        Ok(())
    }
}
