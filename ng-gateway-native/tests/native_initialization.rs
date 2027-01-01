#![cfg(any(target_os = "linux", target_os = "macos"))]

use ng_gateway_domain::{
    domain::native_artifact::{
        NativeImageError, NativeImageLimits, PluginKind, PluginRuntimeLimits,
    },
    enums::common::SourceType,
    lifecycle::installation::RuntimePaths,
};
use ng_gateway_native::plugin_identity::resident::NativeImageRegistry;
use ng_gateway_runtime::execution::ProcessMemory;
use ng_gateway_sdk::{
    ffi::abi::NG_PLUGIN_SOUTHWARD,
    sdk::{SDK_BOOT_CONTRACT, SDK_BUILD_ID, SDK_VERSION},
};
use ng_gateway_test_support::{identity::IdentityFixture, native_budget};
use std::{
    error::Error as StdError,
    sync::{
        atomic::{AtomicUsize, Ordering},
        Arc,
    },
};

struct Callback(Arc<AtomicUsize>);
impl Drop for Callback {
    fn drop(&mut self) {
        self.0.fetch_add(1, Ordering::AcqRel);
    }
}

#[tokio::test]
async fn failed_initialization_keeps_callback_and_identity_fence_until_process_exit(
) -> Result<(), Box<dyn StdError>> {
    let first = IdentityFixture::compile(
        NG_PLUGIN_SOUTHWARD,
        false,
        SDK_BOOT_CONTRACT,
        SDK_VERSION,
        Some(SDK_BUILD_ID),
        None,
    )?;
    let second = IdentityFixture::compile(
        NG_PLUGIN_SOUTHWARD,
        false,
        SDK_BOOT_CONTRACT,
        SDK_VERSION,
        Some(SDK_BUILD_ID),
        None,
    )?;
    let third = IdentityFixture::compile(
        NG_PLUGIN_SOUTHWARD,
        false,
        SDK_BOOT_CONTRACT,
        SDK_VERSION,
        Some(SDK_BUILD_ID),
        None,
    )?;
    let images = NativeImageRegistry::process(
        NativeImageLimits {
            max_images: 3,
            max_total_bytes: 128 * 1024 * 1024,
            max_image_bytes: 64 * 1024 * 1024,
            max_concurrent_loads: 1,
        },
        &ProcessMemory::from(native_budget::original()),
        PluginRuntimeLimits {
            max_runtimes: 2,
            ..Default::default()
        },
        &RuntimePaths::capture(".").expect("absolute test installation root"),
    )?;
    let first = images.with_image(first.path(), None, Ok).await?;
    let second = images.with_image(second.path(), None, Ok).await?;
    let third = images.with_image(third.path(), None, Ok).await?;
    assert_eq!(
        (images.stats()?.images, images.stats()?.bound_runtimes),
        (3, 0)
    );
    assert_ne!(first.checksum(), second.checksum());
    let drops = Arc::new(AtomicUsize::new(0));
    let attempts = AtomicUsize::new(0);
    let failure = images.initialize::<()>(
        &first,
        PluginKind::Southward,
        SourceType::BuiltIn,
        10,
        |_, resources| {
            attempts.fetch_add(1, Ordering::AcqRel);
            resources.retain_callback(Callback(Arc::clone(&drops)))?;
            Err(NativeImageError::Initialization(
                "after callback install".into(),
            ))
        },
    );
    assert!(matches!(failure, Err(NativeImageError::Initialization(_))));
    let repeated = images.initialize(
        &first,
        PluginKind::Southward,
        SourceType::BuiltIn,
        10,
        |_, _| {
            attempts.fetch_add(1, Ordering::AcqRel);
            Ok(())
        },
    );
    assert!(matches!(repeated, Err(NativeImageError::Initialization(_))));
    assert_eq!(attempts.load(Ordering::Acquire), 1);
    assert_eq!(images.stats()?.bound_runtimes, 1);
    assert!(matches!(
        images.initialize(
            &second,
            PluginKind::Southward,
            SourceType::BuiltIn,
            10,
            |_, _| Ok(())
        ),
        Err(NativeImageError::Identity(_))
    ));
    // A failed attempt to rebind the first ID must not seize the second image.
    let registered = images.initialize(
        &second,
        PluginKind::Southward,
        SourceType::BuiltIn,
        11,
        |_, _| Ok(()),
    )?;
    let reused = images.initialize(
        &second,
        PluginKind::Southward,
        SourceType::BuiltIn,
        11,
        |_, _| {
            Err::<(), _>(NativeImageError::Initialization(
                "repeated initialization".into(),
            ))
        },
    )?;
    assert!(Arc::ptr_eq(&registered, &reused));
    let refused = images.initialize(
        &third,
        PluginKind::Southward,
        SourceType::BuiltIn,
        12,
        |_, _| {
            attempts.fetch_add(1, Ordering::AcqRel);
            Ok(())
        },
    );
    assert!(matches!(
        refused,
        Err(NativeImageError::RuntimeSlots { limit: 2 })
    ));
    assert_eq!(attempts.load(Ordering::Acquire), 1);
    let observed = images.observation()?;
    assert_eq!(
        (observed.active.bound_runtimes, observed.refused_runtimes),
        (2, 1)
    );
    drop(first);
    drop(second);
    drop(images);
    assert_eq!(drops.load(Ordering::Acquire), 0);
    Ok(())
}
