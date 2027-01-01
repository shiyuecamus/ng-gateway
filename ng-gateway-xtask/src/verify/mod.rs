//! Verification entry points. Each suite must close all of its own obligations.
use self::{
    bindings::Gate,
    browser::working,
    ci::Job,
    gateway::{
        commissioning::{
            events::Options as EventsOptions, stability::Options as StabilityOptions,
            Options as CommissioningOptions,
        },
        driver,
        history::frozen::Historical,
        resume::{self, Request},
    },
    isolation::Options,
    lifecycle::manager::Manager,
    peers::{
        prepare::{self, Protocol},
        runtime, Audience,
    },
    qualification::Scope,
    system::live,
};
use crate::{
    architecture::{
        authored::{self, coverage::locked_fixtures, Evidence, Inspection},
        compiler_audit::qualification as compiler_qualification,
        semantic_fixtures,
    },
    package::native::Target,
    verify::cases::Suite,
    workspace_root,
};
use anyhow::{ensure, Result as AnyhowResult};
use clap::{Subcommand, ValueEnum};
use serde::{Deserialize, Serialize, Serializer};
use std::{io, path::PathBuf, slice};

pub(crate) mod abi;
mod benchmarks;
pub(crate) mod bindings;
pub(crate) mod broker;
mod browser;
pub(crate) mod cargo;
pub(crate) mod cases;
pub(crate) mod checkout;
mod ci;
mod command;
mod compiled;
pub(crate) mod compiler;
mod config;
mod contract_codegen;
pub(crate) mod contracts;
mod coordinates;
mod device;
pub(crate) mod discovery;
pub(crate) mod docker;
mod engineering;
mod ethernet_ip;
pub(crate) mod evidence;
pub(crate) mod execution;
mod foundation;
mod gateway;
mod iec61850;
mod iec_assets;
mod isolation;
mod kafka;
mod libtest;
mod lifecycle;
mod native_build;
pub(crate) mod native_cases;
mod packaging;
pub(crate) mod peer;
pub(crate) mod peers;
mod performance;
mod profilers;
pub(crate) mod profiles;
mod qualification;
mod quality_checks;
pub(crate) mod receipts;
pub(crate) mod release;
mod retired;
pub(crate) mod schema_probe;
pub(crate) mod system;
pub(crate) mod terminal;
mod ui_assertions;
mod wire_fixtures;

#[derive(Clone, Copy, ValueEnum)]
pub(super) enum Output {
    Text,
    Json,
}

#[derive(Clone, Copy, ValueEnum)]
pub(super) enum FixtureSuite {
    CompilerAudit,
    Compiler,
    Wire,
    Ap,
    #[value(name = "iec61850")]
    Iec61850,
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

#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum, Deserialize)]
#[serde(variant_identifier, rename_all = "lowercase")]
pub(super) enum Comparison {
    Foundation,
    Lifecycle,
    Collection,
    Delivery,
}

impl Serialize for Comparison {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.name())
    }
}

#[derive(Subcommand)]
pub(super) enum Check {
    /// Fetch only approved binary distributions. No installer is run in this step.
    PrepareWheels {
        #[arg(long)]
        output: PathBuf,
        #[arg(long, value_enum)]
        audience: Audience,
    },
    /// Build the selected upstream applications and publish their checked receipts.
    PreparePeers {
        #[arg(long)]
        output: PathBuf,
        #[arg(long, value_enum)]
        peer: Vec<Protocol>,
    },
    /// Exercise the registered independent compiler or protocol fixture.
    Fixtures {
        #[arg(long, value_enum)]
        suite: FixtureSuite,
        #[arg(long, required_if_eq("suite", "compiler"))]
        cross_target: Option<String>,
        #[arg(
            long,
            required_if_eq("suite", "iec61850"),
            conflicts_with = "cross_target"
        )]
        source: Option<PathBuf>,
    },
    /// Verify a native package using a private installation on its actual platform.
    PackageTarget {
        #[arg(long, value_enum)]
        target: Target,
        #[arg(long)]
        output: PathBuf,
    },
    /// Run one required qualification on a frozen checkout and record its terminal.
    Job {
        #[arg(value_enum)]
        job: Job,
        #[arg(last = true)]
        inputs: Vec<String>,
    },
    /// Verify every job in this exact qualification run and reject partial attempts.
    Signoff { directory: PathBuf },
    /// Verify the full browser suite against the same installed collection cohort.
    Browser,
    /// Check the local commissioning worktree and original protocol peers. Never issue a release receipt.
    CommissioningConsole,
    /// Check the actual definitions, callers, retired paths and resource contracts.
    Bindings,
    /// Inspect both execution trees and the registered independent roles.
    Isolation(Options),
    /// Run the six shared Release gates without starting a paired comparison.
    Engineering {
        /// Run the same six gates on a sealed working tree, without release eligibility.
        #[arg(long)]
        worktree: bool,
    },
    /// Run all foundational gates on one Release, including the paired gateway comparison.
    Foundation {
        /// Revalidate the saved terminal summary against this checkout.
        #[arg(long)]
        recheck: bool,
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
    Config {
        /// Run the same cases against a working snapshot, including source deletions. No release credit.
        #[arg(long)]
        worktree: bool,
    },
    /// Check wire shapes, caller ownership and generated UI declarations.
    Contracts {
        /// Run the same cases against a working snapshot, including source deletions. No release credit.
        #[arg(long)]
        worktree: bool,
    },
    /// Check SQLite installation, catalogue integrity, durability and queries.
    Schema {
        /// Run the same cases against a working snapshot, including source deletions. No release credit.
        #[arg(long)]
        worktree: bool,
    },
    /// Compile and compare C and Rust ABI layouts.
    Abi,
    /// Execute exact compiled cases and mandatory independent peers.
    System {
        #[arg(long, value_enum)]
        suite: System,
        /// Run mandatory service tests on a named Linux OrbStack guest from a macOS checkout.
        #[arg(long,value_parser=machine)]
        systemd_machine: Option<String>,
    },
    /// Recompute one pinned historical scope without running a stored executable.
    ReplayPerformance {
        #[arg(value_enum)]
        scope: Historical,
        evidence: PathBuf,
    },
    /// Measure registered workloads with isolated IEC 104 and Modbus stations.
    Commissioning(CommissioningOptions),
    /// Verify independent OPC UA subscriptions or IEC 61850 reports on an isolated host.
    CommissioningEvents(EventsOptions),
    /// Exercise one uninterrupted, isolated release against a changing Modbus source.
    CommissioningStability(StabilityOptions),
    /// Run release profilers, paired host trials, or both.
    Performance {
        #[arg(long, value_enum)]
        suite: Performance,
        /// Restrict a gateway diagnostic to one comparison contract.
        #[arg(long, value_enum)]
        comparison: Option<Comparison>,
    },
}

