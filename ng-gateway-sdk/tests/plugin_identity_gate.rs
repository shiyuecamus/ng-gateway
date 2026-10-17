#![cfg(any(target_os = "linux", target_os = "macos"))]

#[path = "support/identity_fixture.rs"]
mod identity_fixture;

use identity_fixture::IdentityFixture;
use libloading::Library;
use ng_gateway_sdk::{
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
    let images = NativeImageRegistry::process(NativeImageLimits {
        max_images: 64,
        max_total_bytes: 512 * 1024 * 1024,
        max_image_bytes: 128 * 1024 * 1024,
        max_concurrent_loads: 2,
    })?;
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
    }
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
