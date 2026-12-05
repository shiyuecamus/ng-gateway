//! Bind the current Contracts command's exact rule cases to the architecture audit.

use anyhow::{ensure, Context, Result as AnyhowResult};
use serde::{Deserialize, Serialize};
use std::{collections::BTreeSet, env, path::Path, process::Command};

const EVIDENCE_ENV: &str = "NG_GATEWAY_P01_CONTRACT_RULE_EVIDENCE";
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
    pub(super) fn read(root: &Path) -> AnyhowResult<Option<Self>> {
        if env::var_os(EVIDENCE_ENV).is_none() {
            return Ok(None);
        }
        let output = Command::new("python3.13")
            .args([
                "-B",
                "ng-gateway-xtask/verification/architecture/non_module_sources.py",
                "--contract-rules",
            ])
            .current_dir(root)
            .output()
            .context("Replay the current Contracts rule proof")?;
        ensure!(
            output.status.success(),
            "Invalid Contracts rule evidence: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        let report: Self = serde_json::from_slice(&output.stdout)?;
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
