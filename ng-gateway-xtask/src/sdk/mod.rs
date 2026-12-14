//! Keep SDK publication separate from product release packaging.
use crate::{run_verifier, workspace_root};
pub(crate) mod contract;
mod qualification;
use anyhow::Result as AnyhowResult;
use clap::Subcommand;

#[derive(Subcommand)]
pub(super) enum Action {
    /// Validate the checkout, manifest versions, ABI and published usage examples.
    Check,
    /// Validate a staged Cargo graph or archive manifest from the external registry driver.
    #[command(hide = true)]
    Validate,
    /// Exercise a local reference host using an isolated registry.
    #[command(disable_help_flag = true)]
    Stage {
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<String>,
    },
    /// Verify either a staged OCI graph or a published graph by digest.
    #[command(disable_help_flag = true)]
    Verify {
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<String>,
    },
    /// Publish only the qualified artifacts from an immutable staging receipt.
    #[command(disable_help_flag = true)]
    Publish {
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<String>,
    },
}

impl Action {
    pub(super) fn run(self) -> AnyhowResult<()> {
        let root = workspace_root()?;
        let (script, args) = match self {
            Self::Check => return contract::check(&root),
            Self::Validate => return contract::validate_input(&root),
            Self::Stage { args } => ("release/sdk_staging.py", args),
            Self::Verify { args } => ("release/verify_sdk.py", args),
            Self::Publish { args } => ("release/publish_sdk.py", args),
        };
        if !args.iter().any(|arg| arg == "--help" || arg == "-h") {
            contract::check(&root)?;
        }
        run_verifier(script, &args.iter().map(String::as_str).collect::<Vec<_>>())
    }
}
