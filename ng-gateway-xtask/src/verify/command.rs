//! Bind each in-process gate to its public invocation, shared build and source snapshot.
use super::{
    bindings::Gate,
    evidence::{Fingerprint, ObservedInput, Original, Transcript, MAX_BYTES},
    qualification::status::Inventory,
    receipts::SUMMARY_LIMIT,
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
    pub(super) fn capture(
        base: &Path,
        gate: Gate,
        summary: &Value,
        original: &Original,
    ) -> AnyhowResult<Self> {
        let directory = base.join(gate.name());
        original.recheck(&directory.join("report.json"))?;
        let (gate_row, projection) =
            ObservedInput::json(&directory.join("gate.json"), SUMMARY_LIMIT)?;
        let bytes = original.metadata.len();
        ensure!(
            (1..=gate.report_limit()).contains(&bytes)
                && gate_row == *summary
                && summary["report_sha256"] == original.sha256,
            "Original {} report changed before retirement",
            gate.name()
        );
        let commitment = seal(gate.name(), bytes, &original.sha256, &projection.sha256)?;
        Ok(Self {
            report_bytes: bytes,
            commitment,
        })
    }

    pub(super) fn verify(report: &Value, inventory: &Inventory<'_>) -> AnyhowResult<()> {
        let raw = &report["gate_originals"];
        ensure!(
            raw.as_object()
                .is_some_and(|m| m.values().all(Value::is_object)),
            "Invalid named gate originals"
        );
        let mut originals = BTreeMap::<Gate, Self>::deserialize(raw)?;
        ensure!(
            originals.len() == inventory.calls.len(),
            "Wrong original gate count"
        );
        for (&gate, call) in &inventory.calls {
            let receipt = originals
                .remove(&gate)
                .context("Missing or repeated original gate")?;
            let raw = call.original.context("Missing report digest")?;
            let projection = Transcript::compact(call.row)?;
            let maximum = gate.report_limit();
            ensure!(
                (1..=maximum).contains(&receipt.report_bytes)
                    && receipt.commitment
                        == seal(gate.name(), receipt.report_bytes, raw.into(), &projection)?,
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
    #[serde(borrow)]
    report_sha256: Fingerprint<'a>,
    #[serde(borrow)]
    source_sha256: Fingerprint<'a>,
    #[serde(borrow)]
    release_sha256: Fingerprint<'a>,
    #[serde(borrow)]
    verifier_sha256: Fingerprint<'a>,
}

impl Gate {
    /// Only the two temporary architecture originals use the larger evidence budget.
    pub(super) fn report_limit(self) -> u64 {
        match self {
            Self::Architecture | Self::Audit => MAX_BYTES,
            _ => SUMMARY_LIMIT,
        }
    }

    /// A child worker or caller-supplied argv cannot stand in for an observed gate.
    pub(super) fn inspect<'a>(
        self,
        row: &'a Value,
        source: Fingerprint<'_>,
        verifier: Fingerprint<'_>,
        release: Fingerprint<'_>,
    ) -> AnyhowResult<Fingerprint<'a>> {
        let command = self.command();
        ensure!(
            ["worker_exit", "argv", "terminal"]
                .iter()
                .all(|&key| row.get(key).is_none()),
            "Gate record is not the normal CLI for {command}"
        );
        let outcome = Completed::deserialize(row).with_context(|| {
            format!("{command} lacks a verified successful result or same-run source snapshot")
        })?;
        ensure!(
            row.get("error").is_none_or(Value::is_null)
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
            outcome.source_sha256 == source
                && outcome.verifier_sha256 == verifier
                && outcome.release_sha256 == release,
            "Missing or changed same-run source snapshot for {command}"
        );
        Ok(outcome.report_sha256)
    }
}
