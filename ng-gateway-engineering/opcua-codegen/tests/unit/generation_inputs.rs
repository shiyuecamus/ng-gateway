//! Disk-backed test recipes use the same capture and authority path as the CLI.
use ng_gateway_runtime::{admission::ByteBudget, cancellation::Cancellation};
use opcua_codegen::{
    input::{
        context::{GenerationContext, InputLimits},
        snapshot::GenerationInputs,
        source::{SourceDeclaration, SourceDigest, SourceFormat},
    },
    CodeGenConfig,
};
use sha2::{Digest, Sha256};
use std::{
    error::Error as StdError,
    fs,
    path::Path,
    time::{Duration, Instant},
};

pub(crate) fn context() -> Result<GenerationContext, Box<dyn StdError>> {
    let budget = {
        let root = ByteBudget::control_bytes().expect("test root layout");
        ByteBudget::try_new(
            root.checked_add(32 * 1024 * 1024)
                .expect("test quota total"),
        )
        .expect("test budget admission")
    };
    let cancellation = Cancellation::scope(None, budget.clone())?;
    Ok(GenerationContext::new(
        budget,
        cancellation,
        Instant::now() + Duration::from_secs(60),
    )?)
}

pub(crate) fn capture(
    root: &Path,
    config: &CodeGenConfig,
) -> Result<GenerationInputs, Box<dyn StdError>> {
    let path = root.join("recipe.json");
    fs::write(&path, serde_json::to_vec(config)?)?;
    Ok(GenerationInputs::capture(
        &path,
        context()?,
        InputLimits::default(),
    )?)
}

pub(crate) fn empty_inputs(root: &Path) -> Result<GenerationInputs, Box<dyn StdError>> {
    let path = root.join("batch-fixture.json");
    if !path.exists() {
        fs::write(&path, serde_json::to_vec(&CodeGenConfig::default())?)?;
    }
    Ok(GenerationInputs::capture(
        &path,
        context()?,
        InputLimits::default(),
    )?)
}

pub(crate) fn node_ids(root: &Path) -> Result<SourceDeclaration, Box<dyn StdError>> {
    Ok(SourceDeclaration {
        id: "ids".to_owned(),
        format: SourceFormat::NodeIds,
        path: "nodes.csv".into(),
        sha256: hex::encode(Sha256::digest(fs::read(root.join("nodes.csv"))?))
            .parse::<SourceDigest>()?,
    })
}
