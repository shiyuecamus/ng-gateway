#![cfg(any(target_os = "linux", target_os = "macos"))]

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
use std::{error::Error as StdError, fs};
use tempfile::NamedTempFile;

#[tokio::test]
async fn image_and_total_byte_limits_reject_before_mapping_and_duplicates_do_not_charge_again(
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
        "pre-boot",
        SDK_VERSION,
        Some(SDK_BUILD_ID),
        None,
    )?;
    let first_size = fs::metadata(first.path())?.len();
    let second_size = fs::metadata(second.path())?.len();
    let max_image = first_size.max(second_size);
    let images = NativeImageRegistry::process(
        NativeImageLimits {
            max_images: 8,
            max_total_bytes: first_size + second_size - 1,
            max_image_bytes: max_image,
            max_concurrent_loads: 1,
        },
        &ProcessMemory::from(native_budget::original()),
        Default::default(),
        &RuntimePaths::capture(".").expect("absolute test installation root"),
    )?;
    let mut too_large = NamedTempFile::new()?;
    too_large.as_file_mut().set_len(max_image + 1)?;
    assert!(matches!(
        images.with_image(too_large.path(), None, Ok).await,
        Err(NativeImageError::Limit(_))
    ));
    assert_eq!(images.stats()?.images, 0);
    assert_eq!(images.observation()?.refused_image_bytes, 1);
    images.with_image(first.path(), None, Ok).await?;
    let before = images.stats()?;
    assert_eq!(before.artifact_bytes, first_size);
    images.with_image(first.path(), None, Ok).await?;
    assert_eq!(images.stats()?, before);
    assert!(matches!(
        images.with_image(second.path(), None, Ok).await,
        Err(NativeImageError::Limit(_))
    ));
    assert_eq!(images.stats()?, before);
    let stats = images.observation()?;
    assert_eq!(stats.peak_images, 1);
    assert_eq!(stats.peak_bytes, first_size);
    assert_eq!(stats.refused_total_bytes, 1);
    assert_eq!(stats.refused_count, 0);
    Ok(())
}
