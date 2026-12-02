//! The original store retains verified file bytes and committed roles across the C observer.

use super::EngineeringService;
use crate::engineering::tests::{encoded, Validator, SOURCE};
use ng_gateway_domain::{
    authentication::AuthenticationAuthority,
    domain::engineering::{AssetSource, XmlEncoding},
    ports::engineering::Engineering,
    settings::EngineeringSettings,
};
use ng_gateway_native::{
    budget::HostBudgetProvider, engineering_model::EngineeringModelInputProvider,
    engineering_original::EngineeringOriginalProvider,
};
use ng_gateway_sdk::{
    engineering::{model_input::ModelBounds, AssetDigest, Originals, Provenance, ReadContext},
    error::DriverError,
    ffi::{
        budget::HostBudget, engineering_model::NativeEngineeringModelInputs,
        engineering_original::NativeEngineeringOriginals,
    },
};
use std::{
    error::Error,
    fs,
    num::NonZeroU64,
    sync::Arc,
    time::{Duration, Instant},
};
use tokio::runtime::Handle;
use tokio_util::sync::CancellationToken;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn native_scl_model_input_keeps_verified_utf16_bytes_profile_and_limits(
) -> Result<(), Box<dyn Error>> {
    let directory = tempfile::tempdir()?;
    let auth = crate::auth::tests::Fixture::new().await?;
    let principal = auth.ready().await?;
    let settings = EngineeringSettings {
        validator_path: Validator::from_environment()?.path,
        asset_dir: directory.path().join("assets"),
        ..EngineeringSettings::default()
    };
    let service = EngineeringService::new(
        settings.clone(),
        auth.asset_reader(),
        auth.capture_store(),
        Handle::current(),
        Arc::clone(&auth.service) as Arc<dyn AuthenticationAuthority>,
        auth.original_runtime.clone(),
    )
    .await?;
    let exact = encoded(XmlEncoding::Utf16Le);
    let imported = service.import_scl(exact.clone(), principal.clone()).await?;
    let document = service
        .import_document(b"not an SCL model".to_vec(), principal)
        .await?;
    let baseline = service.outputs.available_permits();
    let original = &auth.original_runtime;
    let provider = EngineeringModelInputProvider::new(
        original,
        Handle::current(),
        NonZeroU64::MIN,
        Arc::clone(&service) as Arc<dyn Originals>,
    )?;
    let general = HostBudgetProvider::new(original)?;
    // SAFETY: The original verifier's budget stays published through the guest retain.
    let native_budget = ng_gateway_sdk::admission::ByteBudget::from_host(unsafe {
        HostBudget::from_abi(general.callbacks())
    }?)?;
    // SAFETY: This is the exact installed verifier and original source backing.
    let native =
        unsafe { NativeEngineeringModelInputs::from_abi(provider.callbacks(), &native_budget) }
            .map_err(|code| format!("native SCL verifier refused status {code}"))?;
    let context = || ReadContext {
        deadline: Instant::now() + Duration::from_secs(5),
        cancel: CancellationToken::new(),
        max_bytes: settings.max_input_bytes,
        max_model_bytes: settings.max_model_bytes,
    };
    let input = native.read(imported.digest, context()).await?;
    assert_eq!(input.source.digest, imported.digest);
    assert!(
        matches!(input.source.provenance(), Provenance::Scl { profile } if profile == "2007B4")
    );
    assert_eq!(input.source.bytes.as_ref(), exact);
    let ModelBounds::Scl { limits, .. } = input.bounds else {
        return Err("missing native SCL limits".into());
    };
    assert_eq!(limits.max_model_bytes, settings.max_model_bytes as u64);
    assert!(limits.max_input_bytes < exact.len() as u64);
    let model = ng_engineering_iec61850::scl_input::compile(&input)?;
    assert_eq!(model.servers().len(), 1);
    assert_eq!(model.servers()[0].ied_name.as_deref(), Some("IED1"));
    assert_eq!(service.outputs.available_permits(), baseline - exact.len());
    let alias = input.source.bytes.clone();
    let normalized = limits.max_input_bytes;
    drop(input);
    let mut restricted = context();
    restricted.max_model_bytes -= 1;
    assert!(matches!(
        native.read(imported.digest, restricted).await,
        Err(DriverError::ResourceExhausted { .. })
    ));
    assert!(native.read(document.digest, context()).await.is_err());
    fs::write(
        settings
            .asset_dir
            .join(format!("{}.source", imported.digest)),
        vec![0; exact.len()],
    )?;
    assert!(matches!(
        native.read(imported.digest, context()).await,
        Err(DriverError::ValidationError(_))
    ));
    drop(native);
    drop(provider);
    drop(native_budget);
    drop(general);
    service.shutdown().await?;
    assert_eq!(alias.as_ref(), exact);
    assert_eq!(service.outputs.available_permits(), baseline - exact.len());
    drop(alias);
    assert_eq!(service.outputs.available_permits(), baseline);
    auth.service.stop().await?;
    println!("OBSERVED_NATIVE_SCL_MODEL_INPUT\t{}\t{}\t{normalized}\t2007B4\tverified-utf16-original\tcompiled-canonical-model\trole-model-bound-and-corruption-refused\tlast-byte-owner-retired", imported.digest, exact.len());
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn native_engineering_original_retains_exact_digest_role_and_output_credit(
) -> Result<(), Box<dyn Error>> {
    let directory = tempfile::tempdir()?;
    let auth = crate::auth::tests::Fixture::new().await?;
    let principal = auth.ready().await?;
    let settings = EngineeringSettings {
        validator_path: Validator::from_environment()?.path,
        asset_dir: directory.path().join("assets"),
        ..EngineeringSettings::default()
    };
    let service = EngineeringService::new(
        settings.clone(),
        auth.asset_reader(),
        auth.capture_store(),
        Handle::current(),
        Arc::clone(&auth.service) as Arc<dyn AuthenticationAuthority>,
        auth.original_runtime.clone(),
    )
    .await?;
    let imported = service
        .import_scl(SOURCE.as_bytes().to_vec(), principal.clone())
        .await?;
    let document = b"Opaque engineering supporting bytes\0\xff";
    let supporting = service
        .import_document(document.to_vec(), principal)
        .await?;
    let AssetSource::Scl { profile, .. } = &imported.source else {
        return Err("original catalog did not record SCL provenance".into());
    };
    let baseline = service.outputs.available_permits();
    let budget = auth.original_runtime.clone();
    let provider = EngineeringOriginalProvider::new(
        &budget,
        Handle::current(),
        NonZeroU64::MIN,
        Arc::clone(&service) as Arc<dyn Originals>,
    )?;
    let general = HostBudgetProvider::new(&budget)?;
    // SAFETY: The installed host retains this original domain while the guest acquires it.
    let native_budget = ng_gateway_sdk::admission::ByteBudget::from_host(unsafe {
        HostBudget::from_abi(general.callbacks())
    }?)?;
    // SAFETY: The configured original service remains published until the guest retains it.
    let native =
        unsafe { NativeEngineeringOriginals::from_abi(provider.callbacks(), &native_budget) }
            .map_err(|code| format!("host engineering reader refused status {code}"))?;
    let context = || ReadContext {
        deadline: Instant::now() + Duration::from_secs(5),
        cancel: CancellationToken::new(),
        max_bytes: settings.max_input_bytes,
        max_model_bytes: settings.max_model_bytes,
    };
    let original = native.read(imported.digest, context()).await?;
    assert_eq!(original.digest, imported.digest);
    assert!(
        matches!(original.provenance(), Provenance::Scl { profile: value } if value == profile)
    );
    assert_eq!(original.bytes.as_ref(), SOURCE.as_bytes());
    assert_eq!(service.outputs.available_permits(), baseline - SOURCE.len());
    let alias = original.bytes.clone();
    drop(original);
    let result = native.read(supporting.digest, context()).await?;
    assert_eq!(result.digest, supporting.digest);
    assert!(matches!(result.provenance(), Provenance::Document));
    assert_eq!(result.bytes.as_ref(), document);
    assert_eq!(
        service.outputs.available_permits(),
        baseline - SOURCE.len() - document.len()
    );
    drop(result);
    assert_eq!(service.outputs.available_permits(), baseline - SOURCE.len());

    let mut small = context();
    small.max_bytes = SOURCE.len() - 1;
    assert!(matches!(
        native.read(imported.digest, small).await,
        Err(DriverError::ResourceExhausted { .. })
    ));
    let mut expired = context();
    expired.deadline = Instant::now();
    assert!(matches!(
        native.read(imported.digest, expired).await,
        Err(DriverError::Timeout(_))
    ));
    let cancelled = context();
    cancelled.cancel.cancel();
    assert!(matches!(
        native.read(imported.digest, cancelled).await,
        Err(DriverError::ServiceUnavailable)
    ));
    assert!(matches!(
        native.read(AssetDigest::from([0xD1; 32]), context()).await,
        Err(DriverError::ValidationError(_))
    ));
    fs::write(
        settings
            .asset_dir
            .join(format!("{}.source", imported.digest)),
        vec![0xFF; SOURCE.len()],
    )?;
    assert!(matches!(
        native.read(imported.digest, context()).await,
        Err(DriverError::ValidationError(_))
    ));
    provider.close();
    assert!(matches!(
        native.read(supporting.digest, context()).await,
        Err(DriverError::ServiceUnavailable)
    ));
    drop(native);
    drop(provider);
    drop(native_budget);
    drop(general);
    service.shutdown().await?;
    assert_eq!(alias.as_ref(), SOURCE.as_bytes());
    assert_eq!(service.outputs.available_permits(), baseline - SOURCE.len());
    drop(alias);
    assert_eq!(service.outputs.available_permits(), baseline);
    auth.service.stop().await?;
    println!("OBSERVED_NATIVE_ENGINEERING_ORIGINALS\t{}\t{}\tdurable-scl-and-document-roles\twrong-digest-over-capacity-expiry-cancellation-and-corruption-refused\tlast-alias-returned-original-output", imported.digest, SOURCE.len());
    Ok(())
}
