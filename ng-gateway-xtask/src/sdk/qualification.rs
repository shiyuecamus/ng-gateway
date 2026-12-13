//! Validate independent budget callbacks and product journeys before recording a release.
use anyhow::{ensure, Context, Result as AnyhowResult};
use serde::Deserialize;
use std::collections::{BTreeMap, BTreeSet};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Trace {
    observed: u64,
    charged: u64,
    released: u64,
    retained: u64,
    dropped: u64,
    limited: u32,
    retired: u32,
}

impl Trace {
    pub(super) fn verify(&self, header: &str) -> AnyhowResult<()> {
        ensure!(
            (2048..=32768).contains(&self.observed)
                && self.charged >= self.observed
                && self.released == self.charged
                && self.retained > 0
                && self.retained == self.dropped,
            "The independent host did not observe and recover the SDK charge"
        );
        for (key, status) in [
            ("NG_STATUS_RESOURCE_LIMIT", self.limited),
            ("NG_STATUS_RESOURCE_RETIRED", self.retired),
        ] {
            let declaration = format!("#define {key} {status}");
            ensure!(
                status != 0 && header.lines().filter(|line| *line == declaration).count() == 1,
                "Incorrect SDK budget rejection for {key}"
            );
        }
        ensure!(
            self.retired != self.limited,
            "Distinct admission errors collapsed"
        );
        Ok(())
    }
}

#[derive(Deserialize)]
pub(super) struct Build {
    module_sha256: String,
    lock_sha256: String,
    staged: bool,
    budget: Option<BudgetObservation>,
    admission_sha256: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct BudgetObservation {
    host_sha256: String,
    source_sha256: String,
    header_sha256: String,
    trace: Trace,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Journey {
    platform: String,
    image_config: String,
    host_sha256: String,
    host_run_id: String,
    installation_sha256: String,
    installed: BTreeMap<String, String>,
    driver_duplicate_refused: bool,
    driver_reference_observed: bool,
    samples: [u64; 3],
    physical_writes: u64,
    broker_acknowledged: bool,
    same_sqlite: bool,
    operation_id: String,
    same_operation_on_replay: bool,
    rollback_run_id: String,
    restore_matched_installation: bool,
}

fn sha256(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
}

impl Journey {
    fn verify(&self, owners: &BTreeMap<String, Build>) -> AnyhowResult<()> {
        ensure!(
            self.image_config
                .strip_prefix("sha256:")
                .is_some_and(sha256)
                && sha256(&self.host_sha256)
                && sha256(&self.installation_sha256)
                && sha256(&self.host_run_id)
                && sha256(&self.rollback_run_id)
                && self.host_run_id != self.rollback_run_id,
            "Missing or reused host identity on {}",
            self.platform
        );
        ensure!(
            self.samples.iter().all(|count| *count > 0)
                && self.physical_writes == 1
                && self.driver_duplicate_refused
                && self.driver_reference_observed
                && self.broker_acknowledged
                && self.same_sqlite
                && !self.operation_id.is_empty()
                && self.same_operation_on_replay
                && self.restore_matched_installation,
            "Incomplete independent business, restart or rollback evidence on {}",
            self.platform
        );
        ensure!(self.installed.len() == 2, "Unexpected installed modules");
        for role in ["northward", "southward"] {
            let build = owners.get(role).context("Missing compiled module")?;
            if role == "southward" {
                ensure!(
                    build.admission_sha256.as_deref().is_some_and(sha256),
                    "Missing southward plan boundary test"
                );
            }
            ensure!(
                build.budget.is_none() && self.installed.get(role) == Some(&build.module_sha256),
                "Installed {role} image differs from the compiled consumer"
            );
        }
        Ok(())
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Qualification {
    builds: BTreeMap<String, BTreeMap<String, Build>>,
    runs: [Journey; 2],
    staged: bool,
}

impl Qualification {
    pub(super) fn verify(
        &self,
        header: &str,
        header_digest: &str,
        witness_digest: &str,
    ) -> AnyhowResult<()> {
        ensure!(
            self.builds.len() == 2,
            "Expected two Linux compiler environments"
        );
        let mut observed = BTreeSet::new();
        let mut modules = BTreeSet::new();
        for run in &self.runs {
            let arch = run
                .platform
                .strip_prefix("linux/")
                .context("Expected Linux")?;
            ensure!(
                matches!(arch, "amd64" | "arm64") && observed.insert(arch),
                "Repeated or unsupported platform {}",
                run.platform
            );
            let owners = self
                .builds
                .get(arch)
                .context("Unmatched build and runtime")?;
            ensure!(owners.len() == 3, "All three SDK consumers are required");
            for build in owners.values() {
                ensure!(
                    build.staged == self.staged
                        && sha256(&build.lock_sha256)
                        && sha256(&build.module_sha256)
                        && modules.insert(&build.module_sha256),
                    "Invalid compiler inputs or reused image on {arch}"
                );
            }
            let proof = owners
                .get("budget")
                .and_then(|build| build.budget.as_ref())
                .context("Missing independent SDK budget host")?;
            ensure!(
                sha256(&proof.host_sha256)
                    && proof.header_sha256 == header_digest
                    && proof.source_sha256 == witness_digest,
                "Budget probe sources changed"
            );
            proof.trace.verify(header)?;
            run.verify(owners)?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::Trace;

    #[test]
    fn callback_ownership_and_refusal_are_independent_obligations() {
        let header = "#define NG_STATUS_RESOURCE_LIMIT 3\n#define NG_STATUS_RESOURCE_RETIRED 4\n";
        let mut trace = Trace {
            observed: 2096,
            charged: 2169,
            released: 2169,
            retained: 1,
            dropped: 1,
            limited: 3,
            retired: 4,
        };
        assert!(trace.verify(header).is_ok());
        trace.released -= 1;
        assert!(trace.verify(header).is_err());
        trace.released += 1;
        trace.dropped = 0;
        assert!(trace.verify(header).is_err());
        trace.dropped = 1;
        trace.retired = trace.limited;
        assert!(trace.verify(header).is_err());
    }
}
