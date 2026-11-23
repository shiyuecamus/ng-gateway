#![cfg(any(target_os = "linux", target_os = "macos"))]

#[path = "../../ng-gateway-sdk/tests/support/native_budget.rs"]
mod native_budget;

use dashmap::DashMap;
use ng_gateway_core::{northward::loader::NorthwardLoader, southward::loader::SouthwardLoader};
use ng_gateway_models::{
    domain::driver::DriverArtifactIdentity,
    entities::plugin::Model as PluginModel,
    enums::common::{OsArch, OsType, SourceType},
};
use ng_gateway_sdk::{
    northward::probe::probe_north_library,
    plugin_identity::resident::{NativeImageLimits, NativeImageRegistry},
    sdk::{SDK_BOOT_CONTRACT, SDK_BUILD_ID, SDK_VERSION},
    southward::probe::probe_driver_library,
};
use std::{fs, process::Command, sync::Arc};

#[tokio::test]
async fn complete_persisted_metadata_is_verified_before_native_runtime_or_factory(
) -> Result<(), Box<dyn std::error::Error>> {
    let temporary = tempfile::tempdir()?;
    let source = temporary.path().join("metadata.rs");
    let library = temporary
        .path()
        .join(format!("metadata.{}", std::env::consts::DLL_EXTENSION));
    let mut code = String::new();
    for prefix in ["ng_driver", "ng_plugin"] {
        code.push_str(&format!("#[no_mangle] pub extern \"C\" fn {prefix}_boot_contract() -> *const u8 {{ {contract:?}.as_ptr() }}\n", contract=format!("{SDK_BOOT_CONTRACT}\0")));
        for (suffix, value) in [
            ("sdk_version", SDK_VERSION),
            ("build_id", SDK_BUILD_ID),
            ("type", "identity-fixture"),
            ("name", "metadata fixture"),
            ("description", "native initialization aborts"),
            ("version", "1.0.0"),
        ] {
            code.push_str(&format!("#[no_mangle] pub extern \"C\" fn {prefix}_{suffix}() -> *const u8 {{ {value:?}.as_ptr() }}\n", value=format!("{value}\0")));
        }
        let metadata = if prefix == "ng_driver" {
            r#"{"channel":[],"device":[],"point":[],"action":[]}"#
        } else {
            "[]"
        };
        code.push_str(&format!("#[no_mangle] pub unsafe extern \"C\" fn {prefix}_metadata_json_ptr(ptr: *mut *const u8, len: *mut usize) {{ let value = {metadata:?}; *ptr = value.as_ptr(); *len = value.len(); }}\n"));
        for suffix in ["set_log_sink", "init_tracing", "set_max_level"] {
            code.push_str(&format!("#[no_mangle] pub extern \"C\" fn {prefix}_{suffix}() {{ std::process::abort() }}\n"));
        }
    }
    for kind in ["driver", "plugin"] {
        code.push_str(&format!("#[no_mangle] pub extern \"C\" fn create_{kind}_factory() {{ std::process::abort() }}\n"));
    }
    fs::write(&source, code)?;
    let compilation = Command::new("rustc")
        .args(["--edition=2021", "--crate-type=cdylib"])
        .arg(&source)
        .arg("-o")
        .arg(&library)
        .output()?;
    assert!(
        compilation.status.success(),
        "{}",
        String::from_utf8_lossy(&compilation.stderr)
    );
    let images = NativeImageRegistry::process(
        NativeImageLimits {
            max_images: 1,
            max_total_bytes: 64 * 1024 * 1024,
            max_image_bytes: 64 * 1024 * 1024,
            max_concurrent_loads: 1,
        },
        &native_budget::original(),
        tokio::runtime::Handle::current().metrics().num_workers(),
    )?;
    let driver = probe_driver_library(Arc::clone(&images), &library).await?;
    let plugin = probe_north_library(Arc::clone(&images), &library).await?;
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
    let model = PluginModel {
        id: 1,
        name: plugin.name,
        description: plugin.description,
        plugin_type: plugin.plugin_type,
        source: SourceType::BuiltIn,
        version: plugin.version,
        boot_contract: plugin.boot_contract,
        sdk_version: plugin.sdk_version,
        os_type: plugin.os_type.into(),
        os_arch: plugin.os_arch.into(),
        size: plugin.size,
        path: library.to_string_lossy().into_owned(),
        checksum: plugin.checksum,
        metadata: serde_json::Value::Null,
        created_at: None,
        updated_at: None,
    };
    let south_registry = Arc::new(DashMap::new());
    let north_registry = Arc::new(DashMap::new());
    let south = SouthwardLoader::new(Arc::clone(&south_registry), Arc::clone(&images));
    let north = NorthwardLoader::new(Arc::clone(&north_registry), Arc::clone(&images));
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
            .load_driver_library(&library, 1, &changed_driver)
            .await
            .expect_err("must reject before aborting runtime");
        let north_error = north
            .load_library(&library, 1, &changed_plugin)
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
    assert_eq!(
        images.stats()?.images,
        1,
        "both probes and all rejected loads reuse one immutable mapping"
    );
    Ok(())
}
