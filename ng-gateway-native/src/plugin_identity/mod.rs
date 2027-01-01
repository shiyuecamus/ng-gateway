//! SDK build-provenance validation for a trusted resident native image.

mod log_retirement;
pub mod resident;

use ng_gateway_domain::enums::common::SourceType;
use ng_gateway_sdk::sdk::{SDK_BOOT_CONTRACT, SDK_BUILD_ID, SDK_VERSION};
use thiserror::Error;

/// ABI-compatible build identity read from a resident native image.
#[derive(Clone, Debug)]
pub struct PluginBuildIdentity {
    /// Boot contract required before any native metadata is called.
    pub boot_contract: String,
    /// Exact SDK package version.
    pub sdk_version: String,
    /// Fingerprint of the source and compilation inputs.
    pub build_id: String,
}

/// The native identity failed compatibility or release cohort validation.
#[derive(Debug, Error)]
pub enum PluginIdentityError {
    /// A string export did not return a valid UTF-8 C string.
    #[error("Invalid plugin identity field {0}")]
    InvalidField(String),
    /// The boot contract differs.
    #[error("Boot contract mismatch: plugin={plugin} host={host}")]
    BootContract { plugin: String, host: String },
    /// The exact SDK version differs.
    #[error("SDK version mismatch: plugin={plugin} host={host}")]
    SdkVersion { plugin: String, host: String },
    /// A built-in image belongs to a different release cohort.
    #[error("Plugin build identity mismatch: plugin={plugin} host={host}; rebuild host and plugins together")]
    BuildIdentity { plugin: String, host: String },
}

impl PluginBuildIdentity {
    /// Validate the native boot contract, exact SDK version and fingerprint format.
    pub(crate) fn validate(&self) -> Result<(), PluginIdentityError> {
        if self.boot_contract != SDK_BOOT_CONTRACT {
            return Err(PluginIdentityError::BootContract {
                plugin: self.boot_contract.clone(),
                host: SDK_BOOT_CONTRACT.into(),
            });
        }
        if self.sdk_version != SDK_VERSION {
            return Err(PluginIdentityError::SdkVersion {
                plugin: self.sdk_version.clone(),
                host: SDK_VERSION.to_owned(),
            });
        }
        if self.build_id.len() != 64
            || !self
                .build_id
                .bytes()
                .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
        {
            return Err(PluginIdentityError::InvalidField("build_id".into()));
        }
        Ok(())
    }

    /// Built-in artifacts must be compiled in the host's release cohort.
    pub(crate) fn verify_cohort(&self, source: SourceType) -> Result<(), PluginIdentityError> {
        if source == SourceType::BuiltIn && self.build_id != SDK_BUILD_ID {
            return Err(PluginIdentityError::BuildIdentity {
                plugin: self.build_id.clone(),
                host: SDK_BUILD_ID.to_owned(),
            });
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::plugin_identity::resident::NativeImageRegistry;
    use ng_gateway_domain::{
        domain::native_artifact::{NativeImageError, NativeImageLimits},
        lifecycle::installation::RuntimePaths,
    };
    use ng_gateway_runtime::execution::ProcessMemory;
    use ng_gateway_test_support::native_budget;
    use std::{
        env::{self, consts},
        error::Error as StdError,
        fs,
        process::Command,
    };

    fn host_identity() -> PluginBuildIdentity {
        PluginBuildIdentity {
            boot_contract: SDK_BOOT_CONTRACT.into(),
            sdk_version: SDK_VERSION.to_owned(),
            build_id: SDK_BUILD_ID.to_owned(),
        }
    }

    #[test]
    fn exact_identity_is_accepted() -> Result<(), PluginIdentityError> {
        let identity = host_identity();
        identity.validate()?;
        identity.verify_cohort(SourceType::BuiltIn)
    }

    #[test]
    fn each_incompatible_boundary_is_rejected() {
        let mut identity = host_identity();
        identity.boot_contract = "pre-boot".into();
        assert!(matches!(
            identity.validate(),
            Err(PluginIdentityError::BootContract { .. })
        ));
        identity = host_identity();
        identity.sdk_version.push_str("-different");
        assert!(matches!(
            identity.validate(),
            Err(PluginIdentityError::SdkVersion { .. })
        ));
        identity = host_identity();
        identity.build_id = if SDK_BUILD_ID.starts_with('0') {
            "1"
        } else {
            "0"
        }
        .repeat(64);
        assert!(matches!(
            identity.verify_cohort(SourceType::BuiltIn),
            Err(PluginIdentityError::BuildIdentity { .. })
        ));
        assert!(identity.verify_cohort(SourceType::Custom).is_ok());
        identity.build_id = "not-a-fingerprint".into();
        assert!(matches!(
            identity.validate(),
            Err(PluginIdentityError::InvalidField(_))
        ));
    }

    #[tokio::test]
    async fn old_native_exports_rejected() -> Result<(), Box<dyn StdError>> {
        let directory = tempfile::tempdir()?;
        let source = directory.path().join("old_driver.rs");
        fs::write(
            &source,
            "#[no_mangle] pub extern \"C\" fn ng_gateway_plugin_v1(_: u16, _: u32) -> *const std::ffi::c_void { std::process::abort() }\n#[no_mangle] pub extern \"C\" fn ng_driver_api_version() -> u32 { std::process::abort() }\n#[no_mangle] pub extern \"C\" fn ng_driver_sdk_version() -> *const std::ffi::c_char { std::process::abort() }\n",
        )?;
        let image = directory.path().join(format!(
            "{}old_driver{}",
            consts::DLL_PREFIX,
            consts::DLL_SUFFIX
        ));
        let compiler = env::var("RUSTC").unwrap_or_else(|_| "rustc".into());
        let compiled = Command::new(compiler)
            .args(["--crate-type=cdylib", "--edition=2021"])
            .arg(&source)
            .arg("-o")
            .arg(&image)
            .output()?;
        assert!(
            compiled.status.success(),
            "isolated old driver failed to compile: {}",
            String::from_utf8_lossy(&compiled.stderr)
        );
        let images = NativeImageRegistry::process(
            NativeImageLimits {
                max_images: 1,
                max_total_bytes: 32 * 1024 * 1024,
                max_image_bytes: 32 * 1024 * 1024,
                max_concurrent_loads: 1,
            },
            &ProcessMemory::from(native_budget::original()),
            Default::default(),
            &RuntimePaths::capture(".").expect("absolute test installation root"),
        )?;
        assert!(matches!(
            images.with_image(&image, None, |_| Ok(())).await,
            Err(NativeImageError::Identity(message))
                if message.contains("Missing native export ng_gateway_plugin_v5")
        ));
        Ok(())
    }
}
