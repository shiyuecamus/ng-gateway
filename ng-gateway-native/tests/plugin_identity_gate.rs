#![cfg(any(target_os = "linux", target_os = "macos"))]

use ng_gateway_domain::{
    domain::native_artifact::{NativeImageLimits, PluginKind},
    enums::common::SourceType,
    lifecycle::installation::RuntimePaths,
};
use ng_gateway_native::plugin_identity::resident::NativeImageRegistry;
use ng_gateway_runtime::execution::ProcessMemory;
use ng_gateway_sdk::{
    error::{DriverError, NorthwardError},
    ffi::abi::{NG_PLUGIN_NORTHWARD, NG_PLUGIN_SOUTHWARD},
    sdk::{SDK_BOOT_CONTRACT, SDK_BUILD_ID, SDK_VERSION},
};
use ng_gateway_test_support::{identity::IdentityFixture, native_budget};
use std::{error::Error as StdError, fs, sync::Arc};
use tempfile::NamedTempFile;
use tokio::sync::Mutex;

static OBSERVING: Mutex<()> = Mutex::const_new(());

fn images() -> Result<Arc<NativeImageRegistry>, Box<dyn StdError>> {
    Ok(NativeImageRegistry::process(
        NativeImageLimits {
            max_images: 64,
            max_total_bytes: 512 * 1024 * 1024,
            max_image_bytes: 128 * 1024 * 1024,
            max_concurrent_loads: 2,
        },
        &ProcessMemory::from(native_budget::original()),
        Default::default(),
        &RuntimePaths::capture(".").expect("absolute test installation root"),
    )?)
}

#[tokio::test]
async fn each_role_accepts_identity() -> Result<(), Box<dyn StdError>> {
    let _observation = OBSERVING.lock().await;
    let registry = images()?;
    for (wire, kind) in [
        (NG_PLUGIN_SOUTHWARD, PluginKind::Southward),
        (NG_PLUGIN_NORTHWARD, PluginKind::Northward),
    ] {
        let fixture = IdentityFixture::compile(
            wire,
            false,
            SDK_BOOT_CONTRACT,
            SDK_VERSION,
            Some(SDK_BUILD_ID),
            None,
        )?;
        let identity = registry
            .with_image(fixture.path(), None, move |image| {
                image.artifact_identity(kind, SourceType::BuiltIn)
            })
            .await?;
        assert_eq!(identity.build_id, SDK_BUILD_ID);
    }
    Ok(())
}

#[tokio::test]
async fn probes_reject_before_calling_any_metadata_or_initialization(
) -> Result<(), Box<dyn StdError>> {
    let _observation = OBSERVING.lock().await;
    let images = images()?;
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
            "missing native metadata field build_id",
        ),
    ];
    for (contract, sdk, build_id, expected) in cases {
        let driver =
            IdentityFixture::compile(NG_PLUGIN_SOUTHWARD, false, contract, sdk, build_id, None)?;
        let plugin =
            IdentityFixture::compile(NG_PLUGIN_NORTHWARD, false, contract, sdk, build_id, None)?;
        let sources: &[SourceType] = if expected == "build identity mismatch" {
            &[SourceType::BuiltIn]
        } else {
            &[SourceType::BuiltIn, SourceType::Custom]
        };
        for &source in sources {
            let south = images
                .probe_driver(driver.path(), source)
                .await
                .expect_err("incompatible driver must be refused");
            assert!(south.to_string().contains(expected), "{south}");
            let north = images
                .probe_plugin(plugin.path(), source)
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
    }
    let non_native = NamedTempFile::new()?;
    fs::write(non_native.path(), b"ordinary non-native test document")?;
    let before = images.stats()?;
    let south = images
        .probe_driver(non_native.path(), SourceType::Custom)
        .await;
    let north = images
        .probe_plugin(non_native.path(), SourceType::Custom)
        .await;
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

#[tokio::test]
async fn malformed_identity_rejected() -> Result<(), Box<dyn StdError>> {
    let _observation = OBSERVING.lock().await;
    let registry = images()?;
    let fixture = IdentityFixture::compile(
        NG_PLUGIN_SOUTHWARD,
        false,
        SDK_BOOT_CONTRACT,
        SDK_VERSION,
        Some("invalid"),
        None,
    )?;
    let rejected = registry
        .probe_driver(fixture.path(), SourceType::Custom)
        .await;
    assert!(
        matches!(rejected, Err(DriverError::ConfigurationError(message))
        if message.contains("Invalid plugin identity field build_id"))
    );
    Ok(())
}
