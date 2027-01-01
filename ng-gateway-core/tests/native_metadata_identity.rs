#![cfg(any(target_os = "linux", target_os = "macos"))]

use ng_gateway_common::log::control::LogControlRuntime;
use ng_gateway_runtime::execution::ProcessMemory;
use ng_gateway_test_support::{identity::IdentityFixture, native_budget};
use tokio::runtime::Handle;

use dashmap::DashMap;
use ng_gateway_core::{northward::loader::NorthwardLoader, southward::loader::SouthwardLoader};
use ng_gateway_domain::{
    domain::{
        driver::DriverArtifactIdentity, native_artifact::NativeImageLimits, plugin::PluginArtifact,
    },
    enums::common::{OsArch, OsType, SourceType},
    lifecycle::installation::RuntimePaths,
    settings::LoggingControl,
};
use ng_gateway_native::plugin_identity::resident::NativeImageRegistry;
use ng_gateway_sdk::{
    ffi::abi::{NG_PLUGIN_NORTHWARD, NG_PLUGIN_SOUTHWARD},
    sdk::{SDK_BOOT_CONTRACT, SDK_BUILD_ID, SDK_VERSION},
};
use std::{error::Error as StdError, sync::Arc};

#[tokio::test]
async fn custom_registration_checks_persisted_identity_before_factory(
) -> Result<(), Box<dyn StdError>> {
    let independent_build = if SDK_BUILD_ID.starts_with('0') {
        "1"
    } else {
        "0"
    }
    .repeat(64);
    let driver_fixture = IdentityFixture::compile(
        NG_PLUGIN_SOUTHWARD,
        false,
        SDK_BOOT_CONTRACT,
        SDK_VERSION,
        Some(&independent_build),
        Some(r#"{"channel":[],"device":[],"point":[],"action":[]}"#),
    )?;
    let plugin_fixture = IdentityFixture::compile(
        NG_PLUGIN_NORTHWARD,
        false,
        SDK_BOOT_CONTRACT,
        SDK_VERSION,
        Some(&independent_build),
        Some("[]"),
    )?;
    let host_runtime = Handle::current();
    let images = NativeImageRegistry::process(
        NativeImageLimits {
            max_images: 2,
            max_total_bytes: 64 * 1024 * 1024,
            max_image_bytes: 64 * 1024 * 1024,
            max_concurrent_loads: 1,
        },
        &ProcessMemory::from(native_budget::original()),
        Default::default(),
        &RuntimePaths::capture(".").expect("absolute test installation root"),
    )?;
    let driver = images
        .probe_driver(driver_fixture.path(), SourceType::Custom)
        .await?;
    let plugin = images
        .probe_plugin(plugin_fixture.path(), SourceType::Custom)
        .await?;
    assert_eq!(driver.build_id, independent_build);
    assert_eq!(plugin.build_id, independent_build);
    let expected = DriverArtifactIdentity {
        checksum: driver.checksum,
        driver_type: driver.driver_type,
        version: driver.version,
        boot_contract: driver.boot_contract,
        sdk_version: driver.sdk_version,
        os_type: driver.os_type.into(),
        os_arch: driver.os_arch.into(),
        size: driver.size,
    };
    let model = PluginArtifact {
        id: 1,
        plugin_type: plugin.plugin_type,
        source: SourceType::Custom,
        version: plugin.version,
        boot_contract: plugin.boot_contract,
        sdk_version: plugin.sdk_version,
        os_type: plugin.os_type.into(),
        os_arch: plugin.os_arch.into(),
        size: plugin.size,
        path: plugin_fixture.path().to_string_lossy().into_owned(),
        checksum: plugin.checksum,
    };
    let south_registry = Arc::new(DashMap::new());
    let north_registry = Arc::new(DashMap::new());
    let south = SouthwardLoader::new(
        Arc::clone(&south_registry),
        Arc::clone(&images),
        host_runtime.clone(),
        LogControlRuntime::new(LoggingControl::default().into()),
    );
    let north = NorthwardLoader::new(
        Arc::clone(&north_registry),
        Arc::clone(&images),
        host_runtime.clone(),
        LogControlRuntime::new(LoggingControl::default().into()),
    );
    for field in [
        "type",
        "version",
        "boot_contract",
        "sdk",
        "os",
        "arch",
        "size",
        "checksum",
    ] {
        let mut changed_driver = expected.clone();
        let mut changed_plugin = model.clone();
        match field {
            "type" => {
                changed_driver.driver_type = "other".into();
                changed_plugin.plugin_type = "other".into();
            }
            "version" => {
                changed_driver.version = "2.0.0".into();
                changed_plugin.version = "2.0.0".into();
            }
            "boot_contract" => {
                changed_driver.boot_contract = "pre-boot".into();
                changed_plugin.boot_contract = "pre-boot".into();
            }
            "sdk" => {
                changed_driver.sdk_version = "2.0.0".into();
                changed_plugin.sdk_version = "2.0.0".into();
            }
            "os" => {
                let alternate = if expected.os_type == OsType::Linux {
                    OsType::Mac
                } else {
                    OsType::Linux
                };
                changed_driver.os_type = alternate;
                changed_plugin.os_type = alternate;
            }
            "arch" => {
                let alternate = if expected.os_arch == OsArch::Arm64 {
                    OsArch::X86_64
                } else {
                    OsArch::Arm64
                };
                changed_driver.os_arch = alternate;
                changed_plugin.os_arch = alternate;
            }
            "size" => {
                changed_driver.size += 1;
                changed_plugin.size += 1;
            }
            "checksum" => {
                changed_driver.checksum = "f".repeat(64);
                changed_plugin.checksum = "f".repeat(64);
            }
            _ => unreachable!("closed test cases"),
        }
        let south_error = south
            .load_driver_library(
                driver_fixture.path(),
                1,
                SourceType::Custom,
                &changed_driver,
            )
            .await
            .expect_err("must reject before aborting runtime");
        let north_error = north
            .load_library(plugin_fixture.path(), 1, &changed_plugin)
            .await
            .expect_err("must reject before aborting runtime");
        for message in [south_error.to_string(), north_error.to_string()] {
            assert!(
                message.contains("differs")
                    || message.contains("do not match")
                    || (field == "boot_contract" && message.contains("boot contract")),
                "{field}: {message}"
            );
        }
        assert!(south_registry.is_empty());
        assert!(north_registry.is_empty());
    }
    let mut builtin = model.clone();
    builtin.source = SourceType::BuiltIn;
    let south_error = south
        .load_driver_library(driver_fixture.path(), 1, SourceType::BuiltIn, &expected)
        .await
        .expect_err("built-in driver requires the host release cohort");
    let north_error = north
        .load_library(plugin_fixture.path(), 1, &builtin)
        .await
        .expect_err("built-in plugin requires the host release cohort");
    for message in [south_error.to_string(), north_error.to_string()] {
        assert!(message.contains("build identity mismatch"), "{message}");
    }
    let south_error = south
        .load_driver_library(driver_fixture.path(), 1, SourceType::Custom, &expected)
        .await
        .expect_err("metadata-only driver has no native logger");
    let north_error = north
        .load_library(plugin_fixture.path(), 1, &model)
        .await
        .expect_err("metadata-only plugin has no native logger");
    for message in [south_error.to_string(), north_error.to_string()] {
        assert!(message.contains("missing log capability"), "{message}");
    }
    assert!(south_registry.is_empty());
    assert!(north_registry.is_empty());
    assert_eq!(
        images.stats()?.images,
        2,
        "both sources reuse the two immutable role mappings"
    );
    Ok(())
}
