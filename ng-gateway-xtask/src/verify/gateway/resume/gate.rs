//! Verify the handed-off outer failure, worker, original command outputs and retained SDK samples.
use super::failed_coordinate;
use crate::verify::{
    abi::digest,
    cargo::BenchProgram,
    ci::Job,
    evidence::read_json,
    execution::RunContext,
    gateway::{coverage, matrix::Matrix, sdk_mapping, trials::count},
    system::inputs::ContextInputs,
    terminal::{self, TerminalState},
};
use anyhow::{ensure, Context, Result as AnyhowResult};
use serde_json::{json, Value};
use std::{
    collections::BTreeMap,
    env,
    path::{Path, PathBuf},
};

pub(super) struct Original {
    pub(super) worker: PathBuf,
    pub(super) report: Value,
    pub(super) end: u64,
    evidence: BTreeMap<PathBuf, String>,
}

fn process(root: &Path, dir: &Path, name: &str) -> AnyhowResult<Value> {
    let terminal = dir.join(name);
    ensure!(
        terminal.canonicalize()? == terminal,
        "Redirected lifecycle process"
    );
    let record: Value = read_json(&terminal)?;
    ensure!(
        TerminalState::read_command(&record)? == TerminalState::Failed
            && record["exit_code"] == 1
            && record["cwd"] == json!(root)
            && record["target"] == json!(root.join("target")),
        "Missing failed lifecycle execution"
    );
    for key in ["log", "stderr"] {
        let output = &record[key];
        let path = Path::new(
            output["path"]
                .as_str()
                .context("No original command output")?,
        );
        ensure!(
            path.starts_with(dir)
                && path.canonicalize()? == path
                && path.is_file()
                && output["bytes"] == path.metadata()?.len()
                && output["sha256"] == digest(path)?,
            "Changed worker process output"
        );
    }
    terminal::measurement_end(&json!({"terminal":record}))?;
    Ok(record)
}

fn command(row: &Value, outer: bool) -> AnyhowResult<()> {
    let argv: Vec<String> = serde_json::from_value(row["argv"].clone())?;
    let requested = Job::GatewayLifecycle.invocation();
    let actual = if outer && argv.starts_with(&["cargo".to_owned(), "xtask".to_owned()]) {
        &argv[2..]
    } else {
        let (first, suffix) = argv.split_first().context("Empty lifecycle argv")?;
        ensure!(
            Path::new(first) == env::current_exe()?.canonicalize()?,
            "Another verifier issued the retained invocation"
        );
        suffix
    };
    ensure!(
        actual == requested,
        "Retained command selected a different suite"
    );
    Ok(())
}

