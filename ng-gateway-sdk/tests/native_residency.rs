#![cfg(any(target_os = "linux", target_os = "macos"))]

#[path = "support/native_budget.rs"]
mod native_budget;

#[path = "support/identity_fixture.rs"]
mod identity_fixture;

use identity_fixture::IdentityFixture;
use ng_gateway_sdk::{
    plugin_identity::{
        resident::{ExpectedImage, NativeImageError, NativeImageLimits, NativeImageRegistry},
        PluginKind,
    },
    sdk::{SDK_BOOT_CONTRACT, SDK_BUILD_ID, SDK_VERSION},
    southward::probe::probe_driver_library,
};
use std::{
    fs,
    sync::{
        atomic::{AtomicUsize, Ordering},
        Arc,
    },
    time::Duration,
};
use tokio::sync::oneshot;

type TestResult = Result<(), Box<dyn std::error::Error>>;
struct Callback(Arc<AtomicUsize>);
impl Drop for Callback {
    fn drop(&mut self) {
        self.0.fetch_add(1, Ordering::AcqRel);
    }
}
struct NativeObject {
    read_contract: unsafe extern "C" fn() -> *const std::ffi::c_char,
}

#[tokio::test]
async fn source_mutation_probe_rejection_cancellation_and_registration_preserve_one_budgeted_owner(
) -> TestResult {
    let valid = IdentityFixture::compile(SDK_BOOT_CONTRACT, SDK_VERSION, Some(SDK_BUILD_ID))?;
    let rejected = IdentityFixture::compile("pre-boot", SDK_VERSION, Some(SDK_BUILD_ID))?;
    let oversized_policy = NativeImageLimits {
        max_images: 2,
        max_total_bytes: 128 * 1024 * 1024,
        max_image_bytes: 64 * 1024 * 1024,
        max_concurrent_loads: 1,
    };
    assert!(matches!(
        NativeImageRegistry::process(oversized_policy.clone(), &native_budget::original(), 0),
        Err(NativeImageError::Configuration(_))
    ));
    let images = NativeImageRegistry::process(
        oversized_policy.clone(),
        &native_budget::original(),
        tokio::runtime::Handle::current().metrics().num_workers(),
    )?;
    let image = images.with_image(valid.path(), None, Ok).await?;
    let expected = ExpectedImage::try_from((image.checksum(), image.size() as i64))?;
    assert_eq!(images.stats()?.images, 1);
    let same = images
        .with_image(valid.path(), Some(expected.clone()), Ok)
        .await?;
    assert!(Arc::ptr_eq(&image, &same));

    // The bytes behind the caller's mutable source name are no longer authority.
    fs::copy(rejected.path(), valid.path())?;
    let same = images.with_image(valid.path(), Some(expected), Ok).await?;
    assert!(Arc::ptr_eq(&image, &same));
    let drops = Arc::new(AtomicUsize::new(0));
    let object = images.initialize(
        image.as_ref(),
        PluginKind::Southward,
        7,
        |image, resources| {
            resources.retain_callback(Callback(Arc::clone(&drops)))?;
            let read_contract = *unsafe {
                image
                    .library()
                    .get::<unsafe extern "C" fn() -> *const std::ffi::c_char>(
                        b"ng_driver_boot_contract",
                    )
            }
            .map_err(|error| NativeImageError::Load(error.to_string()))?;
            Ok(NativeObject { read_contract })
        },
    )?;
    let contract = unsafe { std::ffi::CStr::from_ptr((object.read_contract)()) };
    assert_eq!(contract.to_str()?, SDK_BOOT_CONTRACT);
    assert!(images
        .initialize(image.as_ref(), PluginKind::Southward, 8, |_, _| Ok(
            NativeObject {
                read_contract: object.read_contract
            }
        ))
        .is_err());
    drop(image);
    drop(same);
    drop(object);
    assert_eq!(
        drops.load(Ordering::Acquire),
        0,
        "callback context cannot die while its image is resident"
    );

    let error = probe_driver_library(Arc::clone(&images), rejected.path())
        .await
        .expect_err("ABI rejection is retained without calling aborting metadata exports");
    assert!(error.to_string().contains("Boot contract mismatch"));
    assert_eq!(
        images.stats()?.images,
        2,
        "a mapped but ABI-rejected probe still consumes capacity"
    );
    let third = IdentityFixture::compile(
        SDK_BOOT_CONTRACT,
        SDK_VERSION,
        Some("different-unloaded-image"),
    )?;
    let before = images.stats()?;
    assert!(matches!(
        images.with_image(third.path(), None, Ok).await,
        Err(NativeImageError::Limit(_))
    ));
    assert_eq!(images.stats()?, before);
    assert_eq!(images.observation()?.refused_count, 1);

    let (started_tx, started_rx) = oneshot::channel();
    let (finish_tx, finish_rx) = std::sync::mpsc::channel();
    let owner = Arc::clone(&images);
    let path = rejected.path().to_path_buf();
    let caller = tokio::spawn(async move {
        owner
            .with_image(&path, None, move |_| {
                let _ = started_tx.send(());
                finish_rx
                    .recv()
                    .map_err(|error| NativeImageError::Owner(error.to_string()))?;
                Ok(())
            })
            .await
    });
    started_rx.await?;
    caller.abort();
    assert!(matches!(caller.await,Err(error) if error.is_cancelled()));
    assert_eq!(images.stats()?.active_loads, 1);
    assert!(matches!(
        images.with_image(rejected.path(), None, Ok).await,
        Err(NativeImageError::Limit(_))
    ));
    let charged = images.observation()?;
    assert_eq!(charged.active.active_loads, 1);
    assert_eq!(charged.peak_loads, 1);
    assert_eq!(charged.refused_loads, 1);
    finish_tx.send(())?;
    tokio::time::timeout(Duration::from_secs(1), async {
        while images.stats().expect("registry accounting").active_loads != 0 {
            tokio::task::yield_now().await;
        }
    })
    .await?;
    assert_eq!(drops.load(Ordering::Acquire), 0);
    let after = images.observation()?;
    assert_eq!(after.active.active_loads, 0);
    assert_eq!(after.owner_id, charged.owner_id);
    assert_eq!(after.active.images, 2);
    let applied_workers = tokio::runtime::Handle::current().metrics().num_workers();
    assert!(matches!(
        NativeImageRegistry::process(
            oversized_policy.clone(),
            &native_budget::original(),
            applied_workers
                .checked_add(1)
                .ok_or("worker policy overflow")?,
        ),
        Err(NativeImageError::Configuration(_))
    ));
    let mut changed = oversized_policy;
    changed.max_images = 3;
    assert!(NativeImageRegistry::process(
        changed,
        &native_budget::original(),
        tokio::runtime::Handle::current().metrics().num_workers(),
    )
    .is_err());
    Ok(())
}
