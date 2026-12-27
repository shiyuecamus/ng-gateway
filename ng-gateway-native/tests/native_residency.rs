#![cfg(any(target_os = "linux", target_os = "macos"))]

use ng_gateway_domain::{
    domain::native_artifact::{
        NativeImageError, NativeImageLimits, PluginKind, PluginRuntimeLimits,
    },
    enums::common::SourceType,
    lifecycle::installation::RuntimePaths,
};
use ng_gateway_native::plugin_identity::resident::{ExpectedImage, NativeImageRegistry};
use ng_gateway_sdk::{
    ffi::abi::{NG_PLUGIN_SOUTHWARD, NG_STATUS_INVALID_BUFFER, NG_STATUS_OK},
    sdk::{SDK_BOOT_CONTRACT, SDK_BUILD_ID, SDK_VERSION},
};
use ng_gateway_test_support::{identity::IdentityFixture, native_budget};
use std::{
    error::Error as StdError,
    fs,
    sync::{
        atomic::{AtomicUsize, Ordering},
        mpsc, Arc,
    },
    time::Duration,
};
use tokio::{
    runtime::Builder,
    sync::oneshot,
    task,
    time::{self, Instant},
};

type TestResult = Result<(), Box<dyn StdError>>;
struct Callback(Arc<AtomicUsize>);
impl Drop for Callback {
    fn drop(&mut self) {
        self.0.fetch_add(1, Ordering::AcqRel);
    }
}
struct NativeObject {
    log_level: unsafe extern "C" fn(u8) -> u32,
}

#[test]
fn source_mutation_probe_rejection_cancellation_and_registration_preserve_one_budgeted_owner(
) -> TestResult {
    // Keep the current-thread test runtime explicit so every unsafe token in
    // these assertions maps to the reviewed source on every supported host.
    Builder::new_current_thread()
        .enable_all()
        .build()?
        .block_on(async {
            let valid = IdentityFixture::compile(
                NG_PLUGIN_SOUTHWARD,
                true,
                SDK_BOOT_CONTRACT,
                SDK_VERSION,
                Some(SDK_BUILD_ID),
                None,
            )?;
            let rejected = IdentityFixture::compile(
                NG_PLUGIN_SOUTHWARD,
                false,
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
                NativeImageRegistry::process(
                    oversized_policy.clone(),
                    &ng_gateway_runtime::execution::ProcessMemory::from(native_budget::original()),
                    PluginRuntimeLimits {
                        worker_threads: 0,
                        ..Default::default()
                    },
                    &RuntimePaths::capture(".").expect("absolute test installation root")
                ),
                Err(NativeImageError::Configuration(_))
            ));
            let images = NativeImageRegistry::process(
                oversized_policy.clone(),
                &ng_gateway_runtime::execution::ProcessMemory::from(native_budget::original()),
                Default::default(),
                &RuntimePaths::capture(".").expect("absolute test installation root"),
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
                &image,
                PluginKind::Southward,
                SourceType::BuiltIn,
                7,
                |grant, resources| {
                    resources.retain_callback(Callback(Arc::clone(&drops)))?;
                    Ok(NativeObject {
                        log_level: grant.log_callbacks()?.set_max_level,
                    })
                },
            )?;
            assert!(images
                .initialize(
                    &image,
                    PluginKind::Southward,
                    SourceType::BuiltIn,
                    8,
                    |_, _| Ok(NativeObject {
                        log_level: object.log_level
                    })
                )
                .is_err());
            let lease = Arc::downgrade(&image);
            drop(image);
            drop(same);
            // SAFETY: The registered image and the verified function outlive every external mapping handle.
            assert_eq!(unsafe { (object.log_level)(3) }, NG_STATUS_OK);
            // SAFETY: The fixture checks the level without dereferencing any caller memory.
            assert_eq!(unsafe { (object.log_level)(255) }, NG_STATUS_INVALID_BUFFER);
            let retained = lease.upgrade().ok_or("the original image was retired")?;
            let identity =
                retained.artifact_identity(PluginKind::Southward, SourceType::BuiltIn)?;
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
                false,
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
            let (finish_tx, finish_rx) = mpsc::channel();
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
            time::timeout(Duration::from_secs(1), async {
                while images.stats().expect("registry accounting").active_loads != 0 {
                    task::yield_now().await;
                }
            })
            .await?;
            assert_eq!(drops.load(Ordering::Acquire), 0);
            let after = images.observation()?;
            assert_eq!(after.active.active_loads, 0);
            assert_eq!(after.owner_id, charged.owner_id);
            assert_eq!(after.active.images, 2);
            assert!(matches!(
                NativeImageRegistry::process(
                    oversized_policy.clone(),
                    &ng_gateway_runtime::execution::ProcessMemory::from(native_budget::original()),
                    PluginRuntimeLimits {
                        max_blocking_threads: 3,
                        ..Default::default()
                    },
                    &RuntimePaths::capture(".").expect("absolute test installation root")
                ),
                Err(NativeImageError::Configuration(_))
            ));
            let mut changed = oversized_policy;
            changed.max_images = 3;
            assert!(NativeImageRegistry::process(
                changed,
                &ng_gateway_runtime::execution::ProcessMemory::from(native_budget::original()),
                Default::default(),
                &RuntimePaths::capture(".").expect("absolute test installation root")
            )
            .is_err());
            let stop = Instant::now() + Duration::from_secs(2);
            images.retire_log_producers(stop).await?;
            images
                .retire_log_producers(stop + Duration::from_secs(60))
                .await?;
            assert!(matches!(
                images.with_image(rejected.path(), None, Ok).await,
                Err(NativeImageError::Owner(_))
            ));
            assert_eq!(images.stats()?.bound_runtimes, 1);
            Ok(())
        })
}