impl Original {
    pub(super) fn read(
        root: &Path,
        gate: &Path,
        matrix: &Matrix,
        resources: &ContextInputs,
        scope: &RunContext,
    ) -> AnyhowResult<Self> {
        scope.check_active()?;
        let active = &resources.source;
        let recorded: Value = read_json(&gate.join("terminal.json"))?;
        let worker = PathBuf::from(
            recorded["worker"]
                .as_str()
                .context("Missing retained lifecycle worker")?,
        );
        ensure!(
            worker.starts_with(root.join("target"))
                && worker != gate
                && worker.canonicalize()? == worker
                && worker.is_dir()
                && worker
                    .file_name()
                    .is_some_and(|n| n == "lifecycle-performance"),
            "Foreign original worker"
        );
        let outer = process(root, gate, "outer-command-terminal.json")?;
        let inner = process(root, &worker, "terminal.json")?;
        command(&outer, true)?;
        command(&inner, false)?;
        let report_path = worker.join("report.json");
        let report: Value = read_json(&report_path)?;
        let before: Value = read_json(&gate.join("workspace-inputs.json"))?;
        let start = count(&outer["monotonic_ns"]["start"])?;
        let end = count(&outer["monotonic_ns"]["end"])?;
        ensure!(
            count(&inner["monotonic_ns"]["start"])? >= start
                && count(&inner["monotonic_ns"]["end"])? <= end
                && recorded["command_state"] == "FAILED"
                && recorded["actual_formal_outer_exit_code"] == 1
                && recorded["outer_command_terminal_sha256"]
                    == digest(&gate.join("outer-command-terminal.json"))?
                && recorded["worker_terminal_sha256"] == digest(&worker.join("terminal.json"))?
                && recorded["same_source_ui_and_compiler"] == true
                && recorded["report_sha256"] == digest(&report_path)?
                && recorded["source"] == before["source"]
                && before["source"] == active.identity
                && before["inputs_sha256"] == active.hashes,
            "Different original command, compiler or retained sources"
        );
        let mut expected = json!({});
        resources.identify(&mut expected)?;
        ensure!(
            expected
                .as_object()
                .is_some_and(|o| o.iter().all(|(key, value)| report[key] == *value))
                && report["git_head"] == active.identity["workspace_head"]
                && report["source_sha256"] == active.identity["source_sha256"]
                && report["verification_inputs_sha256"]
                    == active.identity["verification_inputs_sha256"]
                && report["schema_version"] == 3
                && report["domain"] == "lifecycle"
                && report["state"] == "FAILED"
                && report["suite"] == "gateway"
                && report["profile"] == "release"
                && report["remaining"] == json!(["fixed_dirty/1000/100"])
                && report["coverage"] == "incomplete"
                && report.get("resumption").is_none()
                && report.get("retained_fixed").is_none(),
            "Another original obligation, product input or worker failure"
        );
        let raw = &report["host_measurements"];
        ensure!(
            raw.as_object()
                .is_some_and(|m| m.len() == matrix.suite.groups().len()),
            "Unexpected prior comparisons"
        );
        let failed = failed_coordinate(&raw["dirty"])?;
        coverage::unaffected(root, matrix, raw, failed)?;
        let sdk = &report["sdk_mapping"];
        sdk_mapping::verify(sdk)?;
        let sdk_dir = worker.join("sdk-mapping");
        let product = BenchProgram::SdkMapping.select(
            root,
            &sdk_dir.join("metadata.stdout"),
            &sdk_dir.join("build.stdout"),
            &root.join("target"),
        )?;
        let output = sdk_dir.join("mapping-samples.stdout");
        let activation = sdk_dir.join("mapping-terminal.json");
        let state: Value = read_json(&activation)?;
        ensure!(
            sdk["artifact_sha256"] == product.sha256
                && sdk["cargo_events_sha256"] == product.events_sha256
                && sdk["sha256"] == digest(&output)?
                && sdk["terminal_sha256"] == digest(&activation)?
                && state["argv"] == json!([product.executable])
                && state["log"]["path"] == json!(output)
                && state["log"]["sha256"] == sdk["sha256"]
                && TerminalState::read_command(&state)? == TerminalState::Passed
                && sdk_mapping::summary(&output)?["trials"] == sdk["trials"],
            "Different original SDK mapping run"
        );
        let mut evidence = BTreeMap::new();
        for path in [
            gate.join("terminal.json"),
            gate.join("outer-command-terminal.json"),
            gate.join("workspace-inputs.json"),
            worker.join("terminal.json"),
            report_path,
            activation,
            output,
            sdk_dir.join("metadata.stdout"),
            sdk_dir.join("build.stdout"),
            product.executable,
        ] {
            ensure!(
                path.canonicalize()? == path
                    && path.starts_with(root.join("target"))
                    && evidence.insert(path.clone(), digest(&path)?).is_none(),
                "Changed or repeated lifecycle evidence"
            );
        }
        Ok(Self {
            worker,
            report,
            end,
            evidence,
        })
    }

    pub(super) fn verify(&self) -> AnyhowResult<Value> {
        for (path, hash) in &self.evidence {
            ensure!(
                path.canonicalize()? == *path && digest(path)? == *hash,
                "Original lifecycle command or program changed"
            );
        }
        Ok(json!(self.evidence))
    }
}
