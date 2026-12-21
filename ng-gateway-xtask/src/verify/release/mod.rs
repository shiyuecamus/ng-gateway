//! A shared Release remains usable only while all of its inputs and raw terminals agree.
use super::{
    abi::digest,
    cargo,
    evidence::{valid_hash, ObservedInput, Transcript},
    execution,
    receipts::SUMMARY_LIMIT,
    terminal::TerminalState,
};
use anyhow::{ensure, Context, Result as AnyhowResult};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeMap,
    fs::File,
    io::{BufReader, Read},
    path::Path,
};

pub(crate) mod capture;
pub(crate) mod inputs;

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
    Transcript::compact(&present)
}

fn verify_sources(manifest: &Value, observed: &Value) -> AnyhowResult<()> {
    let expected = &manifest["inputs_sha256"];
    for name in [
        "Cargo.toml",
        "Cargo.lock",
        "rust-toolchain.toml",
        ".gitattributes",
        "ng-gateway-xtask/src/verify/evidence.rs",
        "ng-gateway-xtask/src/verify/qualification/mod.rs",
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
    let (record, test_original) = ObservedInput::json(&record_path, SUMMARY_LIMIT)?;
    let (state, command_original) = ObservedInput::json(&state_path, SUMMARY_LIMIT)?;
    let products = directory.join("artifacts");
    ensure!(
        manifest["workspace_tests_sha256"] == test_original.sha256
            && record["schema_version"] == 1
            && record["source_sha256"] == manifest["source_sha256"]
            && record["build_finished_success"] == true
            && record["cargo_terminal_sha256"] == command_original.sha256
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
            && matches!(
                TerminalState::read_command(&state)?,
                TerminalState::Passed | TerminalState::Failed
            ),
        "Invalid workspace test command terminal or source identity"
    );
    ensure!(
        state["log"]
            == json!({"path":stdout,"sha256":digest(&stdout)?,"bytes":stdout.metadata()?.len()})
            && state["stderr"]
                == json!({"path":stderr,"sha256":digest(&stderr)?,"bytes":stderr.metadata()?.len()}),
        "Workspace test raw streams changed"
    );
    let length = events.metadata()?.len();
    ensure!(
        length <= execution::LOG_BYTES && record["test_stdout_start_bytes"] == length,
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
            "ng-gateway-xtask/src/verify/evidence.rs",
            "ng-gateway-xtask/src/verify/qualification/mod.rs",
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
