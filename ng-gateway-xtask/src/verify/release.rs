//! A shared Release remains usable only while all of its inputs and raw terminals agree.
use super::{
    abi::digest,
    bindings, cargo,
    evidence::{read_json, valid_hash},
    iec_assets, terminal,
};
use anyhow::{ensure, Context, Result as AnyhowResult};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeMap,
    env,
    fs::File,
    io::{BufReader, Read},
    path::{Path, PathBuf},
    process::Command,
};

pub(super) fn source_hash(observed: &Value) -> AnyhowResult<String> {
    let files = observed
        .as_object()
        .context("Missing current source inputs")?;
    let mut present = BTreeMap::new();
    for (name, hash) in files {
        if !hash.is_null() {
            ensure!(valid_hash(hash), "Invalid source SHA-256 for {name}");
            present.insert(name, hash);
        }
    }
    Ok(hex::encode(Sha256::digest(serde_json::to_vec(&present)?)))
}

fn verify_sources(manifest: &Value, observed: &Value) -> AnyhowResult<()> {
    let expected = &manifest["inputs_sha256"];
    for name in [
        "Cargo.toml",
        "Cargo.lock",
        "rust-toolchain.toml",
        ".gitattributes",
        "ng-gateway-xtask/verification/evidence.py",
        "ng-gateway-xtask/verification/current_results.py",
        "ng-gateway-xtask/verification/system/requirements.txt",
    ] {
        ensure!(valid_hash(&observed[name]), "Missing Release input {name}");
    }
    ensure!(
        expected == observed
            && manifest["cargo_lock_sha256"] == observed["Cargo.lock"]
            && manifest["source_sha256"] == source_hash(observed)?,
        "Release receipt source files or Cargo.lock changed"
    );
    Ok(())
}

fn terminal_proof(directory: &Path, manifest: &Value, events: &Path) -> AnyhowResult<()> {
    let record_path = directory.join("workspace-tests.json");
    let state_path = directory.join("cargo-terminal.json");
    let stdout = directory.join("cargo-test.stdout");
    let stderr = directory.join("cargo-test.stderr");
    let record: Value = read_json(&record_path)?;
    let state: Value = read_json(&state_path)?;
    let products = directory.join("artifacts");
    ensure!(
        manifest["workspace_tests_sha256"] == digest(&record_path)?
            && record["schema_version"] == 1
            && record["source_sha256"] == manifest["source_sha256"]
            && record["build_finished_success"] == true
            && record["cargo_terminal_sha256"] == digest(&state_path)?
            && record["command_state"] == state["state"]
            && record["command_exit_code"] == state["exit_code"],
        "Workspace test run record changed"
    );
    ensure!(
        state["argv"] == manifest["command"]
            && state["cwd"] == manifest["root"]
            && state["cargo_build_dir"] == manifest["target"]
            && state["target"] == manifest["artifact_target"]
            && state["target"] == json!(products)
            && state["exit_code"].is_u64()
            && matches!(state["state"].as_str(), Some("PASSED" | "FAILED"))
            && state["state"] == terminal::outcome(&state)?,
        "Invalid workspace test command terminal or source identity"
    );
    ensure!(
        state["log"] == json!({"path":stdout,"sha256":digest(&stdout)?})
            && state["stderr"] == json!({"path":stderr,"sha256":digest(&stderr)?}),
        "Workspace test raw streams changed"
    );
    let length = events.metadata()?.len();
    ensure!(
        length <= 64 * 1024 * 1024 && record["test_stdout_start_bytes"] == length,
        "Invalid workspace test stdout boundary"
    );
    let mut source = BufReader::new(File::open(stdout)?).take(length);
    let mut hash = Sha256::new();
    let mut block = [0u8; 65536];
    while source.limit() > 0 {
        let size = source.read(&mut block)?;
        ensure!(size != 0, "Truncated Cargo stream");
        hash.update(&block[..size]);
    }
    ensure!(
        manifest["cargo_events_sha256"] == hex::encode(hash.finalize()),
        "Selected Cargo events differ from the actual test run"
    );
    cargo::events(events)?;
    Ok(())
}