/// Match the local OrbStack machine grammar before constructing a worker command.
fn machine(name: &str) -> Result<String, String> {
    if name.len() <= 63
        && name
            .as_bytes()
            .first()
            .is_some_and(u8::is_ascii_alphanumeric)
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"_.-".contains(&b))
    {
        return Ok(name.to_owned());
    }
    Err("Invalid systemd machine".into())
}

impl Check {
    pub(super) fn run(self) -> AnyhowResult<()> {
        match self {
            Self::PrepareWheels { output, audience } => runtime::acquire(audience, output),
            Self::PreparePeers { output, peer } => prepare::run(output, peer),
            Self::Fixtures {
                suite: FixtureSuite::CompilerAudit,
                source: None,
                cross_target: None,
            } => compiler_qualification::run(),
            Self::Fixtures {
                suite: FixtureSuite::Compiler,
                source: None,
                cross_target: Some(target),
            } => semantic_fixtures::compiler(&target),
            Self::Fixtures {
                suite: FixtureSuite::Wire,
                source: None,
                cross_target: None,
            } => wire_fixtures::run(),
            Self::Fixtures {
                suite: FixtureSuite::Ap,
                source: None,
                cross_target: None,
            } => device::run(),
            Self::Fixtures {
                suite: FixtureSuite::Iec61850,
                source: Some(source),
                cross_target: None,
            } => iec61850::run(source),
            Self::Fixtures { .. } => {
                anyhow::bail!(
                    "Only compiler accepts --cross-target and only iec61850 accepts --source"
                )
            }
            Self::PackageTarget { target, output } => packaging::run(target, output),
            Self::Job { job, inputs } => ci::run(job, &inputs),
            Self::Signoff { directory } => ci::signoff(directory),
            Self::Browser => browser::run(),
            Self::CommissioningConsole => working::run(),
            Self::Isolation(options) => options.run(),
            Self::Bindings => {
                let registry = bindings::verify(&workspace_root()?.canonicalize()?)?;
                registry.write(io::stdout().lock())
            }
            Self::Foundation { recheck } => qualification::run(Scope::Foundation, recheck),
            Self::Engineering { worktree: true } => engineering::worktree(),
            Self::Engineering { worktree: false } => qualification::run(Scope::Engineering, false),
            Self::Architecture {
                format,
                qualify,
                require_reviewed,
            } => {
                if qualify {
                    locked_fixtures(&workspace_root()?)?;
                    return qualification::run(Scope::Architecture, false);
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
                authored::check(&workspace_root()?, &Evidence::default(), |observed| {
                    observed.assess(inspection, io::stdout().lock())
                })?
            }
            Self::Contracts { worktree } => cases::standalone(Gate::Contracts, worktree),
            Self::Config { worktree } => cases::standalone(Gate::Config, worktree),
            Self::Schema { worktree } => cases::standalone(Gate::Schema, worktree),
            Self::Abi => abi::run(),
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
            Self::ReplayPerformance { scope, evidence } => scope.read(&evidence),
            Self::Commissioning(options) => options.run(),
            Self::CommissioningEvents(options) => options.run(),
            Self::CommissioningStability(options) => options.run(),
            Self::Performance { suite, comparison } => suite.run(comparison),
        }
    }
}

impl System {
    fn run(self, systemd_machine: Option<&str>) -> AnyhowResult<()> {
        match self {
            Self::Foundation => cases::standalone(Gate::System, false),
            Self::Lifecycle => {
                let owner = Manager::select(Target::host()?, systemd_machine)?;
                live::run(Suite::Lifecycle, Some(owner))
            }
            Self::Collection => live::run(Suite::Collection, None),
            Self::Delivery => live::run(Suite::Delivery, None),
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
        let request = resume::request(self, comparison)?;
        if request != Request::Current {
            return request.replay();
        }
        if matches!(self, Self::Components | Self::All) {
            profilers::run()?;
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
                driver::run(*contract)?;
            }
        }
        Ok(())
    }
}
