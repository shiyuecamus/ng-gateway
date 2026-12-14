//! Verification entry points. Each suite must close all of its own obligations.
use crate::{
    architecture::authored::{self, coverage::locked_fixtures, Inspection},
    run_verifier,
    verify::cases::Suite,
    workspace_root,
};
use anyhow::{ensure, Result as AnyhowResult};
use clap::{Subcommand, ValueEnum};
use std::{path::PathBuf, slice};

mod abi;
pub(crate) mod bindings;
mod cargo;
pub(crate) mod cases;
mod ci;
mod config;
mod contracts;
mod discovery;
pub(crate) mod evidence;
mod gateway;
mod performance;
pub(crate) mod profiles;
mod qualification;
mod system;
mod terminal;

#[derive(Clone, Copy, ValueEnum)]
pub(super) enum Output {
    Text,
    Json,
}

#[derive(Clone, Copy, ValueEnum)]
pub(super) enum System {
    Foundation,
    Lifecycle,
    Collection,
    Delivery,
    All,
}

#[derive(Clone, Copy, ValueEnum)]
pub(super) enum Performance {
    Components,
    Gateway,
    All,
}

#[derive(Clone, Copy, ValueEnum)]
pub(super) enum Comparison {
    Foundation,
    Lifecycle,
    Collection,
    Delivery,
}

#[derive(Subcommand)]
pub(super) enum Check {
    /// Run one required qualification on a frozen checkout and record its terminal.
    Job {
        job: String,
        #[arg(last = true)]
        inputs: Vec<String>,
    },
    /// Verify every job in this exact qualification run and reject partial attempts.
    Signoff { directory: PathBuf },
    /// Verify the full browser suite against the same installed collection cohort.
    Browser,
    /// Check the actual definitions, callers, retired paths and resource contracts.
    Bindings,
    /// Run the six shared Release gates without starting a paired comparison.
    Engineering,
    /// Run all foundational gates on one Release, including the paired gateway comparison.
    Foundation {
        /// Revalidate the saved terminal summary against this checkout.
        #[arg(long)]
        recheck: bool,
    },
    /// Evaluate raw worker observations against the compiled release policy.
    #[command(hide = true)]
    Evaluate,
    /// Inspect the actual rendered Compose or Helm document on standard input.
    #[command(hide = true)]
    RenderedConfig,

    /// Evaluate a complete measured component inventory from standard input.
    #[command(hide = true)]
    Measurements,

    /// Inspect or execute the selected current-source catalogue.
    #[command(hide = true)]
    Cases {
        #[arg(long, value_enum)]
        suite: Suite,
        #[arg(long)]
        run_dir: Option<PathBuf>,
    },
    /// Locate semantic queries in the current Rust syntax trees.
    #[command(hide = true)]
    Discover {
        #[arg(required = true)]
        files: Vec<PathBuf>,
    },
    /// Inspect dependency, module, native and API boundaries.
    Architecture {
        #[arg(long, value_enum, default_value_t = Output::Text)]
        format: Output,
        /// Build and test the workspace, then collect HIR, native and contract evidence.
        #[arg(long, conflicts_with_all = ["format", "require_reviewed"])]
        qualify: bool,
        /// Require complete compiler evidence and reviewed function boundaries.
        #[arg(long)]
        require_reviewed: bool,
    },
    /// Compare deployed templates against the actual startup parser.
    Config,
    /// Check wire shapes, caller ownership and generated UI declarations.
    Contracts,
    /// Check SQLite installation, catalogue integrity, durability and queries.
    Schema,
    /// Compile and compare C and Rust ABI layouts.
    Abi {
        #[arg(long)]
        events: Option<PathBuf>,
    },
    /// Execute exact compiled cases and mandatory independent peers.
    System {
        #[arg(long, value_enum)]
        suite: System,
        /// Run mandatory service tests on a named Linux OrbStack guest from a macOS checkout.
        #[arg(long)]
        systemd_machine: Option<String>,
    },
    /// Run release profilers, paired host trials, or both.
    Performance {
        #[arg(long, value_enum)]
        suite: Performance,
        /// Restrict a gateway diagnostic to one comparison contract.
        #[arg(long, value_enum)]
        comparison: Option<Comparison>,
    },
}

