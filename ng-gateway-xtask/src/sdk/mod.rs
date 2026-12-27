//! Keep SDK publication separate from product release packaging.
use self::{
    archive::{Archives, Worktree},
    arguments::{Publish, Stage, Verification},
};
use crate::{
    verify::execution::{CommandSpec, RunContext},
    workspace_root,
};
use anyhow::{ensure, Result as AnyhowResult};
use clap::Subcommand;
use std::{
    fs,
    path::{Path, PathBuf},
    time::Duration,
};

mod archive;
pub(crate) mod arguments;
mod compilation;
pub(crate) mod consumers;
pub(crate) mod contract;
mod exercise;
mod installation;
mod linux;
pub(crate) mod oci;
mod publication;
pub(crate) mod qualification;
pub(crate) mod record;
mod registry;
mod remote;
mod source;
pub(crate) mod staging;

/// Use the actual checkout object, even if a local replacement ref exists.
fn revision(root: &Path, run: &RunContext, output: &Path) -> AnyhowResult<String> {
    let mut git = CommandSpec::tool("git", root, Duration::from_secs(15))?;
    git.command()
        .args(["--no-replace-objects", "rev-parse", "--verify", "HEAD"]);
    git.run(run, output, &[])?.require_success()?;
    Ok(fs::read_to_string(output.with_extension("stdout"))?
        .trim()
        .to_owned())
}

#[derive(Subcommand)]
pub(super) enum Action {
    /// Validate the checkout, manifest versions, ABI and published usage examples.
    Check,
    /// Exercise a local reference host using an isolated registry.
    Stage(Stage),
    /// Verify either a staged OCI graph or a published graph by digest.
    Verify(Verification),
    /// Publish only the qualified artifacts from an immutable staging receipt.
    Publish(Publish),
}

impl Action {
    pub(super) fn run(self) -> AnyhowResult<()> {
        let run = RunContext::install()?;
        if let Self::Publish(request) = self {
            let root = match &request.checkout {
                Some(selected) => Path::new(selected).canonicalize()?,
                None => workspace_root()?,
            };
            return request.run(&root, &run);
        }
        let root = workspace_root()?;
        if let Self::Stage(request) = &self {
            if request.worktree {
                ensure!(
                    request.packages.is_none(),
                    "Workspace trial cannot use external archives"
                );
                let initial = Worktree::capture(&root)?;
                let (contract, graph) = contract::check(&root, &run, true)?;
                let scratch = tempfile::tempdir()?;
                let result = initial.exercise(
                    &root,
                    &scratch.path().canonicalize()?,
                    &contract,
                    &graph,
                    &run,
                    request,
                );
                scratch.close()?;
                println!("{}", serde_json::to_string(&result?)?);
                return run.check_active();
            }
        }
        let (contract, graph) = contract::check(&root, &run, false)?;
        if matches!(self, Self::Check) {
            return Ok(());
        }
        let scratch = tempfile::tempdir()?;
        let revision = revision(&root, &run, &scratch.path().join("commit"))?;
        let packages = match &self {
            Self::Stage(request) => request
                .packages
                .as_ref()
                .map(PathBuf::from)
                .unwrap_or_else(|| root.join("target/package")),
            Self::Verify(request) => {
                ensure!(
                    request.commit == revision,
                    "SDK verification commit differs from checkout"
                );
                source::frozen(&root, &request.commit, &request.ui_commit)?;
                PathBuf::from(&request.packages)
            }
            Self::Check | Self::Publish(_) => {
                anyhow::bail!("No SDK archive command")
            }
        };
        let archives = Archives::open(&root, &packages, &revision, &contract, &graph)?;
        scratch.close()?;
        match self {
            Self::Stage(stage) => {
                let receipt = stage.exercise(&root, &archives.stage()?, &contract, &run)?;
                println!("{}", serde_json::to_string(&receipt)?);
                Ok(())
            }
            Self::Verify(verify) => verify.qualify(&root, archives, &contract, &run),
            Self::Check | Self::Publish(_) => {
                anyhow::bail!("No SDK archive action")
            }
        }
    }
}
