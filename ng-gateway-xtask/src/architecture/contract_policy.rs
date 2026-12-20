//! Bind the current Contracts command's exact rule cases to the architecture audit.

use super::authored::Evidence;
use crate::verify::{
    abi::digest,
    compiler::{self, Stage},
    contracts,
    evidence::read_json,
    terminal::TerminalState,
};
use anyhow::{ensure, Context, Result as AnyhowResult};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::{collections::BTreeSet, path::Path};

const RULES: [&str; 7] = [
    "CT001", "CT002", "CT003", "CT005", "CT006", "CT007", "CT008",
];

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Report {
    rules: Vec<String>,
    report_sha256: String,
}

impl Report {
    pub(super) fn read(root: &Path, evidence: &Evidence<'_>) -> AnyhowResult<Option<Self>> {
        let Some(directory) = evidence.contracts else {
            return Ok(None);
        };
        let release = evidence
            .release
            .context("No current Release for contract evidence")?;
        ensure!(
            directory.canonicalize()? == directory
                && directory.starts_with(&release.roots.intermediates)
                && directory.parent() == release.directory.parent(),
            "Contract evidence escaped the current target"
        );
        let path = directory.join("report.json");
        let report_sha256 = digest(&path)?;
        let result: Value = read_json(&path)?;
        ensure!(
            result["build"] == release.identity
                && result["inputs_sha256"] == release.manifest["inputs_sha256"]
                && result["cargo_events_sha256"] == release.identity["cargo_events_sha256"]
                && result["scope"] == "current_wire_contracts"
                && result["coverage"] == "complete"
                && result["remaining"] == json!([]),
            "Different or incomplete normal Contracts report"
        );
        contracts::obligations(&result["case_obligations"])?;
        let codegen = directory.join("schema-typescript");
        let generated = codegen.join("report.json");
        let raw: Value = read_json(&generated)?;
        ensure!(
            TerminalState::deserialize(&result["schema_codegen"]["state"])?
                == TerminalState::Passed
                && TerminalState::deserialize(&raw["state"])? == TerminalState::Passed
                && result["schema_codegen"]["roots"] == raw["roots"]
                && result["schema_codegen"]["report_sha256"] == digest(&generated)?
                && raw["inputs_sha256"]
                    .as_object()
                    .is_some_and(|files| !files.is_empty()
                        && files
                            .iter()
                            .all(|(k, v)| result["inputs_sha256"].get(k) == Some(v))),
            "Changed contract code generation"
        );
        ensure!(
            contracts::outputs(&json!({"directory":codegen,"report":raw,"cases":result["cases"]}))?
                == raw["outputs_sha256"],
            "Contract generator outputs changed after production"
        );
        ensure!(
            result["sort_ownership"]
                == compiler::sort(
                    root,
                    release,
                    &directory.join("sort-ownership"),
                    Stage::Replay
                )?
                && result["opcua_macro_compile"]
                    == compiler::opcua(
                        root,
                        release,
                        &directory.join("opcua-macro-compile"),
                        Stage::Replay
                    )?
                && report_sha256 == digest(&path)?,
            "Changed contract compiler observations"
        );
        let rules = result["case_obligations"]
            .as_object()
            .context("No verified contract obligations")?
            .keys()
            .cloned()
            .collect();
        let report = Self {
            rules,
            report_sha256,
        };
        let actual: BTreeSet<_> = report.rules.iter().map(String::as_str).collect();
        ensure!(
            actual.len() == report.rules.len()
                && actual == BTreeSet::from(RULES)
                && report.report_sha256.len() == 64
                && report
                    .report_sha256
                    .bytes()
                    .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte)),
            "Contracts proof omits an approved rule or its verified report identity"
        );
        Ok(Some(report))
    }

    pub(super) fn rules(&self) -> impl Iterator<Item = &'static str> {
        RULES.into_iter()
    }
}
