//! Bind each in-process gate to its public invocation, shared build and source snapshot.
use super::{
    abi::digest,
    bindings::Gate,
    evidence::{read_json, Fingerprint},
    qualification::Coverage,
    receipts::SUMMARY_LIMIT,
    terminal::TerminalState,
};
use anyhow::{ensure, Context, Result as AnyhowResult};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::{collections::BTreeMap, path::Path};

/// An internal consistency witness, authenticated externally by the producing
/// job's same-attempt output. Neither underlying file is re-created by a reviewer.
#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct GateReceipt {
    report_bytes: u64,
    commitment: String,
}

fn seal(owner: &str, bytes: u64, original: &str, projection: &str) -> AnyhowResult<String> {
    Ok(hex::encode(Sha256::digest(serde_json::to_vec(&(
        owner, bytes, original, projection,
    ))?)))
}

impl GateReceipt {
    pub(super) fn capture(base: &Path, gate: Gate, summary: &Value) -> AnyhowResult<Self> {
        let directory = base.join(gate.name());
        let body = directory.join("report.json");
        let row = directory.join("gate.json");
        let bytes = body.symlink_metadata()?;
        let hash = digest(&body)?;
        ensure!(
            bytes.is_file()
                && bytes.len() > 0
                && row.symlink_metadata()?.is_file()
                && read_json::<Value>(&row)? == *summary
                && summary["report_sha256"] == hash,
            "Original {} report changed before retirement",
            gate.name()
        );
        let commitment = seal(gate.name(), bytes.len(), &hash, &digest(&row)?)?;
        Ok(Self {
            report_bytes: bytes.len(),
            commitment,
        })
    }

    pub(super) fn verify(report: &Value, gates: &[Gate]) -> AnyhowResult<()> {
        let mut originals = BTreeMap::<String, Self>::deserialize(&report["gate_originals"])?;
        let rows = report["commands"]
            .as_array()
            .context("Missing gate terminal")?;
        ensure!(
            rows.len() == gates.len() && originals.len() == gates.len(),
            "Wrong original gate count"
        );
        for row in rows {
            let gate = Gate::try_from(row["command"].as_str().context("Unnamed command")?)?;
            let receipt = originals
                .remove(gate.name())
                .context("Missing or repeated original gate")?;
            let raw = row["report_sha256"]
                .as_str()
                .context("Missing report digest")?;
            let projection = hex::encode(Sha256::digest(serde_json::to_vec(row)?));
            let maximum = if matches!(gate, Gate::Architecture | Gate::Audit) {
                64 * 1024 * 1024
            } else {
                SUMMARY_LIMIT
            };
            ensure!(
                gates.contains(&gate)
                    && (1..=maximum).contains(&receipt.report_bytes)
                    && receipt.commitment
                        == seal(gate.name(), receipt.report_bytes, raw, &projection)?,
                "Substituted original {} report or gate projection",
                gate.name()
            );
        }
        Ok(())
    }
}

#[derive(Deserialize)]
struct Completed<'a> {
    owner: Gate,
    scope: &'a str,
    coverage: Coverage,
    state: TerminalState,
    exit_code: i32,
    #[serde(borrow, rename = "report_sha256")]
    _report: Fingerprint<'a>,
    #[serde(borrow)]
    source_sha256: Fingerprint<'a>,
    #[serde(borrow)]
    release_sha256: Fingerprint<'a>,
    #[serde(borrow)]
    verifier_sha256: Fingerprint<'a>,
}

impl Gate {
    /// A child worker or caller-supplied argv cannot stand in for an observed gate.
    pub(super) fn inspect(self, row: &Value, current: &Value, release: &Value) -> AnyhowResult<()> {
        let command = self.command();
        ensure!(
            row["command"] == command
                && ["worker_exit", "argv", "terminal"]
                    .iter()
                    .all(|&key| row.get(key).is_none()),
            "Gate record is not the normal CLI for {command}"
        );
        let outcome = Completed::deserialize(row).with_context(|| {
            format!("{command} lacks a verified successful result or same-run source snapshot")
        })?;
        ensure!(
            outcome.state == TerminalState::Passed
                && outcome.exit_code == 0
                && outcome.coverage == Coverage::Complete
                && row.get("error").is_none_or(Value::is_null)
                && [
                    "report_error",
                    "detail",
                    "failure",
                    "cleanup_error",
                    "interruption"
                ]
                .iter()
                .all(|&name| row.get(name).is_none())
                && row
                    .get("unresolved")
                    .is_none_or(|v| v.as_object().is_some_and(|o| o.is_empty())),
            "{command} did not finish successfully or lacks a verified successful result"
        );
        ensure!(
            outcome.owner == self && outcome.scope == self.scope(),
            "Wrong gate owner or scope for {command}"
        );
        ensure!(
            outcome.source_sha256 == Fingerprint::try_from(&current["source_sha256"])?
                && outcome.verifier_sha256 == Fingerprint::try_from(&current["verifier_sha256"])?
                && outcome.release_sha256 == Fingerprint::try_from(&release["receipt_sha256"])?
                && outcome.source_sha256 == Fingerprint::try_from(&release["source_sha256"])?,
            "Missing or changed same-run source snapshot for {command}"
        );
        Ok(())
    }
}
