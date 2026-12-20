//! Read actual Cargo events and the terminal of the scoped native test build.

use super::{bounded, decode, Artifact, Envelope};
use crate::{
    architecture::authored::native_macro_test::upstream_pin::Units,
    verify::terminal::{ExitPolicy, ProcessFacts, TerminalState},
};
use anyhow::{ensure, Context, Result as AnyhowResult};
use serde::Deserialize;
use serde_json::Value;
use std::{
    collections::{BTreeMap, BTreeSet},
    io::{BufRead, BufReader},
    path::{Path, PathBuf},
};

#[derive(Deserialize)]
pub(super) struct Build {
    pub(super) schema_version: u8,
    pub(super) suite: String,
    pub(super) root: PathBuf,
    pub(super) target: PathBuf,
    pub(super) artifact_target: PathBuf,
    pub(super) profile: String,
    pub(super) toolchain: String,
    pub(super) feature_selection: String,
    pub(super) source_sha256: String,
    pub(super) cargo_events_sha256: String,
    pub(super) workspace_tests_sha256: String,
    pub(super) inputs_sha256: BTreeMap<PathBuf, Option<String>>,
    pub(super) executables_sha256: BTreeMap<PathBuf, String>,
    pub(super) command: Vec<String>,
}

#[derive(Deserialize)]
pub(super) struct WorkspaceTests {
    pub(super) schema_version: u8,
    pub(super) source_sha256: String,
    pub(super) cargo_terminal_sha256: String,
    pub(super) build_finished_success: bool,
    pub(super) command_state: TerminalState,
    pub(super) command_exit_code: i32,
    pub(super) test_stdout_start_bytes: u64,
}

#[derive(Deserialize)]
pub(super) struct Terminal {
    pub(super) state: TerminalState,
    #[serde(flatten)]
    pub(super) facts: ProcessFacts,
    pub(super) cwd: PathBuf,
    pub(super) target: Option<PathBuf>,
    pub(super) cargo_build_dir: Option<PathBuf>,
    pub(super) argv: Vec<String>,
    pub(super) log: Artifact,
    pub(super) request_sha256: Option<String>,
}

#[derive(Deserialize)]
pub(super) struct CargoUnit {
    pub(super) package_id: String,
    pub(super) manifest_path: PathBuf,
    pub(super) target: CargoTarget,
    pub(super) profile: CargoProfile,
    pub(super) features: Vec<String>,
    pub(super) executable: Option<PathBuf>,
}

#[derive(Deserialize)]
pub(super) struct CargoTarget {
    pub(super) name: String,
    pub(super) kind: Vec<String>,
    pub(super) src_path: PathBuf,
    pub(super) edition: String,
}

#[derive(Deserialize)]
pub(super) struct CargoProfile {
    pub(super) test: bool,
    pub(super) opt_level: String,
    pub(super) debug_assertions: bool,
}

pub(super) fn host(compiler: &str) -> AnyhowResult<(&str, &str)> {
    let host = compiler
        .lines()
        .find_map(|line| line.strip_prefix("host: "))
        .context("Workspace compiler has no host triple")?;
    let arch = host
        .split('-')
        .next()
        .context("Toolchain host has no architecture")?;
    let os = if host.ends_with("-apple-darwin") {
        "macos"
    } else if host.contains("-linux-") {
        "linux"
    } else {
        anyhow::bail!("Unsupported host in selected native Rust test evidence")
    };
    Ok((arch, os))
}

pub(super) fn units(root: &Path, envelope: &Envelope, build: &Build) -> AnyhowResult<Facts> {
    let flags = [
        "--locked",
        "--release",
        "--all-features",
        "--workspace",
        "--no-fail-fast",
    ];
    ensure!(
        build.command.get(1).is_some_and(|cmd| cmd == "test")
            && flags
                .iter()
                .all(|flag| build.command.iter().any(|value| value == flag))
            && !build
                .command
                .iter()
                .any(|value| value == "--no-run" || value == "--target"),
        "Test macro requires the host workspace Release Cargo test mode"
    );
    let terminal: Terminal = decode(root, &envelope.cargo_terminal)?;
    let workspace: WorkspaceTests = decode(root, &envelope.workspace_tests)?;
    let events = envelope.cargo_events.verified_path(root)?;
    ensure!(
        terminal.cwd == root
            && terminal.target.as_ref() == Some(&build.artifact_target)
            && terminal.cargo_build_dir.as_deref() == Some(build.target.as_path())
            && build.artifact_target
                == envelope
                    .build
                    .verified_path(root)?
                    .with_file_name("artifacts")
            && terminal.argv == build.command
            && terminal.state == terminal.facts.verdict(ExitPolicy::Command)?
            && matches!(
                terminal.state,
                TerminalState::Passed | TerminalState::Failed
            )
            && terminal.facts.exit_code.is_some_and(|n| n >= 0)
            && workspace.schema_version == 1
            && workspace.source_sha256 == build.source_sha256
            && workspace.build_finished_success
            && workspace.cargo_terminal_sha256 == envelope.cargo_terminal.sha256
            && workspace.command_state == terminal.state
            && Some(workspace.command_exit_code) == terminal.facts.exit_code
            && build.workspace_tests_sha256 == envelope.workspace_tests.sha256
            && build.cargo_events_sha256 == envelope.cargo_events.sha256,
        "Workspace test producer terminal or source metadata differs"
    );
    let raw_events = bounded(&events)?;
    ensure!(
        u64::try_from(raw_events.len())? == workspace.test_stdout_start_bytes,
        "Workspace Cargo events must be the actual stdout build prefix"
    );
    let stdout = terminal.log.verified_log(root)?;
    ensure!(
        stdout.starts_with(&raw_events),
        "Workspace event prefix differs from Cargo stdout"
    );
    let mut collected = Vec::new();
    let mut tokio_macros = BTreeSet::new();
    let mut upstream_pin = Units::default();
    let mut success = false;
    for line in BufReader::new(raw_events.as_slice()).lines() {
        ensure!(!success, "Workspace test build event was not last");
        let event: Value = serde_json::from_str(&line?)?;
        upstream_pin.observe(root, &event);
        match event["reason"].as_str() {
            Some("compiler-artifact") if event["profile"]["test"] == true => {
                collected.push(serde_json::from_value(event)?);
            }
            Some("compiler-artifact") if event["target"]["name"] == "tokio_macros" => {
                let is_proc_macro = event["target"]["kind"]
                    .as_array()
                    .is_some_and(|kind| kind.len() == 1 && kind[0] == "proc-macro");
                if is_proc_macro
                    && event["package_id"]
                        .as_str()
                        .is_some_and(|id| id.contains("#tokio-macros@"))
                {
                    let path = event["target"]["src_path"]
                        .as_str()
                        .context("Tokio test macro has no Cargo root")?;
                    tokio_macros.insert(PathBuf::from(path));
                }
            }
            Some("build-finished") => {
                ensure!(event["success"] == true, "Workspace Cargo build failed");
                success = true;
            }
            _ => {}
        }
    }
    ensure!(
        success && !collected.is_empty(),
        "No successful real Cargo test artifact events"
    );
    Ok(Facts {
        tests: collected,
        tokio_macros,
        upstream_pin,
    })
}

pub(super) struct Facts {
    pub(super) tests: Vec<CargoUnit>,
    pub(super) tokio_macros: BTreeSet<PathBuf>,
    pub(super) upstream_pin: Units,
}
