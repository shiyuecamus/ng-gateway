//! Run a single registered host comparison in one private workspace.
use super::{
    cohort::Cohort, coverage, matrix::Matrix, rounds::Experiment, sdk_mapping, trials::Physical,
    workbook::Batch,
};
use crate::{
    package::{native::Target, xsd},
    verify::{
        abi::digest,
        evidence::{read_json, valid_hash, UiManifest},
        peer::Peer,
        performance::runner::{self, Invocation},
        system::inputs::ContextInputs,
        Comparison,
    },
    workspace_root,
};
use anyhow::{ensure, Context, Result as AnyhowResult};
use ng_gateway_ui_manifest::UiTreeId;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::{fs, path::Path};

const MODE: &str = "gateway";

/// Keep the verified, path-independent originals needed to review an off-host measurement.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct External {
    ui_manifest: UiManifest,
    validator: xsd::Manifest,
    modbus_peer_sha256: String,
}

impl External {
    fn capture(inputs: &ContextInputs) -> AnyhowResult<Self> {
        Ok(Self {
            ui_manifest: UiManifest::read(&inputs.store, inputs.ui_tree.parse()?)?,
            validator: xsd::Manifest::read(
                inputs
                    .validator
                    .parent()
                    .context("No validator generation")?,
            )?,
            modbus_peer_sha256: digest(&inputs.modbus)?,
        })
    }

    fn verify(&self, report: &Value, target: Target) -> AnyhowResult<()> {
        self.ui_manifest
            .verify(UiTreeId::deserialize(&report["ui_tree"])?)?;
        ensure!(
            self.validator.executed(target)? == report["xsd_validator_sha256"]
                && self.modbus_peer_sha256 == report["modbus_peer_sha256"],
            "Changed input artifact or runtime role"
        );
        Ok(())
    }
}

fn execute(job: &Invocation<'_>, suite: Comparison) -> AnyhowResult<Value> {
    let matrix = Matrix::read(job.root, suite)?;
    let work = job.scratch.capture(suite.name())?;
    for selected in matrix.zero.inputs() {
        ensure!(
            job.inputs.hashes[selected] == digest(&job.root.join(selected))?,
            "Unbound zero-rule methodology source {selected}"
        );
    }
    let resources = ContextInputs::capture(job.root, job.run)?;
    ensure!(
        resources.source == *job.inputs,
        "Changed host build or external input"
    );
    let mut report = json!({"schema_version":3,"domain":suite.name(),"suite":MODE,"profile":"release",
        "coverage":"incomplete","remaining":[suite.name()],"thermal":super::thermal::capture(job.root,&work,job.run)?});
    resources.identify(&mut report)?;
    job.identify(&mut report)?;
    let originals = External::capture(&resources)?;
    originals.verify(&report, Target::host()?)?;
    report["external_inputs"] = serde_json::to_value(originals)?;
    let target = job.root.join("target");
    let peer = Peer::build(job.root, &work, job.run)?;
    report["observer_sha256"] = json!(peer.sha256);
    let source = &job.inputs.identity;
    let compiler = source["toolchain"]
        .as_str()
        .context("Missing measured toolchain")?;
    if suite.sdk_profile() {
        report["sdk_mapping"] =
            sdk_mapping::capture(job.root, &target, &work.join("sdk-mapping"), job.run)?;
    }
    let batch = Batch::generate(
        job.root,
        &target,
        &work.join("workbooks"),
        &matrix.inputs,
        compiler,
        job.run,
    )?;
    let physical = Physical::open(
        job.root,
        &batch,
        job.run,
        &resources.modbus,
        &resources.validator,
    )?;
    let cohort = Cohort::build(
        job.root,
        &work.join("assembly"),
        source["source_sha256"]
            .as_str()
            .context("Missing active product source")?,
        &matrix,
        job.run,
    )?;
    let original = cohort.proof()?;
    resources.verify(job.root, job.run)?;
    let host = Experiment {
        physical: &physical,
        peer: &peer,
        matrix: &matrix,
        cohort: &cohort,
    };
    let measurements = work.join("measurements");
    fs::create_dir(&measurements)?;
    let samples = host.observe(&measurements)?;
    peer.verified()?;
    for &input in &matrix.inputs {
        batch.channels(input)?;
    }
    ensure!(
        original == cohort.proof()?,
        "Observed products or frozen sources changed"
    );
    report["workbooks"] = batch.proof;
    report["assembly"] = original;
    report["host_measurements"] = samples;
    let verdict =
        coverage::verify(job.root, &matrix, &report["host_measurements"]).and_then(|groups| {
            report["workloads"] = groups;
            super::review::inputs(&matrix, &report)?;
            Ok(())
        });
    match verdict {
        Ok(()) => {
            report["coverage"] = json!("complete");
            report["remaining"] = json!([]);
            report["state"] = json!("PASSED");
        }
        Err(reason) => {
            report["state"] = json!("FAILED");
            report["error"] = json!(format!("{reason:#}"));
        }
    }
    Ok(report)
}

pub(in crate::verify) fn inspect(
    root: &Path,
    suite: Comparison,
    report: &Value,
) -> AnyhowResult<()> {
    ensure!(
        report["suite"] == MODE
            && report["schema_version"] == 3
            && report["profile"] == "release"
            && report["domain"] == suite.name()
            && report["state"] == "PASSED"
            && report["error"].is_null()
            && report["coverage"] == "complete"
            && report["remaining"] == json!([])
            && [
                "source_sha256",
                "verification_inputs_sha256",
                "cargo_lock_sha256",
                "observer_sha256",
                "modbus_peer_sha256",
                "xsd_validator_sha256",
                "ui_tree",
                "verifier_sha256"
            ]
            .iter()
            .all(|&key| valid_hash(&report[key])),
        "Missing or incomplete host comparison for {}",
        suite.name()
    );
    let matrix = Matrix::read(root, suite)?;
    let target = Target::compiler_host(report["toolchain"].as_str().context("Missing compiler")?)?;
    External::deserialize(&report["external_inputs"])?.verify(report, target)?;
    if suite.sdk_profile() {
        sdk_mapping::verify(&report["sdk_mapping"])?;
    } else {
        ensure!(
            report.get("sdk_mapping").is_none(),
            "Unexpected SDK measurement"
        );
    }
    let groups = coverage::verify(root, &matrix, &report["host_measurements"])?;
    ensure!(report["workloads"] == groups, "Mismatched workload summary");
    super::review::inputs(&matrix, report)
}

pub(in crate::verify) fn run(suite: Comparison) -> AnyhowResult<()> {
    let root = workspace_root()?.canonicalize()?;
    let path = runner::output(&root, suite.name(), MODE)?;
    let record = match runner::capture(|job| execute(job, suite)) {
        Ok(report) => report,
        Err(error) => {
            if let Err(write) = runner::failure(&path, suite.name(), MODE, &error) {
                return Err(error)
                    .context(format!("Cannot record original host failure: {write:#}"));
            }
            return Err(error);
        }
    };
    runner::publish(&path, &record)?;
    if let Some(reason) = record["error"].as_str() {
        anyhow::bail!("Host comparison failed: {reason}");
    }
    inspect(&root, suite, &read_json(&path)?)
}
