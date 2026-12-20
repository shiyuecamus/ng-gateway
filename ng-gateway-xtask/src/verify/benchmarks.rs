//! Resolve legal benchmark targets and require the exact rejection for both invalid graphs.
use super::{
    abi::digest,
    cargo::{self, Target as CargoTarget},
    evidence::{read_json, valid_hash},
    execution::{build_jobs, CommandSpec, RunContext},
    gateway::workbook::{self, Batch},
    libtest::{self, Binary},
    release::capture::registered,
    terminal::{self, TerminalState},
};
use anyhow::{ensure, Context, Result as AnyhowResult};
use serde::Deserialize;
use serde_json::{json, Value};
use std::{
    collections::{BTreeMap, BTreeSet},
    env, fs,
    path::{Path, PathBuf},
    time::Duration,
};

pub(super) const BENCH: &str = "ng-gateway-bench";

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
                BENCH,
                "--no-default-features",
                "-j",
                build_jobs(),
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

/// Capture precisely two legal graphs and the two intentional build-script refusals.
pub(super) fn capture(
    root: &Path,
    target: &Path,
    folder: &Path,
    toolchain: &str,
    run: &RunContext,
) -> AnyhowResult<Value> {
    fs::create_dir(folder)?;
    let mut metadata = CommandSpec::cargo(root, Duration::from_secs(90))?;
    metadata
        .command()
        .args(["metadata", "--locked", "--format-version=1", "--no-deps"]);
    metadata
        .run(run, &folder.join("metadata"), &[])?
        .require_success()?;
    for (key, command) in commands() {
        registered(
            root,
            target,
            &folder.join(key),
            "cargo-test",
            &command,
            None,
            run,
        )?;
    }
    let mut records = inspect(root, folder, run)?;
    let selection = workbook::complete_set();
    let batch = Batch::generate(
        root,
        target,
        &folder.join("workload"),
        &selection,
        toolchain,
        run,
    )?;
    for input in selection {
        batch.channels(input)?;
    }
    records["modbus"]["workload"] = batch.proof;
    verify(&records, toolchain)?;
    Ok(records)
}

fn declared(root: &Path, folder: &Path) -> AnyhowResult<Vec<CargoTarget>> {
    let metadata = folder.join("metadata.stdout");
    let graph: Value = read_json(&metadata)?;
    let mut packages = graph["packages"]
        .as_array()
        .context("Missing bench packages")?
        .iter()
        .filter(|p| p["name"] == BENCH);
    let owner = packages
        .next()
        .context("Benchmark missing from workspace")?;
    ensure!(
        packages.next().is_none()
            && owner["manifest_path"] == json!(root.join(BENCH).join("Cargo.toml")),
        "Wrong benchmark manifest"
    );
    let mut names = BTreeSet::new();
    for row in owner["targets"]
        .as_array()
        .context("Missing bench targets")?
    {
        if row["kind"] == json!(["custom-build"]) {
            continue;
        }
        let name = row["name"].as_str().context("Missing bench target name")?;
        ensure!(
            row["kind"] == json!(["bin"]) && row["test"] == true && names.insert(name.to_owned()),
            "Unexpected benchmark target {name}"
        );
    }
    ensure!(
        names == required(),
        "Benchmark programs differ from their registered source set"
    );
    cargo::targets(
        root,
        &metadata,
        names
            .into_iter()
            .map(|name| (BENCH.to_owned(), name))
            .collect(),
    )
}

/// Cargo auto-discovers bin targets. Losing a source and its event together cannot certify a graph.
fn required() -> BTreeSet<String> {
    [
        "ng-gateway-bench",
        "gen_point_tables",
        "import_preview",
        "sdk_mapping_profile",
        "gateway_workload",
    ]
    .into_iter()
    .map(str::to_owned)
    .collect()
}

fn rejection(text: &str) -> bool {
    let mut errors = text
        .lines()
        .filter(|line| line.starts_with("error:") || line.starts_with("error["));
    let owner = errors.next().is_some_and(|line| {
        line.starts_with("error: failed to run custom build command for `ng-gateway-bench ")
    });
    let reason = format!("Error: Custom {{ kind: InvalidInput, error: \"{REJECTION}\" }}");
    owner
        && errors.next().is_none()
        && text.lines().filter(|line| line.trim() == reason).count() == 1
        && text.lines().filter(|line| line.contains(REJECTION)).count() == 1
}

fn units_present(entry: &Value) -> bool {
    let Some(files) = entry["artifacts"].as_object() else {
        return false;
    };
    let names = required();
    let mut actual = BTreeSet::new();
    for (file, sha) in files {
        let Some((target, hash)) = file.rsplit_once('-') else {
            return false;
        };
        if !valid_hash(sha)
            || hash.len() != 16
            || !hash
                .bytes()
                .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
            || !actual.insert(target.to_owned())
        {
            return false;
        }
    }
    names
        .iter()
        .map(|name| name.replace('-', "_"))
        .collect::<BTreeSet<_>>()
        == actual
        && entry["tests"]["suites"] == names.len()
}

