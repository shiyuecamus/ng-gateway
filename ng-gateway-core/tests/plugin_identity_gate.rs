#![cfg(any(target_os = "linux", target_os = "macos"))]

use dashmap::DashMap;
use ng_gateway_common::log::control::LogControlRuntime;
use ng_gateway_core::{northward::loader::NorthwardLoader, southward::loader::SouthwardLoader};
use ng_gateway_domain::{
    domain::{
        driver::DriverArtifactIdentity, native_artifact::NativeImageLimits, plugin::PluginArtifact,
    },
    enums::common::SourceType,
    lifecycle::installation::RuntimePaths,
    settings::LoggingControl,
};
use ng_gateway_native::{
    bin_inspect::inspect_binary, plugin_identity::resident::NativeImageRegistry,
};
use ng_gateway_runtime::execution::ProcessMemory;
use ng_gateway_sdk::{
    ffi::abi::{NG_PLUGIN_NORTHWARD, NG_PLUGIN_SOUTHWARD},
    sdk::{SDK_BOOT_CONTRACT, SDK_BUILD_ID, SDK_VERSION},
};
use ng_gateway_test_support::{identity::IdentityFixture, native_budget};
use sha2::{Digest, Sha256};
use std::{error::Error as StdError, fs, sync::Arc};
use tokio::runtime::Handle;

#[tokio::test]
async fn loaders_reject_incompatible_plugins_before_logging_and_runtime(
) -> Result<(), Box<dyn StdError>> {
    let host_runtime = Handle::current();
    let images = NativeImageRegistry::process(
        NativeImageLimits {
            max_images: 8,
            max_total_bytes: 128 * 1024 * 1024,
            max_image_bytes: 32 * 1024 * 1024,
            max_concurrent_loads: 1,
        },
        &ProcessMemory::from(native_budget::original()),
        Default::default(),
        &RuntimePaths::capture(".").expect("absolute test installation root"),
    )?;
    let different_id = if SDK_BUILD_ID.starts_with('0') {
        "1"
    } else {
        "0"
    }
    .repeat(64);
    for (contract, build_id, expected) in [
        ("pre-boot", Some(SDK_BUILD_ID), "Boot contract mismatch"),
        (
            SDK_BOOT_CONTRACT,
            Some(different_id.as_str()),
            "build identity mismatch",
        ),
        (
            SDK_BOOT_CONTRACT,
            None,
            "missing native metadata field build_id",
        ),
    ] {
        let fixture = IdentityFixture::compile(
            NG_PLUGIN_SOUTHWARD,
            false,
            contract,
            SDK_VERSION,
            build_id,
            None,
        )?;
        let north_fixture = IdentityFixture::compile(
            NG_PLUGIN_NORTHWARD,
            false,
            contract,
            SDK_VERSION,
            build_id,
            None,
        )?;
        let north_bytes = fs::read(north_fixture.path())?;
        let north_platform = inspect_binary(&north_bytes);
        let bytes = fs::read(fixture.path())?;
        let platform = inspect_binary(&bytes);
        let identity = DriverArtifactIdentity {
            checksum: hex::encode(Sha256::digest(&bytes)),
            driver_type: "identity-fixture".into(),
            version: "1.0.0".into(),
            boot_contract: SDK_BOOT_CONTRACT.into(),
            sdk_version: SDK_VERSION.into(),
            os_type: platform.os_type.into(),
            os_arch: platform.arch.into(),
            size: bytes.len().try_into()?,
        };
        let south_registry = Arc::new(DashMap::new());
        let south = SouthwardLoader::new(
            Arc::clone(&south_registry),
            Arc::clone(&images),
            host_runtime.clone(),
            LogControlRuntime::new(LoggingControl::default().into()),
        );
        let error = south
            .load_driver_library(fixture.path(), 1, SourceType::BuiltIn, &identity)
            .await
            .expect_err("gate must refuse driver");
        assert!(error.to_string().contains(expected), "{error}");
        assert!(south_registry.is_empty());
        let north_registry = Arc::new(DashMap::new());
        let north = NorthwardLoader::new(
            Arc::clone(&north_registry),
            Arc::clone(&images),
            host_runtime.clone(),
            LogControlRuntime::new(LoggingControl::default().into()),
        );
        let persisted = PluginArtifact {
            id: 1,
            plugin_type: identity.driver_type,
            source: SourceType::BuiltIn,
            version: identity.version,
            boot_contract: identity.boot_contract,
            sdk_version: identity.sdk_version,
            os_type: north_platform.os_type.into(),
            os_arch: north_platform.arch.into(),
            size: north_bytes.len().try_into()?,
            path: north_fixture.path().to_string_lossy().into_owned(),
            checksum: hex::encode(Sha256::digest(&north_bytes)),
        };
        let error = north
            .load_library(north_fixture.path(), 1, &persisted)
            .await
            .expect_err("gate must refuse plugin");
        assert!(error.to_string().contains(expected), "{error}");
        assert!(north_registry.is_empty());
    }
    Ok(())
}
