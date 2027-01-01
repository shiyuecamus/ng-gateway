//! Use the same checked-in Compose project and locked recipes locally and in CI.
use crate::execute;
use anyhow::ensure;
use clap::{Subcommand, ValueEnum};
use std::{path::Path, process::Command};

#[derive(Clone, Copy, ValueEnum)]
pub(super) enum Profile {
    All,
    Southward,
    Northward,
}

impl Profile {
    fn name(self) -> &'static str {
        match self {
            Self::All => "all",
            Self::Southward => "southward",
            Self::Northward => "northward",
        }
    }
}

#[derive(Subcommand)]
pub(super) enum Action {
    /// Fetch a published protocol image.
    Pull {
        #[arg(long)]
        tag: Option<String>,
    },
    /// Build the local image. Publication requires an explicit --push.
    BuildImage {
        #[arg(long)]
        push: bool,
    },
    /// Start services and wait for each health check.
    Up {
        #[arg(long, value_enum, default_value = "all")]
        profile: Profile,
    },
    /// Stop this Compose project, including any running profiles.
    Down,
    /// Print service state and published ports.
    Status,
}

impl Action {
    pub(super) fn run(self, root: &Path) -> anyhow::Result<()> {
        let profile = match &self {
            Self::Up { profile } => *profile,
            _ => Profile::All,
        };
        let compose = || {
            let mut cmd = Command::new("docker");
            cmd.current_dir(root.join("tools/test-peers")).args([
                "compose",
                "-f",
                "compose.interop.yml",
                "--profile",
                profile.name(),
            ]);
            cmd
        };
        let mut cmd = compose();
        match self {
            Self::Pull { tag } => {
                if let Some(value) = tag {
                    ensure!(
                        !value.is_empty()
                            && value.len() <= 128
                            && !value.starts_with(['-', '.'])
                            && value
                                .bytes()
                                .all(|c| c.is_ascii_alphanumeric() || b"._-".contains(&c)),
                        "Invalid image tag"
                    );
                    cmd.env("NG_PEERS_TAG", value);
                }
                execute(cmd.args(["pull", "peers"]))?;
            }
            Self::BuildImage { push } => {
                cmd.arg("build");
                if push {
                    cmd.arg("--push");
                }
                execute(cmd.arg("peers"))?;
            }
            Self::Up { .. } => {
                execute(cmd.args(["up", "--detach", "--wait", "--wait-timeout", "180"]))?;
                execute(compose().arg("ps"))?;
            }
            Self::Down => execute(cmd.arg("down"))?,
            Self::Status => execute(cmd.args(["ps", "--all"]))?,
        }
        Ok(())
    }
}
