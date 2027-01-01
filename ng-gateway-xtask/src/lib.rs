//! Developer commands for building, staging and exercising the gateway.
#![forbid(unsafe_code)]

mod build;
mod openapi;
mod package;
mod peers;
mod ui;

use anyhow::Context;
use clap::{Parser, Subcommand};
use std::{
    path::{Path, PathBuf},
    process::{Command, ExitStatus},
};
use thiserror::Error;

#[derive(Debug, Error)]
enum ToolError {
    #[error("Unable to start {tool}: {source}")]
    Start {
        tool: String,
        source: std::io::Error,
    },
    #[error("{tool} exited with {status}")]
    Failed { tool: String, status: ExitStatus },
    #[error("Generated file differs from {0}, run cargo xtask openapi export")]
    Drift(PathBuf),
}

fn execute(command: &mut Command) -> Result<(), ToolError> {
    let tool = command.get_program().to_string_lossy().into_owned();
    let status = command.status().map_err(|source| ToolError::Start {
        tool: tool.clone(),
        source,
    })?;
    if !status.success() {
        return Err(ToolError::Failed { tool, status });
    }
    Ok(())
}

fn workspace_root() -> anyhow::Result<PathBuf> {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .context("Missing workspace root")?;
    Ok(root.canonicalize()?)
}

#[derive(Parser)]
#[command(
    name = "xtask",
    bin_name = "cargo xtask",
    disable_help_subcommand = true,
    about = "Build and package NG Gateway and manage interop services"
)]
struct Cli {
    #[command(subcommand)]
    command: Commands,
}

#[derive(Subcommand)]
enum Commands {
    /// Build the gateway and the selected connectors as one Cargo invocation.
    Build(build::Build),
    /// Publish a web-antd build or check an existing UI object without writing.
    StageUi(ui::Stage),
    /// Generate or compare the OpenAPI document and TypeScript declarations.
    #[command(subcommand)]
    Openapi(openapi::Action),
    /// Inspect the product version and stage release artifacts.
    #[command(subcommand)]
    Package(package::Action),
    /// Build and manage independent protocol test peers.
    #[command(subcommand)]
    Peers(peers::Action),
}

/// Parse command-line options and propagate a failing tool's diagnostic.
pub fn run() -> anyhow::Result<()> {
    let cli = Cli::parse();
    let root = workspace_root()?;
    match cli.command {
        Commands::Build(args) => args.run(&root),
        Commands::StageUi(args) => args.run(&root),
        Commands::Openapi(action) => action.run(&root),
        Commands::Package(action) => action.run(),
        Commands::Peers(action) => action.run(&root),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::CommandFactory;

    #[test]
    fn supported_commands_parse_unambiguously() {
        Cli::command().debug_assert();
        let mut cli = Cli::command();
        cli.build();
        assert_eq!(
            cli.get_subcommands()
                .map(clap::Command::get_name)
                .collect::<Vec<_>>(),
            ["build", "stage-ui", "openapi", "package", "peers"]
        );
        for args in [
            "build --preset standard --without-ui",
            "build --profile release --no-deploy --ui-dist-dir ng-gateway-ui/apps/web-antd/dist --ui-out-dir target/e2e-ui --cohort-path-file output -- --locked",
            "build --profile release --without-ui --no-deploy --cohort-path-file output -- --locked --target aarch64-unknown-linux-gnu --features ng-gateway-bin/ui-embedded",
            "build --profile release --sdk-reference --no-deploy --without-ui --cohort-path-file output -- --locked",
            "stage-ui --check --out-dir store",
            "stage-ui --dist-dir dist --out-dir store",
            "openapi check",
            "peers up --profile southward",
        ] {
            Cli::try_parse_from(std::iter::once("xtask").chain(args.split_whitespace())).expect("valid invocation");
        }
        for args in [
            "stage-ui",
            "stage-ui --build --check",
            "stage-ui --check --dist-dir dist",
            "verify-ui",
            "verify",
            "sdk",
        ] {
            assert!(
                Cli::try_parse_from(std::iter::once("xtask").chain(args.split_whitespace()))
                    .is_err()
            );
        }
    }
}
