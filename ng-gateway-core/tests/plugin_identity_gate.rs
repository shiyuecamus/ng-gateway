#![cfg(any(target_os = "linux", target_os = "macos"))]

#[path = "../../ng-gateway-sdk/tests/support/native_budget.rs"]
mod native_budget;

#[path = "../../ng-gateway-sdk/tests/support/identity_fixture.rs"]
mod identity_fixture;

use dashmap::DashMap;
use identity_fixture::IdentityFixture;
use ng_gateway_core::{northward::loader::NorthwardLoader, southward::loader::SouthwardLoader};
use ng_gateway_models::{
    domain::driver::DriverArtifactIdentity, entities::plugin::Model as PluginModel,
    enums::common::SourceType,
};
use ng_gateway_sdk::{
    bin_inspect::inspect_binary,
    plugin_identity::resident::{NativeImageLimits, NativeImageRegistry},
    sdk::{SDK_BOOT_CONTRACT, SDK_BUILD_ID, SDK_VERSION},
};
use sha2::{Digest, Sha256};
use std::sync::Arc;

#[tokio::test]
async fn loaders_reject_incompatible_plugins_before_logging_and_runtime(
) -> Result<(), Box<dyn std::error::Error>> {
    let images = NativeImageRegistry::process(
        NativeImageLimits {
            max_images: 8,
            max_total_bytes: 128 * 1024 * 1024,
            max_image_bytes: 32 * 1024 * 1024,
            max_concurrent_loads: 1,
        },
        &native_budget::original(),
        tokio::runtime::Handle::current().metrics().num_workers(),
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
        (SDK_BOOT_CONTRACT, None, "Missing native export"),
    ] {
        let fixture = IdentityFixture::compile(contract, SDK_VERSION, build_id)?;
        let bytes = std::fs::read(fixture.path())?;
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
        let south = SouthwardLoader::new(Arc::clone(&south_registry), Arc::clone(&images));
        let error = south
            .load_driver_library(fixture.path(), 1, &identity)
            .await
            .expect_err("gate must refuse driver");
        assert!(error.to_string().contains(expected), "{error}");
        assert!(south_registry.is_empty());
        let north_registry = Arc::new(DashMap::new());
        let north = NorthwardLoader::new(Arc::clone(&north_registry), Arc::clone(&images));
        let persisted = PluginModel {
            id: 1,
            name: "identity-fixture".into(),
            description: None,
            plugin_type: identity.driver_type,
            source: SourceType::BuiltIn,
            version: identity.version,
            boot_contract: identity.boot_contract,
            sdk_version: identity.sdk_version,
            os_type: identity.os_type,
            os_arch: identity.os_arch,
            size: identity.size,
            path: fixture.path().to_string_lossy().into_owned(),
            checksum: identity.checksum,
            metadata: serde_json::Value::Null,
            created_at: None,
            updated_at: None,
        };
        let error = north
            .load_library(fixture.path(), 1, &persisted)
            .await
            .expect_err("gate must refuse plugin");
        assert!(error.to_string().contains(expected), "{error}");
        assert!(north_registry.is_empty());
    }
    Ok(())
}
