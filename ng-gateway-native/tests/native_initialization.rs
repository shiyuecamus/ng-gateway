#![cfg(any(target_os = "linux", target_os = "macos"))]

use ng_gateway_domain::{
    domain::native_artifact::{NativeImageError, NativeImageLimits, PluginKind},
    enums::common::SourceType,
};
use ng_gateway_native::plugin_identity::resident::NativeImageRegistry;
use ng_gateway_sdk::{
    ffi::abi::NG_PLUGIN_SOUTHWARD,
    sdk::{SDK_BOOT_CONTRACT, SDK_BUILD_ID, SDK_VERSION},
};
use ng_gateway_test_support::{identity::IdentityFixture, native_budget};
use std::sync::{
    atomic::{AtomicUsize, Ordering},
    Arc,
};

struct Callback(Arc<AtomicUsize>);
impl Drop for Callback {
    fn drop(&mut self) {
        self.0.fetch_add(1, Ordering::AcqRel);
    }
}

#[tokio::test]
async fn failed_initialization_keeps_callback_and_identity_fence_until_process_exit(
) -> Result<(), Box<dyn std::error::Error>> {
    let first = IdentityFixture::compile(
        NG_PLUGIN_SOUTHWARD,
        SDK_BOOT_CONTRACT,
        SDK_VERSION,
        Some(SDK_BUILD_ID),
        None,
    )?;
    let second = IdentityFixture::compile(
        NG_PLUGIN_SOUTHWARD,
        SDK_BOOT_CONTRACT,
        SDK_VERSION,
        Some(SDK_BUILD_ID),
        None,
    )?;
    let images = NativeImageRegistry::process(
        NativeImageLimits {
            max_images: 2,
            max_total_bytes: 128 * 1024 * 1024,
            max_image_bytes: 64 * 1024 * 1024,
            max_concurrent_loads: 1,
        },
        &native_budget::original(),
        tokio::runtime::Handle::current().metrics().num_workers(),
    )?;
    let first = images.with_image(first.path(), None, Ok).await?;
    let second = images.with_image(second.path(), None, Ok).await?;
    assert_ne!(first.checksum(), second.checksum());
    let drops = Arc::new(AtomicUsize::new(0));
    let attempts = AtomicUsize::new(0);
    let failure = images.initialize::<()>(
        first.as_ref(),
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
        first.as_ref(),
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
    assert!(matches!(
        images.initialize(
            second.as_ref(),
            PluginKind::Southward,
            SourceType::BuiltIn,
            10,
            |_, _| Ok(())
        ),
        Err(NativeImageError::Identity(_))
    ));
    // A failed attempt to rebind the first ID must not seize the second image.
    images.initialize(
        second.as_ref(),
        PluginKind::Southward,
        SourceType::BuiltIn,
        11,
        |_, _| Ok(()),
    )?;
    drop(first);
    drop(second);
    drop(images);
    assert_eq!(drops.load(Ordering::Acquire), 0);
    Ok(())
}
