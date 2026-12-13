#![forbid(unsafe_code)]
//! Produce one source-bound artifact from one original admitted configuration generation.
use ng_gateway_opcua_codegen::{batch::BatchLimits, prepare_generation};
use ng_gateway_runtime::{admission::ByteBudget, cancellation::Cancellation};
use opcua_codegen::input::{
    context::{GenerationContext, InputLimits},
    snapshot::GenerationInputs,
};
use std::{
    env,
    error::Error as StdError,
    path::Path,
    process::ExitCode,
    time::{Duration, Instant},
};
fn run() -> Result<(), Box<dyn StdError>> {
    let arguments: Vec<_> = env::args_os().skip(1).collect();
    let [configuration, artifact] = arguments.as_slice() else {
        return Err("usage: ng-gateway-opcua-codegen CONFIG_YAML ARTIFACT_JSON".into());
    };
    let budget = ByteBudget::try_new(512 * 1024 * 1024)?;
    let cancellation = Cancellation::scope(None, budget.clone())?;
    let deadline = Instant::now()
        .checked_add(Duration::from_secs(3600))
        .ok_or("generation deadline overflow")?;
    let context = GenerationContext::new(budget, cancellation, deadline)?;
    let inputs =
        GenerationInputs::capture(Path::new(configuration), context, InputLimits::default())?;
    let batch = prepare_generation(
        inputs,
        BatchLimits {
            files: 4096,
            total_bytes: 128 * 1024 * 1024,
            file_bytes: 16 * 1024 * 1024,
            artifact_bytes: 256 * 1024 * 1024,
        },
    )?;
    batch.publish_artifact(Path::new(artifact))?;
    Ok(())
}
fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("code generation failed: {error}");
            ExitCode::FAILURE
        }
    }
}
