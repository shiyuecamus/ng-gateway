//! Replay the public command and its exact compiled cases before disposing of scratch data.
use super::{
    abi::digest,
    bindings::{self, COMMANDS},
    cargo,
    cases::{self, Suite},
    evidence::read_json,
    release, terminal,
};
use anyhow::{ensure, Context, Result as AnyhowResult};
use serde_json::{json, Value};
use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
    process::Command,
};

pub(super) fn inspect(root: &Path, facts: &Value) -> AnyhowResult<Value> {
    let command = facts["command"]
        .as_str()
        .context("Missing public command")?;
    let state = &facts["terminal"];
    let tokens = command.split_ascii_whitespace().collect::<Vec<_>>();
    let expanded = ["cargo", "run", "--locked", "-p", "ng-gateway-xtask", "--"]
        .into_iter()
        .chain(tokens.iter().skip(2).copied())
        .collect::<Vec<_>>();
    ensure!(
        COMMANDS.iter().any(|(_, name)| *name == command)
            && state["cwd"] == json!(root)
            && (state["argv"] == json!(tokens) || state["argv"] == json!(expanded)),
        "Final command terminal is not the normal CLI: {command}"
    );
    ensure!(
        state["exit_code"] == 0 && state.get("report_error").is_none(),
        "Final command did not finish successfully: {command}"
    );
    let stdout = Path::new(facts["log"].as_str().context("Missing public output")?);
    let source = Path::new(facts["source"].as_str().context("Missing source record")?);
    ensure!(
        source.parent() == stdout.parent()
            && source.ends_with("workspace-inputs.json")
            && source.canonicalize()? == source
            && state["workspace_source_report_sha256"] == digest(source)?,
        "Final command lacks its same-run source snapshot: {command}"
    );
    ensure!(
        state["state"] == "PASSED" && terminal::outcome(state)? == "PASSED",
        "Final command did not retain current successful inputs: {command}"
    );
    let stderr = stdout.with_extension("stderr");
    ensure!(
        stdout.canonicalize()? == stdout
            && stderr.canonicalize()? == stderr
            && state["log"] == json!({"path":stdout,"sha256":digest(stdout)?})
            && state["stderr"] == json!({"path":stderr,"sha256":digest(&stderr)?}),
        "Final command diagnostics are missing or changed: {command}"
    );
    let manifest: Value = read_json(source)?;
    let compiler = Command::new("rustc")
        .arg("-vV")
        .current_dir(root)
        .output()?;
    ensure!(
        compiler.status.success()
            && manifest["toolchain"] == String::from_utf8(compiler.stdout)?.trim()
            && manifest["source_bindings_sha256"] == bindings::verify(root)?["sha256"]
            && manifest["suite"] == "foundation"
            && manifest["source_scope"] == "workspace_rust_and_cargo",
        "Final command has expired source, policy or toolchain inputs: {command}"
    );
    let current = manifest["inputs_sha256"]
        .as_object()
        .context("No source inputs")?;
    let required = facts["required"]
        .as_array()
        .context("Missing command input selection")?;
    ensure!(
        !required.is_empty()
            && required.iter().all(|name| name
                .as_str()
                .is_some_and(|key| current.get(key).is_some_and(|v| v.is_string()))),
        "Missing mandatory inputs for {command}"
    );
    for (name, sha) in current {
        let file = root.join(name);
        if sha.is_null() {
            ensure!(!file.try_exists()?, "Absent source reappeared: {name}");
        } else {
            ensure!(
                file.starts_with(root) && file.canonicalize()? == file && sha == &digest(&file)?,
                "Command source changed: {name}"
            );
        }
    }
    ensure!(
        manifest["source_sha256"] == release::source_hash(&manifest["inputs_sha256"])?,
        "Command source manifest changed"
    );
    Ok(manifest)
}

pub(super) fn cases(root: &Path, facts: &Value) -> AnyhowResult<Value> {
    let suite = match facts["gate"].as_str() {
        Some("contracts") => Suite::Contracts,
        Some("schema") => Suite::Schema,
        Some("system") => Suite::Foundation,
        _ => anyhow::bail!("Unexpected command for case replay"),
    };
    let report = &facts["report"];
    let directory = Path::new(
        facts["directory"]
            .as_str()
            .context("Missing worker directory")?,
    );
    let target = Path::new(facts["target"].as_str().context("Missing build target")?);
    let artifacts = &facts["files"];
    let file = |name: &str| -> AnyhowResult<PathBuf> {
        let path = directory.join(name);
        ensure!(
            path.canonicalize()? == path
                && path.starts_with(directory)
                && artifacts[name] == digest(&path)?,
            "Missing or changed worker evidence: {name}"
        );
        Ok(path)
    };
    let cases = cases::checked(suite)?;
    let rows = report["cases"]
        .as_array()
        .context("Missing measured test cases")?;
    ensure!(
        !rows.is_empty() && rows.len() == cases.len() && report["passed"] == cases.len(),
        "Incomplete case execution"
    );
    let keys = cases
        .iter()
        .map(|case| (case.package.to_owned(), case.target.to_owned()))
        .collect();
    let units = cargo::targets(root, &file("cargo-metadata.stdout")?, keys)?;
    let events = cargo::events(&file("cargo-artifacts.stdout")?)?;
    let paths = cargo::artifacts(
        &events,
        &units,
        &target.join("release/deps"),
        report["build"]["feature_selection"] == "all-features",
    )?;
    let mut hashes = BTreeMap::new();
    for (case, row) in cases.iter().zip(rows) {
        let id = &case.id;
        let path = paths
            .get(&(case.package.to_owned(), case.target.to_owned()))
            .context("Unbound Cargo case")?;
        if !hashes.contains_key(path) {
            hashes.insert(path, digest(path)?);
        }
        let mut expected = serde_json::to_value(case)?;
        expected["artifact"] = json!(path);
        expected["artifact_sha256"] = json!(hashes.get(path));
        expected["state"] = json!("PASSED");
        ensure!(
            &expected == row
                && cases::passed(
                    &terminal::log(&file(&format!("case-{id}.stdout"))?)?,
                    case.name
                ),
            "Wrong, stale or failed exact test: {id}"
        );
    }
    Ok(Value::Null)
}
