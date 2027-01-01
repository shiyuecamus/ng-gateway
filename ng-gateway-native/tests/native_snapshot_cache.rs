#![cfg(any(target_os = "linux", target_os = "macos"))]

use ng_gateway_domain::{
    domain::native_artifact::NativeImageLimits, lifecycle::installation::RuntimePaths,
};
use ng_gateway_native::plugin_identity::resident::NativeImageRegistry;
use ng_gateway_runtime::execution::ProcessMemory;
use ng_gateway_sdk::{
    ffi::abi::NG_PLUGIN_SOUTHWARD,
    sdk::{SDK_BOOT_CONTRACT, SDK_BUILD_ID, SDK_VERSION},
};
use ng_gateway_test_support::{identity::IdentityFixture, native_budget};
use std::{
    env,
    error::Error as StdError,
    fs::{self, OpenOptions, Permissions},
    os::unix::fs::PermissionsExt,
    path::Path,
    process::Command,
};

type TestResult = Result<(), Box<dyn StdError>>;

fn run_child(temporary_root: &Path, source: &Path) -> TestResult {
    let result = Command::new(env::current_exe()?)
        .args(["--ignored", "--exact", "snapshot_cache_child"])
        .env("TMPDIR", temporary_root)
        .env("NG_TEST_NATIVE_CACHE_SOURCE", source)
        .output()?;
    assert!(
        result.status.success(),
        "{}\n{}",
        String::from_utf8_lossy(&result.stdout),
        String::from_utf8_lossy(&result.stderr)
    );
    Ok(())
}

#[test]
fn stale_snapshot_cleanup_never_removes_another_live_process_lease() -> TestResult {
    let temporary_root = tempfile::tempdir()?;
    let fixture = IdentityFixture::compile(
        NG_PLUGIN_SOUTHWARD,
        false,
        SDK_BOOT_CONTRACT,
        SDK_VERSION,
        Some(SDK_BUILD_ID),
        None,
    )?;
    let cache = temporary_root
        .path()
        // SAFETY: The effective user ID query takes no pointer arguments.
        .join(format!("ng-gateway-native-images-{}", unsafe {
            libc::geteuid()
        }));
    fs::create_dir(&cache)?;
    fs::set_permissions(&cache, Permissions::from_mode(0o700))?;
    let active = cache.join("load-live");
    let stale = cache.join("load-abandoned");
    let partial = cache.join("load-interrupted-before-lease");
    for directory in [&active, &stale, &partial] {
        fs::create_dir(directory)?;
        fs::write(directory.join("artifact.dylib"), b"orphan snapshot")?;
    }
    fs::write(stale.join("owner.lock"), b"")?;
    let owner = OpenOptions::new()
        .read(true)
        .write(true)
        .create_new(true)
        .open(active.join("owner.lock"))?;
    owner.lock()?;
    run_child(temporary_root.path(), fixture.path())?;
    assert!(active.join("artifact.dylib").exists());
    assert!(!stale.exists());
    assert!(!partial.exists());
    assert_eq!(
        fs::read_dir(&cache)?.count(),
        2,
        "only active lease and coordination file remain after Unix unlink"
    );
    drop(owner);
    run_child(temporary_root.path(), fixture.path())?;
    assert!(!active.exists());
    assert_eq!(
        fs::read_dir(&cache)?.count(),
        1,
        "no per-process static destructor is needed to reclaim snapshots"
    );
    Ok(())
}

#[tokio::test]
#[ignore = "launched by the parent test with an isolated snapshot directory"]
async fn snapshot_cache_child() -> TestResult {
    let source =
        env::var_os("NG_TEST_NATIVE_CACHE_SOURCE").ok_or("test source was not provided")?;
    let images = NativeImageRegistry::process(
        NativeImageLimits {
            max_images: 1,
            max_total_bytes: 64 * 1024 * 1024,
            max_image_bytes: 64 * 1024 * 1024,
            max_concurrent_loads: 1,
        },
        &ProcessMemory::from(native_budget::original()),
        Default::default(),
        &RuntimePaths::capture(".").expect("absolute test installation root"),
    )?;
    images
        .with_image(Path::new(&source), None, |_| Ok(()))
        .await?;
    Ok(())
}
