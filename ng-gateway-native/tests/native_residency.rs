#![cfg(any(target_os = "linux", target_os = "macos"))]

use ng_gateway_domain::{
    domain::native_artifact::{NativeImageError, NativeImageLimits, PluginKind},
    enums::common::SourceType,
};
use ng_gateway_native::plugin_identity::resident::{ExpectedImage, NativeImageRegistry};
use ng_gateway_sdk::{
    ffi::abi::{NgPluginApiV1, NgPluginEntryV1, NG_ABI_MAJOR, NG_PLUGIN_SOUTHWARD},
    sdk::{SDK_BOOT_CONTRACT, SDK_BUILD_ID, SDK_VERSION},
};
use ng_gateway_test_support::{identity::IdentityFixture, native_budget};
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
    entry: NgPluginEntryV1,
}

#[tokio::test]
async fn source_mutation_probe_rejection_cancellation_and_registration_preserve_one_budgeted_owner(
) -> TestResult {
    let valid = IdentityFixture::compile(
        NG_PLUGIN_SOUTHWARD,
        SDK_BOOT_CONTRACT,
        SDK_VERSION,
        Some(SDK_BUILD_ID),
        None,
    )?;
    let rejected = IdentityFixture::compile(
        NG_PLUGIN_SOUTHWARD,
        "pre-boot",
        SDK_VERSION,
        Some(SDK_BUILD_ID),
        None,
    )?;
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
        SourceType::BuiltIn,
        7,
        |image, resources| {
            resources.retain_callback(Callback(Arc::clone(&drops)))?;
            let entry = *unsafe {
                image
                    .library()
                    .get::<NgPluginEntryV1>(b"ng_gateway_plugin_v1\0")
            }
            .map_err(|error| NativeImageError::Load(error.to_string()))?;
            Ok(NativeObject { entry })
        },
    )?;
    assert!(images
        .initialize(
            image.as_ref(),
            PluginKind::Southward,
            SourceType::BuiltIn,
            8,
            |_, _| Ok(NativeObject {
                entry: object.entry
            })
        )
        .is_err());
    let lease = Arc::downgrade(&image);
    drop(image);
    drop(same);
    // SAFETY: The registry keeps this verified image and its entry resident.
    let table =
        unsafe { (object.entry)(NG_ABI_MAJOR, core::mem::size_of::<NgPluginApiV1>() as u32) };
    assert!(!table.is_null());
    let retained = lease.upgrade().ok_or("the original image was retired")?;
    let identity = retained.artifact_identity(PluginKind::Southward, SourceType::BuiltIn)?;
    assert_eq!(identity.boot_contract, SDK_BOOT_CONTRACT);
    drop(retained);
    drop(object);
    assert_eq!(
        drops.load(Ordering::Acquire),
        0,
        "callback context cannot die while its image is resident"
    );

    let error = images
        .probe_driver(rejected.path(), SourceType::BuiltIn)
        .await
        .expect_err("ABI rejection is retained without calling aborting metadata exports");
    assert!(error.to_string().contains("Boot contract mismatch"));
    assert_eq!(
        images.stats()?.images,
        2,
        "a mapped but ABI-rejected probe still consumes capacity"
    );
    let third = IdentityFixture::compile(
        NG_PLUGIN_SOUTHWARD,
        SDK_BOOT_CONTRACT,
        SDK_VERSION,
        Some("different-unloaded-image"),
        None,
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
