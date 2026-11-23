#![cfg(any(target_os = "linux", target_os = "macos"))]

#[path = "support/native_budget.rs"]
mod native_budget;

#[path = "support/identity_fixture.rs"]
mod identity_fixture;

use identity_fixture::IdentityFixture;
use libloading::Library;
use ng_gateway_sdk::{
    error::{DriverError, NorthwardError},
    northward::probe::probe_north_library,
    plugin_identity::{
        resident::{NativeImageLimits, NativeImageRegistry},
        validate_library, PluginIdentityError, PluginKind,
    },
    sdk::{SDK_BOOT_CONTRACT, SDK_BUILD_ID, SDK_VERSION},
    southward::probe::probe_driver_library,
};

#[test]
fn real_library_with_exact_host_identity_passes_both_namespaces(
) -> Result<(), Box<dyn std::error::Error>> {
    let fixture = IdentityFixture::compile(SDK_BOOT_CONTRACT, SDK_VERSION, Some(SDK_BUILD_ID))?;
    let library = unsafe { Library::new(fixture.path()) }?;
    for kind in [PluginKind::Southward, PluginKind::Northward] {
        let identity = validate_library(&library, kind)?;
        assert_eq!(identity.build_id, SDK_BUILD_ID);
    }
    Ok(())
}

#[tokio::test]
async fn probes_reject_before_calling_any_metadata_or_initialization(
) -> Result<(), Box<dyn std::error::Error>> {
    let images = NativeImageRegistry::process(
        NativeImageLimits {
            max_images: 64,
            max_total_bytes: 512 * 1024 * 1024,
            max_image_bytes: 128 * 1024 * 1024,
            max_concurrent_loads: 2,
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
    let cases = [
        (
            "pre-boot",
            SDK_VERSION,
            Some(SDK_BUILD_ID),
            "Boot contract mismatch",
        ),
        (
            SDK_BOOT_CONTRACT,
            "0.0.0-wrong",
            Some(SDK_BUILD_ID),
            "SDK version mismatch",
        ),
        (
            SDK_BOOT_CONTRACT,
            SDK_VERSION,
            Some(different_id.as_str()),
            "build identity mismatch",
        ),
        (
            SDK_BOOT_CONTRACT,
            SDK_VERSION,
            None,
            "Missing native export",
        ),
    ];
    for (contract, sdk, build_id, expected) in cases {
        let fixture = IdentityFixture::compile(contract, sdk, build_id)?;
        let south = probe_driver_library(std::sync::Arc::clone(&images), fixture.path())
            .await
            .expect_err("incompatible driver must be refused");
        assert!(south.to_string().contains(expected), "{south}");
        let north = probe_north_library(std::sync::Arc::clone(&images), fixture.path())
            .await
            .expect_err("incompatible plugin must be refused");
        assert!(north.to_string().contains(expected), "{north}");
        if build_id.is_some() {
            assert!(matches!(south, DriverError::ConfigurationError(_)));
            assert!(matches!(north, NorthwardError::ConfigurationError { .. }));
        } else {
            assert!(matches!(south, DriverError::LoadError(_)));
            assert!(matches!(north, NorthwardError::LoadError(_)));
        }
    }
    let non_native = tempfile::NamedTempFile::new()?;
    std::fs::write(non_native.path(), b"ordinary non-native test document")?;
    let before = images.stats()?;
    let south = probe_driver_library(std::sync::Arc::clone(&images), non_native.path()).await;
    let north = probe_north_library(std::sync::Arc::clone(&images), non_native.path()).await;
    assert!(matches!(
        south,
        Err(DriverError::ConfigurationError(message)) if message.contains("OS mismatch")
    ));
    assert!(matches!(
        north,
        Err(NorthwardError::ConfigurationError { message }) if message.contains("OS mismatch")
    ));
    let after = images.stats()?;
    assert_eq!(
        (before.images, before.artifact_bytes),
        (after.images, after.artifact_bytes)
    );
    Ok(())
}

#[test]
fn malformed_identity_is_not_treated_as_a_matching_build() -> Result<(), Box<dyn std::error::Error>>
{
    let fixture = IdentityFixture::compile(SDK_BOOT_CONTRACT, SDK_VERSION, Some("invalid"))?;
    let library = unsafe { Library::new(fixture.path()) }?;
    assert!(matches!(
        validate_library(&library, PluginKind::Southward),
        Err(PluginIdentityError::InvalidField(_))
    ));
    Ok(())
}