fn inspect(root: &Path, folder: &Path, run: &RunContext) -> AnyhowResult<Value> {
    let targets = declared(root, folder)?;
    let target = env::var_os("CARGO_TARGET_DIR")
        .map_or_else(|| root.join("target"), PathBuf::from)
        .canonicalize()?;
    let mut records = json!({});
    for (name, command) in commands() {
        let dir = folder.join(name);
        let result: Value = read_json(&dir.join("terminal.json"))?;
        let stdout = dir.join("cargo-test.stdout");
        let stderr = dir.join("cargo-test.stderr");
        let observed = TerminalState::read_command(&result)?;
        ensure!(
            result["argv"] == json!(command)
                && result["cwd"] == json!(root)
                && result["target"] == json!(target)
                && result["log"]
                    == json!({"path":stdout,"sha256":digest(&stdout)?,"bytes":stdout.metadata()?.len()})
                && result["stderr"]
                    == json!({"path":stderr,"sha256":digest(&stderr)?,"bytes":stderr.metadata()?.len()}),
            "Benchmark {name} used a different command or output"
        );
        let mut record = json!({"command":command,"exit_code":result["exit_code"],"state":observed,"stdout_sha256":result["log"]["sha256"],"stderr_sha256":result["stderr"]["sha256"],"elapsed_seconds":result["elapsed_seconds"]});
        if legal(name) {
            ensure!(observed == TerminalState::Passed, "Benchmark {name} failed");
            let stream = dir.join("cargo-artifacts.stdout");
            let (offset, success) = cargo::build_prefix(&stdout, &stream)?;
            ensure!(success, "Failed benchmark test build");
            let mut units = BTreeMap::new();
            let manifest = root.join(BENCH).join("Cargo.toml");
            let events = cargo::events(&stream)?;
            let resolved =
                cargo::artifacts(&events, &targets, &target.join("release/deps"), false)?;
            for event in events {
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
                        && resolved.values().any(|artifact| artifact == file)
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
            let selected = units
                .into_iter()
                .map(|(unit, sha256)| {
                    (
                        target.join("release/deps").join(&unit),
                        Binary {
                            unit,
                            sha256,
                            proc_macro: false,
                        },
                    )
                })
                .collect();
            let (counts, suites) = libtest::capture(root, &dir, run, &selected, offset)?;
            ensure!(
                record["stdout_sha256"] == digest(&stdout)?
                    && record["stderr_sha256"] == digest(&stderr)?,
                "Changed benchmark launch or output"
            );
            record["test_stdout_start_bytes"] = json!(offset);
            record["stdout_bytes"] = result["log"]["bytes"].clone();
            record["tests"] = counts;
            record["test_suites"] = Value::Array(suites);
            record["cargo_events_sha256"] = json!(digest(&stream)?);
        } else {
            ensure!(
                observed == TerminalState::Failed
                    && result["exit_code"] == 101
                    && rejection(&terminal::log(&stderr)?),
                "Unexpected reason for rejecting benchmark {name}"
            );
            record["rejection"] = json!(REJECTION);
        }
        records[name] = record;
    }
    Ok(records)
}

pub(super) fn verify(records: &Value, toolchain: &str) -> AnyhowResult<()> {
    ensure!(
        records
            .as_object()
            .is_some_and(|o| o.len() == COMBINATIONS.len()),
        "Missing benchmark feature outcomes"
    );
    for (name, command) in commands() {
        let entry = &records[name];
        ensure!(
            Vec::<&str>::deserialize(&entry["command"])? == command
                && valid_hash(&entry["stdout_sha256"])
                && valid_hash(&entry["stderr_sha256"]),
            "Unbound benchmark command {name}"
        );
        if name == "modbus" {
            workbook::verify_record(&entry["workload"], &workbook::complete_set(), toolchain)?;
        } else {
            ensure!(
                entry.get("workload").is_none(),
                "A non-Modbus graph produced a formal workload"
            );
        }
        if legal(name) {
            ensure!(
                entry["exit_code"] == 0
                    && TerminalState::deserialize(&entry["state"])? == TerminalState::Passed
                    && entry["tests"]["passed"].as_u64().is_some_and(|n| n > 0)
                    && entry["tests"]["failed"] == 0
                    && valid_hash(&entry["cargo_events_sha256"])
                    && units_present(entry),
                "No successful {name} benchmark tests"
            );
            libtest::verify(
                &entry["tests"],
                &entry["test_suites"],
                entry["test_stdout_start_bytes"]
                    .as_u64()
                    .context("No benchmark compiler prefix")?,
                entry["stdout_bytes"]
                    .as_u64()
                    .context("No benchmark output length")?,
                BTreeMap::deserialize(&entry["artifacts"])?,
                BTreeSet::new(),
            )?;
        } else {
            ensure!(
                entry["exit_code"] == 101
                    && TerminalState::deserialize(&entry["state"])? == TerminalState::Failed
                    && entry["rejection"] == REJECTION,
                "Missing invalid {name} graph rejection"
            );
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{commands, legal, verify, REJECTION};
    use serde_json::json;
    #[test]
    fn a_single_real_binary_cannot_replace_the_whole_benchmark_graph() {
        let sha = "5".repeat(64);
        let mut results = json!({});
        for (graph, cmd) in commands() {
            let mut row = json!({"command":cmd,"stdout_sha256":sha,"stderr_sha256":sha});
            if legal(graph) {
                row["exit_code"] = json!(0);
                row["state"] = json!("PASSED");
                row["tests"] = json!({"suites":1,"passed":4,"failed":0});
                row["artifacts"] = json!({"gen_point_tables-1295be3db29a51ef":sha});
                row["cargo_events_sha256"] = json!(sha);
            } else {
                row["exit_code"] = json!(101);
                row["state"] = json!("FAILED");
                row["rejection"] = json!(REJECTION);
            }
            results[graph] = row;
        }
        assert!(
            verify(&results, "test").is_err(),
            "Allowed a partial benchmark graph"
        );
    }
}
