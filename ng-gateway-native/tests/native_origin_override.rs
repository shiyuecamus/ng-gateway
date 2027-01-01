#![cfg(target_os = "macos")]

use ng_gateway_domain::{
    domain::native_artifact::{NativeImageError, NativeImageLimits},
    lifecycle::installation::RuntimePaths,
};
use ng_gateway_native::plugin_identity::resident::NativeImageRegistry;
use ng_gateway_runtime::execution::ProcessMemory;
use ng_gateway_sdk::{
    ffi::abi::NG_PLUGIN_SOUTHWARD,
    sdk::{SDK_BOOT_CONTRACT, SDK_BUILD_ID, SDK_VERSION},
};
use ng_gateway_test_support::{identity::IdentityFixture, native_budget};
use sha2::{Digest, Sha256};
use std::{
    env,
    error::Error as StdError,
    fs,
    path::Path,
    process::Command,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
};

#[test]
fn dyld_search_override_cannot_be_reported_as_the_verified_snapshot(
) -> Result<(), Box<dyn StdError>> {
    let requested = IdentityFixture::compile(
        NG_PLUGIN_SOUTHWARD,
        false,
        SDK_BOOT_CONTRACT,
        SDK_VERSION,
        Some(SDK_BUILD_ID),
        None,
    )?;
    let substitute = IdentityFixture::compile(
        NG_PLUGIN_SOUTHWARD,
        false,
        "pre-boot",
        SDK_VERSION,
        Some(SDK_BUILD_ID),
        None,
    )?;
    let override_directory = tempfile::tempdir()?;
    let digest = hex::encode(Sha256::digest(fs::read(requested.path())?));
    fs::copy(
        substitute.path(),
        override_directory.path().join(format!("{digest}.dylib")),
    )?;
    let result = Command::new(env::current_exe()?)
        .args([
            "--ignored",
            "--exact",
            "origin_override_child",
            "--nocapture",
        ])
        .env("DYLD_LIBRARY_PATH", override_directory.path())
        .env("NG_TEST_NATIVE_ORIGIN_SOURCE", requested.path())
        .output()?;
    assert!(
        result.status.success(),
        "{}\n{}",
        String::from_utf8_lossy(&result.stdout),
        String::from_utf8_lossy(&result.stderr)
    );
    Ok(())
}

#[tokio::test]
#[ignore = "only launched in an isolated process with controlled loader overrides"]
async fn origin_override_child() -> Result<(), Box<dyn StdError>> {
    let source = env::var_os("NG_TEST_NATIVE_ORIGIN_SOURCE").ok_or("missing child source")?;
    let images = NativeImageRegistry::process(
        NativeImageLimits {
            max_images: 2,
            max_total_bytes: 128 * 1024 * 1024,
            max_image_bytes: 64 * 1024 * 1024,
            max_concurrent_loads: 1,
        },
        &ProcessMemory::from(native_budget::original()),
        Default::default(),
        &RuntimePaths::capture(".").expect("absolute test installation root"),
    )?;
    let called = Arc::new(AtomicBool::new(false));
    let witness = Arc::clone(&called);
    let result = images
        .with_image(Path::new(&source), None, move |_| {
            witness.store(true, Ordering::Release);
            Ok(())
        })
        .await;
    assert!(
        matches!(&result,Err(NativeImageError::Identity(message)) if message.contains("instead of the immutable snapshot")),
        "{result:?}"
    );
    assert!(!called.load(Ordering::Acquire));
    assert_eq!(
        images.stats()?.images,
        1,
        "an unexpected mapped image must remain charged and pinned"
    );
    assert!(images
        .with_image(Path::new(&source), None, |_| Ok(()))
        .await
        .is_err());
    assert_eq!(images.stats()?.images, 1);
    Ok(())
}
