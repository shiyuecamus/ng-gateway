//! The verified factory enumerates its own capabilities without creating an instance.

use ng_gateway_domain::{
    domain::native_artifact::{NativeImageError, NativeImageLimits, PluginKind},
    enums::common::SourceType,
};
use ng_gateway_native::{
    budget::HostBudgetProvider,
    factory::{FactoryError, NativeFactory},
    plugin_identity::resident::{ExpectedImage, NativeImageRegistry},
};
use ng_gateway_runtime::admission::ByteBudget;
use ng_gateway_sdk::{ffi::abi::NG_STATUS_RESOURCE_LIMIT, northward::opcua_server::CAPABILITIES};
use std::{num::NonZeroU32, path::PathBuf};

#[tokio::test]
#[ignore = "requires separately compiled OPC UA Server and ThingsBoard product images"]
async fn factory_manifest_uses_original_definitions_and_host_storage(
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let opcua = PathBuf::from(
        std::env::var_os("NG_PHASE01_OPCUA_SERVER_IMAGE").ok_or("missing OPC UA Server image")?,
    );
    let thingsboard = PathBuf::from(
        std::env::var_os("NG_PHASE01_THINGSBOARD_IMAGE").ok_or("missing ThingsBoard image")?,
    );
    let opcua_bytes = opcua.metadata()?.len();
    let thingsboard_bytes = thingsboard.metadata()?.len();
    let original = ByteBudget::try_new(128 * 1024 * 1024)?;
    let images = NativeImageRegistry::process(
        NativeImageLimits {
            max_images: 2,
            max_total_bytes: opcua_bytes
                .checked_add(thingsboard_bytes)
                .ok_or("image byte overflow")?,
            max_image_bytes: opcua_bytes.max(thingsboard_bytes),
            max_concurrent_loads: 1,
        },
        &original,
        1,
    )?;
    for (path, expected) in [(opcua, CAPABILITIES), (thingsboard, &[][..])] {
        let mapped = images.with_image(&path, None, Ok).await?;
        let artifact = ExpectedImage::try_from((mapped.checksum(), i64::try_from(mapped.size())?))?;
        let original = original.clone();
        let (factory, budget) = images
            .with_image(&path, Some(artifact), {
                let original = original.clone();
                move |image| {
                    let budget = HostBudgetProvider::new(&original)
                        .map_err(|error| NativeImageError::Resource(error.kind()))?;
                    let factory = NativeFactory::create(
                        image,
                        PluginKind::Northward,
                        SourceType::BuiltIn,
                        &budget,
                        NonZeroU32::MIN,
                        false,
                    )
                    .map_err(|error| NativeImageError::Initialization(error.to_string()))?;
                    Ok((factory, budget))
                }
            })
            .await?;
        let full = original
            .reserve(original.limit() - original.used_bytes())
            .ok_or("could not fill exact original budget")?;
        if expected.is_empty() {
            assert_eq!(factory.capability_manifest()?.iter().len(), 0);
        } else {
            assert!(matches!(
                factory.capability_manifest(),
                Err(FactoryError::Status(NG_STATUS_RESOURCE_LIMIT))
            ));
        }
        assert_eq!(original.used_bytes(), original.limit());
        drop(full);
        let manifest = factory.capability_manifest()?;
        factory.retire()?;
        assert!(budget.drained());
        let definitions: Vec<_> = manifest.iter().collect();
        assert_eq!(
            serde_json::to_value(&definitions)?,
            serde_json::to_value(expected)?
        );
        let count = definitions.len();
        drop(definitions);
        let retained = original.used_bytes();
        drop(manifest);
        if count > 0 {
            assert!(original.used_bytes() < retained);
        } else {
            assert_eq!(original.used_bytes(), retained);
        }
        println!(
            "OBSERVED_NATIVE_MANIFEST\t{}\t{count}\t{}",
            mapped.checksum(),
            path.display()
        );
    }
    Ok(())
}