pub(super) fn inspect(root: &Path, facts: &Value) -> AnyhowResult<Value> {
    let directory = Path::new(
        facts["directory"]
            .as_str()
            .context("Missing Release directory")?,
    );
    let events = directory.join("cargo-artifacts.stdout");
    let target = env::var_os("CARGO_TARGET_DIR")
        .map_or_else(|| root.join("target"), PathBuf::from)
        .canonicalize()?;
    let manifest = &facts["manifest"];
    ensure!(
        directory.canonicalize()? == directory
            && manifest["schema_version"] == 1
            && manifest["suite"] == "foundation"
            && manifest["root"] == json!(root)
            && manifest["target"] == json!(target)
            && manifest["profile"] == "release"
            && manifest["feature_selection"] == "all-features"
            && manifest["artifact_target"] == json!(directory.join("artifacts")),
        "Release receipt belongs to another workspace, target or profile"
    );
    let compiler = Command::new("rustc")
        .current_dir(root)
        .arg("-vV")
        .output()?;
    ensure!(
        compiler.status.success()
            && manifest["toolchain"] == String::from_utf8(compiler.stdout)?.trim()
            && manifest["external_inputs"] == facts["external"],
        "Release receipt toolchain or external inputs changed"
    );
    ensure!(
        manifest["source_bindings_sha256"] == bindings::verify(root)?["sha256"]
            && manifest["cargo_events_sha256"] == digest(&events)?,
        "Release source bindings or artifacts changed"
    );
    verify_sources(manifest, &facts["current"])?;
    for (file, sha) in iec_assets::verify(root)? {
        let name = file
            .strip_prefix(root)?
            .to_str()
            .context("Invalid IEC filename")?;
        ensure!(
            facts["current"][name] == sha,
            "Missing or substituted IEC input {name}"
        );
    }
    let args = manifest["command"]
        .as_array()
        .context("Missing Cargo command")?;
    let prefix = [
        "cargo",
        "test",
        "--locked",
        "--release",
        "--all-features",
        "-j",
    ];
    ensure!(
        args.len() > 8
            && args.iter().zip(prefix).all(|(v, k)| v == k)
            && args[6]
                .as_str()
                .and_then(|s| s.parse::<usize>().ok())
                .is_some_and(|n| (1..=2).contains(&n))
            && args[8] == "--message-format=json-render-diagnostics",
        "Wrong Cargo test invocation"
    );
    if facts["require_workspace"] == true
        || args[7] == "--no-fail-fast"
        || manifest.get("workspace_tests_sha256").is_some()
    {
        ensure!(
            args[7] == "--no-fail-fast"
                && args[9..] == ["--workspace", "--exclude", "ng-gateway-bench"],
            "Partial Release cannot satisfy the workspace"
        );
        terminal_proof(directory, manifest, &events)?;
    } else {
        ensure!(
            args[7] == "--no-run" && args.len() > 9,
            "Unexpected compilation mode"
        );
        cargo::events(&events)?;
    }
    Ok(Value::Null)
}

#[cfg(test)]
mod tests {
    use super::verify_sources;
    use anyhow::Result as AnyhowResult;
    use serde_json::json;
    use sha2::{Digest, Sha256};

    #[test]
    fn omitting_a_verifier_or_replacing_an_embedded_file_invalidates_reuse() -> AnyhowResult<()> {
        let mut current = json!({});
        let names = [
            "Cargo.toml",
            "Cargo.lock",
            "rust-toolchain.toml",
            ".gitattributes",
            "ng-gateway-xtask/verification/evidence.py",
            "ng-gateway-xtask/verification/current_results.py",
            "ng-gateway-xtask/verification/system/requirements.txt",
            "ng-gateway-protocols/iec61850/assets/nsd/2016/NSD.xsd",
        ];
        for key in names {
            current[key] = json!("1".repeat(64));
        }
        let manifest = json!({"inputs_sha256":current,"cargo_lock_sha256":current["Cargo.lock"],"source_sha256":hex::encode(Sha256::digest(serde_json::to_vec(&current)?))});
        verify_sources(&manifest, &current)?;
        for key in names {
            let mut copy = current.clone();
            copy[key] = json!("2".repeat(64));
            assert!(verify_sources(&manifest, &copy).is_err());
            copy.as_object_mut().expect("inputs").remove(key);
            assert!(verify_sources(&manifest, &copy).is_err());
        }
        Ok(())
    }
}
