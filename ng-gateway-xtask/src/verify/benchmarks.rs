//! Resolve legal benchmark targets and require the exact rejection for both invalid graphs.
use super::{
    abi::digest,
    cargo,
    evidence::{read_json, valid_hash},
    terminal,
};
use anyhow::{ensure, Context, Result as AnyhowResult};
use serde_json::{json, Value};
use std::{
    collections::BTreeMap,
    env,
    path::{Path, PathBuf},
};

const COMBINATIONS: [(&str, &str); 4] = [
    ("neither", ""),
    ("both", "modbus,opcua"),
    ("modbus", "modbus"),
    ("opcua", "opcua"),
];
const REJECTION: &str = "select exactly one driver feature: modbus or opcua";

fn legal(name: &str) -> bool {
    matches!(name, "modbus" | "opcua")
}

pub(super) fn commands() -> BTreeMap<&'static str, Vec<&'static str>> {
    COMBINATIONS
        .into_iter()
        .map(|(name, features)| {
            let mut args = vec![
                "cargo",
                if legal(name) { "test" } else { "check" },
                "--locked",
                "--all-targets",
                "-p",
                "ng-gateway-bench",
                "--no-default-features",
                "-j",
                "2",
            ];
            if !features.is_empty() {
                args.extend(["--features", features]);
            }
            if legal(name) {
                args.extend(["--release", "--message-format=json-render-diagnostics"]);
            }
            (name, args)
        })
        .collect()
}

pub(super) fn inspect(root: &Path, folder: &Path) -> AnyhowResult<Value> {
    let target = env::var_os("CARGO_TARGET_DIR")
        .map_or_else(|| root.join("target"), PathBuf::from)
        .canonicalize()?;
    let mut records = json!({});
    for (name, command) in commands() {
        let dir = folder.join(name);
        let result: Value = read_json(&dir.join("terminal.json"))?;
        let stdout = dir.join("cargo-test.stdout");
        let stderr = dir.join("cargo-test.stderr");
        let observed = terminal::outcome(&result)?;
        ensure!(
            result["state"] == observed
                && result["argv"] == json!(command)
                && result["cwd"] == json!(root)
                && result["target"] == json!(target)
                && result["log"] == json!({"path":stdout,"sha256":digest(&stdout)?})
                && result["stderr"] == json!({"path":stderr,"sha256":digest(&stderr)?}),
            "Benchmark {name} used a different command or output"
        );
        let mut record = json!({"command":command,"exit_code":result["exit_code"],"state":observed,"stdout_sha256":result["log"]["sha256"],"stderr_sha256":result["stderr"]["sha256"],"elapsed_seconds":result["elapsed_seconds"]});
        if legal(name) {
            ensure!(observed == "PASSED", "Benchmark {name} failed");
            let stream = dir.join("cargo-artifacts.stdout");
            let (offset, success) = cargo::build_prefix(&stdout, &stream)?;
            ensure!(success, "Failed benchmark test build");
            let mut units = BTreeMap::new();
            let manifest = root.join("ng-gateway-bench/Cargo.toml");
            for event in cargo::events(&stream)? {
                if event["reason"] != "compiler-artifact"
                    || event["manifest_path"] != json!(manifest)
                    || event["profile"]["test"] != true
                {
                    continue;
                }
                let Some(path) = event["executable"].as_str() else {
                    continue;
                };
                let file = Path::new(path);
                ensure!(
                    event["features"] == json!([name])
                        && file.parent() == Some(target.join("release/deps").as_path())
                        && file.canonicalize()? == file
                        && units
                            .insert(
                                file.file_name()
                                    .and_then(|s| s.to_str())
                                    .context("Missing benchmark name")?
                                    .to_owned(),
                                digest(file)?
                            )
                            .is_none(),
                    "Unbound or repeated benchmark {name}"
                );
            }
            record["artifacts"] = json!(units);
            record["tests"] = terminal::read_tests(&stdout, offset)?;
            record["cargo_events_sha256"] = json!(digest(&stream)?);
        } else {
            let rejected = terminal::log(&stderr)?
                .lines()
                .filter(|s| s.contains(REJECTION))
                .count();
            ensure!(
                observed == "FAILED" && result["exit_code"] == 101 && rejected == 1,
                "Unexpected reason for rejecting benchmark {name}"
            );
            record["rejection"] = json!(REJECTION);
        }
        records[name] = record;
    }
    verify(&records)?;
    Ok(records)
}

pub(super) fn verify(records: &Value) -> AnyhowResult<()> {
    ensure!(
        records
            .as_object()
            .is_some_and(|o| o.len() == COMBINATIONS.len()),
        "Missing benchmark feature outcomes"
    );
    for (name, command) in commands() {
        let entry = &records[name];
        ensure!(
            entry["command"] == json!(command)
                && valid_hash(&entry["stdout_sha256"])
                && valid_hash(&entry["stderr_sha256"]),
            "Unbound benchmark command {name}"
        );
        if legal(name) {
            ensure!(
                entry["exit_code"] == 0
                    && entry["state"] == "PASSED"
                    && entry["tests"]["passed"].as_u64().is_some_and(|n| n > 0)
                    && entry["tests"]["failed"] == 0
                    && valid_hash(&entry["cargo_events_sha256"])
                    && entry["artifacts"]
                        .as_object()
                        .is_some_and(|o| !o.is_empty() && o.values().all(valid_hash)),
                "No successful {name} benchmark tests"
            );
        } else {
            ensure!(
                entry["exit_code"] == 101
                    && entry["state"] == "FAILED"
                    && entry["rejection"] == REJECTION,
                "Missing invalid {name} graph rejection"
            );
        }
    }
    Ok(())
}