impl Check {
    pub(super) fn run(self) -> AnyhowResult<()> {
        match self {
            Self::Job { job, inputs } => ci::run(&job, &inputs),
            Self::Signoff { directory } => ci::signoff(directory),
            Self::Browser => run_verifier("system/browser.py", &[]),
            Self::Bindings => {
                bindings::verify(&workspace_root()?.canonicalize()?)?;
                println!(
                    "Verified {} sources, {} rules and {} invariants",
                    bindings::source_ids().len(),
                    bindings::rules().len(),
                    bindings::invariants().len()
                );
                Ok(())
            }
            Self::Foundation { recheck } => qualification::run("foundation", recheck),
            Self::Engineering => qualification::run("engineering", false),
            Self::Architecture {
                format,
                qualify,
                require_reviewed,
            } => {
                if qualify {
                    locked_fixtures(&workspace_root()?)?;
                    return qualification::run("architecture", false);
                }
                let json = matches!(format, Output::Json);
                let inspection = if require_reviewed {
                    Inspection::FunctionAudit {
                        json,
                        require_reviewed,
                    }
                } else {
                    Inspection::Architecture { json }
                };
                authored::check(&workspace_root()?, inspection)
            }
            Self::Discover { files } => discovery::inspect(&files),
            Self::Cases { suite, run_dir } => cases::run(suite, run_dir),
            Self::Measurements => performance::evaluate(),
            Self::Evaluate => evidence::evaluate(),
            Self::RenderedConfig => config::check(),
            Self::Contracts => run_verifier("contracts/contracts_check.py", &[]),
            Self::Config => run_verifier("contracts/config_check.py", &[]),
            Self::Schema => run_verifier("contracts/schema_verify.py", &[]),
            Self::Abi { events } => abi::run(events),
            Self::System {
                suite,
                systemd_machine,
            } => {
                ensure!(
                    systemd_machine.is_none() || matches!(suite, System::All | System::Lifecycle),
                    "A service manager is only used by lifecycle or all"
                );
                suite.run(systemd_machine.as_deref())
            }
            Self::Performance { suite, comparison } => suite.run(comparison),
        }
    }
}

impl System {
    fn run(self, systemd_machine: Option<&str>) -> AnyhowResult<()> {
        match self {
            Self::Foundation => run_verifier("system/verify_foundation.py", &[]),
            Self::Lifecycle => {
                let machine = systemd_machine.map(|name| ["--systemd-machine", name]);
                let args = machine.as_ref().map_or(&[][..], |values| values.as_slice());
                run_verifier("system/verify_lifecycle.py", args)
            }
            Self::Collection => run_verifier("system/verify_peers.py", &["--suite", "collection"]),
            Self::Delivery => run_verifier("system/verify_peers.py", &["--suite", "delivery"]),
            Self::All => {
                let mut errors = Vec::new();
                for suite in [
                    Self::Foundation,
                    Self::Collection,
                    Self::Delivery,
                    Self::Lifecycle,
                ] {
                    if let Err(error) = suite.run(systemd_machine) {
                        errors.push(error.to_string());
                    }
                }
                ensure!(
                    errors.is_empty(),
                    "Incomplete system verification: {}",
                    errors.join(", ")
                );
                Ok(())
            }
        }
    }
}

impl Performance {
    fn run(self, comparison: Option<Comparison>) -> AnyhowResult<()> {
        ensure!(
            comparison.is_none() || matches!(self, Self::Gateway),
            "A comparison can only restrict the gateway suite"
        );
        if matches!(self, Self::Components | Self::All) {
            for script in [
                "performance/verify_collection.py",
                "performance/verify_delivery.py",
            ] {
                run_verifier(script, &["--components"])?;
            }
        }
        if matches!(self, Self::Gateway | Self::All) {
            let contracts = [
                Comparison::Foundation,
                Comparison::Lifecycle,
                Comparison::Collection,
                Comparison::Delivery,
            ];
            for contract in comparison
                .as_ref()
                .map_or(contracts.as_slice(), slice::from_ref)
            {
                match contract {
                    Comparison::Foundation => run_verifier("performance/verify.py", &[])?,
                    Comparison::Lifecycle => {
                        run_verifier("performance/verify.py", &["--contract", "lifecycle"])?
                    }
                    Comparison::Collection => {
                        run_verifier("performance/verify_collection.py", &["--gateway"])?
                    }
                    Comparison::Delivery => {
                        run_verifier("performance/verify_delivery.py", &["--gateway"])?
                    }
                }
            }
        }
        Ok(())
    }
}
