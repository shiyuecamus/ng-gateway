//! Treat templates and compile-only sources as verified only with matching live consumers.
use super::{NonModuleSource, NonModuleState};
use crate::{
    architecture::{
        authored::{
            native_review::{CargoCase, Witnesses},
            Evidence,
        },
        semantic_receipt::checked_path,
    },
    verify::{
        abi::digest,
        compiler::{self, Stage, OPCUA, OPCUA_DIR},
        evidence::read_json,
    },
};
use anyhow::{ensure, Context, Result as AnyhowResult};
use serde_json::Value;
use std::{
    collections::BTreeMap,
    fs,
    path::{Path, PathBuf},
};

const TEMPLATE: &str = "tests/support/src/identity/native_plugin_identity.rs";
const IDENTITY: &str = "tests/support/src/identity.rs";
const MANIFEST: &str = "ng-gateway-native/Cargo.toml";
const TEST: &str = "ng-gateway-native/tests/plugin_identity_gate.rs";
const CASE: &str = "each_role_accepts_identity";

fn inputs(
    root: &Path,
    evidence: &Evidence<'_>,
    paths: &[&str],
) -> AnyhowResult<BTreeMap<PathBuf, String>> {
    let mut verified = BTreeMap::new();
    for &name in paths {
        let path = Path::new(name);
        let sha = digest(&checked_path(root, path)?)?;
        if let Some(release) = evidence.release {
            ensure!(
                release.manifest["inputs_sha256"][name] == sha,
                "Unbound compiler input {name}"
            );
        }
        verified.insert(path.to_owned(), sha);
    }
    Ok(verified)
}

fn identity(
    root: &Path,
    evidence: &Evidence<'_>,
    witnesses: &Witnesses,
) -> AnyhowResult<NonModuleSource> {
    let mut report = NonModuleSource {
        source: TEMPLATE.into(),
        kind: "runtime_rustc_template".into(),
        package: "ng-gateway-test-support".into(),
        state: NonModuleState::Deferred,
        inputs_sha256: inputs(root, evidence, &[TEMPLATE, IDENTITY])?,
        detail: "Awaiting the exact native identity and retirement witness".into(),
    };
    let (Some(release), Some(path)) = (evidence.release, evidence.catalogue) else {
        return Ok(report);
    };
    let target = &release.roots.intermediates;
    ensure!(
        path.starts_with(target) && path.canonicalize()? == path,
        "Different native identity inventory"
    );
    let key = CargoCase {
        package: "ng-gateway-native".into(),
        target: "plugin_identity_gate".into(),
        source: TEST.into(),
        case: CASE.into(),
    };
    let witness = witnesses
        .tests
        .get(&key)
        .context("Missing both-role identity test")?;
    let executable = witness.executable.verified_path(root)?;
    let receipt = witness.terminal.verified_path(root)?;
    let proof: Value = read_json(&receipt)?;
    let owned = receipt.with_file_name("fixture-runtime");
    ensure!(
        executable.parent() == Some(target.join("release/deps").as_path())
            && receipt.starts_with(target)
            && witness.build.verified_path(root)? == release.directory.join("build-receipt.json")
            && proof["fixture_runtime_retired"] == true
            && owned.canonicalize()? == owned
            && fs::read_dir(&owned)?.next().is_none()
            && release
                .events
                .iter()
                .filter(|event| event["reason"] == "compiler-artifact"
                    && event["profile"]["test"] == true
                    && event["executable"].as_str() == executable.to_str()
                    && event["target"]["name"] == "plugin_identity_gate"
                    && event["target"]["kind"] == serde_json::json!(["test"])
                    && event["target"]["src_path"].as_str() == root.join(TEST).to_str()
                    && event["manifest_path"].as_str() == root.join(MANIFEST).to_str())
                .count()
                == 1,
        "Native identity test did not use its current Cargo target or left owned material"
    );
    report.inputs_sha256 = inputs(
        root,
        evidence,
        &[
            TEMPLATE,
            IDENTITY,
            MANIFEST,
            TEST,
            "Cargo.toml",
            "Cargo.lock",
            "rust-toolchain.toml",
            "tests/support/Cargo.toml",
            "tests/support/src/lib.rs",
            "ng-gateway-sdk/src/ffi/abi.rs",
            "ng-gateway-sdk/abi/ng_gateway_plugin_v3.h",
            "ng-gateway-sdk/build.rs",
            "ng-gateway-sdk/Cargo.toml",
        ],
    )?;
    let originals = report
        .inputs_sha256
        .iter()
        .map(|(file, hash)| (file.as_path(), hash.as_str()))
        .collect();
    witness.verify(root, &witnesses.compiler, &originals)?;
    report.state = NonModuleState::CompilerEvidenceConfirmed;
    report.detail = "The selected native test loaded both roles and retired the fixture.".into();
    Ok(report)
}

pub(super) fn sources(
    root: &Path,
    evidence: &Evidence<'_>,
    witnesses: &Witnesses,
) -> AnyhowResult<Vec<NonModuleSource>> {
    let mut classified = vec![identity(root, evidence, witnesses)?];
    let checked = if let (Some(release), Some(directory)) = (evidence.release, evidence.contracts) {
        ensure!(
            directory.parent() == release.directory.parent()
                && directory.canonicalize()? == directory,
            "OPC UA compiler output is outside the current Release"
        );
        let observed = compiler::opcua(
            root,
            release,
            &directory.join("opcua-macro-compile"),
            Stage::Replay,
        )?;
        let report: Value = read_json(&directory.join("report.json"))?;
        ensure!(
            report["build"] == release.identity && report["opcua_macro_compile"] == observed,
            "OPC UA compilation and contract report disagree"
        );
        Some(observed)
    } else {
        None
    };
    for (name, exit) in OPCUA {
        let source = format!("{OPCUA_DIR}/{name}");
        let hashes = inputs(
            root,
            evidence,
            &[
                &source,
                "ng-gateway-xtask/src/verify/compiler.rs",
                "ng-gateway-xtask/src/verify/contracts/mod.rs",
            ],
        )?;
        let mut report = NonModuleSource {
            source: source.clone().into(),
            kind: "contracts_rustc_fixture".into(),
            package: "ng-driver-opcua".into(),
            state: NonModuleState::Deferred,
            inputs_sha256: hashes,
            detail: if evidence.contracts.is_some() {
                "OPC UA compiler output is outside the current Release"
            } else {
                "Awaiting the shared Contracts compiler output"
            }
            .into(),
        };
        if let Some(ref proof) = checked {
            let found = proof["cases"]
                .as_array()
                .context("No OPC UA compiler evidence")?;
            ensure!(
                found
                    .iter()
                    .filter(|row| row["source"] == source
                        && row["exit_code"] == exit
                        && row["source_sha256"] == report.inputs_sha256[&report.source])
                    .count()
                    == 1,
                "Missing exact OPC UA outcome {name}"
            );
            report.state = NonModuleState::CompilerEvidenceConfirmed;
            report.detail = format!(
                "Verified rustc exit {exit} for {name} with the selected Release dependencies."
            );
        }
        classified.push(report);
    }
    Ok(classified)
}

#[cfg(test)]
#[path = "../../../../tests/unit/non_module_sources.rs"]
mod tests;
