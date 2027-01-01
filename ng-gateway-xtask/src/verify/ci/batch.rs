//! Bind validated job terminals to one invocation. Product bytes are selected
//! by the platform verifier. The verification method is selected before jobs run.

use super::{inputs::FILES, Job, RunIdentity, Sealed, Selected, VerifierSource};
use crate::{
    build_artifacts,
    verify::evidence::{Fingerprint, Transcript},
};
use anyhow::{ensure, Context, Result as AnyhowResult};
use clap::ValueEnum;
use serde::Deserialize;
use serde_json::Value;
use std::collections::BTreeMap;

/// Inputs common to the distributed verifier. Per-job external programs,
/// pinned originals and runtime evidence remain in the checked terminals.
pub(super) fn verification(selection: &Value) -> AnyhowResult<String> {
    let methods = &selection["engineering"]["verification_inputs_sha256"];
    let verifier = &selection["verifier_sha256"];
    Fingerprint::try_from(methods)?;
    Fingerprint::try_from(verifier)?;
    let mut inputs = BTreeMap::new();
    for (key, _) in FILES {
        inputs.insert(key, <&str>::from(Fingerprint::try_from(&selection[key])?));
    }
    for name in ["rustc", "cargo"] {
        let version = selection[name]
            .as_str()
            .filter(|s| !s.trim().is_empty())
            .context("Missing verification toolchain")?;
        inputs.insert(name, version);
    }
    Transcript::compact(&("verification-tool-v2", verifier, methods, inputs))
}

pub(super) struct Batch<'a> {
    pub(super) production: &'a str,
    pub(super) verification: String,
    pub(super) identity: String,
}

/// Called after independent package replay, upstream receipt validation,
/// browser provenance, isolation and the final physical checkout recheck.
pub(super) fn signoff<'a>(
    selection: &Value,
    reports: &BTreeMap<Job, Sealed<'a>>,
    prerequisites: Option<&str>,
) -> AnyhowResult<Batch<'a>> {
    Selected::try_from(selection)?;
    let verification = verification(selection)?;
    ensure!(
        selection["verification_sha256"] == verification,
        "Changed verification method"
    );
    match VerifierSource::deserialize(&selection["verifier_source"])? {
        VerifierSource::Engineering => {
            RunIdentity::hosted(selection)?;
            ensure!(
                prerequisites.is_some_and(build_artifacts::is_sha256),
                "Missing workflow receipts"
            );
            Fingerprint::try_from(&selection["verifier_manifest_sha256"])?;
        }
        VerifierSource::Local => ensure!(
            prerequisites.is_none()
                && selection["attempt"] == "local"
                && selection["run"]
                    .as_str()
                    .is_some_and(|s| !s.trim().is_empty()),
            "Unbound local verification run"
        ),
    }
    let mut terminals = BTreeMap::new();
    for job in Job::value_variants() {
        let row = reports
            .get(job)
            .context("Missing job terminal at signoff")?;
        ensure!(
            row.job == *job && row.selection == selection,
            "Misassigned job terminal"
        );
        terminals.insert(*job, row.terminal_sha256.as_str());
    }
    let packaged = reports
        .get(&Job::Packaging)
        .context("Missing package identity")?
        .report;
    let production = <&str>::from(Fingerprint::try_from(&packaged["production_sha256"])?);
    let identity = Transcript::compact(&(
        "qualification-batch-v1",
        selection,
        production,
        &verification,
        terminals,
        prerequisites,
    ))?;
    Ok(Batch {
        production,
        verification,
        identity,
    })
}

#[cfg(test)]
mod tests {
    use super::{super::delivery_inventory, *};
    use serde_json::json;

    fn selected() -> AnyhowResult<Value> {
        let mut value = delivery_inventory::identity();
        value["cargo"] = json!("cargo test toolchain");
        value["verifier_manifest_sha256"] = json!("9".repeat(64));
        for (n, (key, _)) in FILES.iter().enumerate() {
            value[*key] = json!(format!("{:064x}", n + 1));
        }
        value["verification_sha256"] = json!(verification(&value)?);
        Ok(value)
    }

    fn terminals<'a>(
        selection: &'a Value,
        package: &'a Value,
    ) -> AnyhowResult<BTreeMap<Job, Sealed<'a>>> {
        let mut output = BTreeMap::new();
        for (i, &job) in Job::value_variants().iter().enumerate() {
            output.insert(
                job,
                Sealed {
                    job,
                    selection,
                    arguments: Vec::new(),
                    report: package,
                    report_sha256: Fingerprint::try_from(&package["message"])?,
                    terminal_sha256: format!("{:064x}", i + 1),
                },
            );
        }
        Ok(output)
    }

    #[test]
    fn changed_method_rejects_the_previous_attempt_even_with_identical_products() -> AnyhowResult<()>
    {
        let first = selected()?;
        let upstream = "a".repeat(64);
        let evidence = json!({"production_sha256":"b".repeat(64),"message":"c".repeat(64)});
        let original = terminals(&first, &evidence)?;
        let old = signoff(&first, &original, Some(&upstream))?;
        let mut changed = first.clone();
        changed["engineering"]["verification_inputs_sha256"] = json!("4".repeat(64));
        assert!(signoff(&changed, &terminals(&changed, &evidence)?, Some(&upstream)).is_err());
        changed["verification_sha256"] = json!(verification(&changed)?);
        assert!(signoff(&changed, &original, Some(&upstream)).is_err());
        let next = signoff(&changed, &terminals(&changed, &evidence)?, Some(&upstream))?;
        assert_eq!(old.production, next.production);
        assert_ne!(old.verification, next.verification);
        assert_ne!(old.identity, next.identity);
        Ok(())
    }

    #[test]
    fn batch_rejects_legacy_receipts_missing_roles_and_cross_run_substitutions() -> AnyhowResult<()>
    {
        let first = selected()?;
        let upstream = "1".repeat(64);
        let evidence = json!({"production_sha256":"2".repeat(64),"message":"3".repeat(64)});
        let mut original = terminals(&first, &evidence)?;
        let before = signoff(&first, &original, Some(&upstream))?;
        assert!(signoff(&first, &original, None).is_err());
        for field in [
            "run",
            "attempt",
            "ui_lock",
            "semantic_lock",
            "cargo_lock",
            "gitlink",
            "verifier_sha256",
        ] {
            let mut other = first.clone();
            other[field] = json!("7".repeat(64));
            assert!(
                signoff(&other, &original, Some(&upstream)).is_err(),
                "{field}"
            );
        }
        let old = json!({"message":"3".repeat(64)});
        assert!(signoff(&first, &terminals(&first, &old)?, Some(&upstream)).is_err());
        let mut removed = original.remove(&Job::Browser).context("browser")?;
        assert!(signoff(&first, &original, Some(&upstream)).is_err());
        removed.terminal_sha256 = "7".repeat(64);
        original.insert(Job::Browser, removed);
        let after = signoff(&first, &original, Some(&upstream))?;
        assert_eq!(before.production, after.production);
        assert_eq!(before.verification, after.verification);
        assert_ne!(before.identity, after.identity);
        Ok(())
    }
}
