//! Validate independent budget callbacks and product journeys before recording a release.
use super::{
    compilation::Build,
    consumers::Role,
    record::{self, Selection},
};
use crate::{
    build_artifacts::is_sha256,
    package::native::Target,
    verify::{
        broker,
        terminal::{ExitPolicy, ProcessFacts, TerminalState},
    },
};
use anyhow::{ensure, Context, Result as AnyhowResult};
use serde::{de::Error as DeserializeError, Deserialize, Deserializer};
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet};
use uuid::Uuid;

#[derive(Deserialize, Eq, PartialEq, serde::Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Trace {
    observed: u64,
    charged: u64,
    released: u64,
    exact_limit: u64,
    exact_observed: u64,
    exact_charged: u64,
    exact_released: u64,
    short_limit: u64,
    short_status: u32,
    short_charged: u64,
    short_released: u64,
    retained: u64,
    dropped: u64,
    limited: u32,
    retired: u32,
}

impl Trace {
    pub(super) fn verify(&self, header: &str) -> AnyhowResult<()> {
        ensure!(
            self.exact_limit == self.observed
                && self.exact_observed == self.exact_limit
                && self.exact_charged >= self.exact_observed
                && self.exact_charged == self.exact_released
                && self.short_limit.checked_add(1) == Some(self.exact_limit)
                && self.short_status == self.limited
                && self.short_charged == self.short_released,
            "No independent exact and one-byte-short capacity boundary"
        );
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

#[derive(Deserialize, serde::Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct BudgetObservation {
    pub(super) host_sha256: String,
    source_sha256: String,
    header_sha256: String,
    pub(super) trace: Trace,
}

/// The app queue is the producer's evidence. Mosquitto's log alone ends at the broker.
#[derive(Clone, Deserialize, serde::Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Delivery {
    pub(super) app: i64,
    pub(super) owner: Uuid,
    pub(super) revision: u64,
    pub(super) before: u64,
    pub(super) after: u64,
    pub(super) matched: u64,
    pub(super) value: u16,
    pub(super) subscription_sha256: String,
}

impl Delivery {
    pub(crate) fn verify(samples: &[Self; 3], counts: [u64; 3]) -> AnyhowResult<()> {
        let [initial, write, restart] = samples;
        for ((row, count), expected) in samples.iter().zip(counts).zip([11, 542, 542]) {
            ensure!(
                row.app > 0
                    && row.app == initial.app
                    && !row.owner.is_nil()
                    && row.revision == initial.revision
                    && row.value == expected
                    && (1..=broker::SDK_SAMPLE).contains(&row.matched)
                    && row.matched == count
                    && row
                        .after
                        .checked_sub(row.before)
                        .is_some_and(|n| n >= broker::SDK_SAMPLE)
                    && is_sha256(&row.subscription_sha256),
                "Inconsistent SDK delivery, telemetry or producer confirmation"
            );
        }
        ensure!(
            write.owner == initial.owner
                && write.before >= initial.after
                && restart.owner != write.owner,
            "Wrong delivery queue generation or overlapping SDK samples"
        );
        Ok(())
    }
}

fn linux<'de, D: Deserializer<'de>>(value: D) -> Result<Target, D::Error> {
    let platform = String::deserialize(value)?;
    Target::LINUX
        .into_iter()
        .find(|t| t.platform().ok() == Some(&platform))
        .ok_or_else(|| DeserializeError::custom("Unregistered SDK platform"))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Journey {
    #[serde(deserialize_with = "linux")]
    platform: Target,
    image_config: String,
    host_sha256: String,
    host_run_id: String,
    init_run_id: String,
    prior_database_sha256: String,
    peer_process: ProcessFacts,
    broker_confirmations: u64,
    installation_sha256: String,
    installed: BTreeMap<Role, String>,
    driver_duplicate_refused: bool,
    driver_reference_observed: bool,
    samples: [u64; 3],
    deliveries: [Delivery; 3],
    physical_writes: u64,
    broker_acknowledged: bool,
    same_sqlite: bool,
    operation_id: Uuid,
    same_operation_on_replay: bool,
    rollback_run_id: String,
    restore_matched_installation: bool,
}

impl Journey {
    fn verify(&self, owners: &BTreeMap<Role, Build>) -> AnyhowResult<()> {
        ensure!(
            self.image_config
                .strip_prefix("sha256:")
                .is_some_and(is_sha256)
                && is_sha256(&self.host_sha256)
                && is_sha256(&self.installation_sha256)
                && is_sha256(&self.host_run_id)
                && is_sha256(&self.init_run_id)
                && is_sha256(&self.prior_database_sha256)
                && is_sha256(&self.rollback_run_id)
                && self.host_run_id != self.rollback_run_id,
            "Missing or reused host identity on {}",
            self.platform.platform()?
        );
        ensure!(
            self.samples.iter().all(|count| *count > 0)
                && self.physical_writes == 1
                && self.driver_duplicate_refused
                && self.driver_reference_observed
                && self.broker_acknowledged
                && self.same_sqlite
                && !self.operation_id.is_nil()
                && self.same_operation_on_replay
                && self.restore_matched_installation,
            "Incomplete independent business, restart or rollback evidence on {}",
            self.platform.platform()?
        );
        Delivery::verify(&self.deliveries, self.samples)?;
        let observed = self
            .deliveries
            .iter()
            .try_fold(0u64, |sum, s| sum.checked_add(s.after - s.before))
            .context("SDK confirmation count overflow")?;
        ensure!(
            self.broker_confirmations >= observed
                && self.peer_process.verdict(ExitPolicy::Reference)? == TerminalState::Failed
                && self.peer_process.termination_signal == Some(libc::SIGTERM),
            "Unconfirmed SDK queue or unexpected physical peer termination"
        );
        ensure!(
            self.installed.len() == Role::INSTALLED.len(),
            "Unexpected installed modules"
        );
        for role in Role::INSTALLED {
            let build = owners.get(&role).context("Missing compiled module")?;
            ensure!(
                self.installed.get(&role) == Some(&build.module_sha256),
                "Installed {role:?} image differs from the compiled consumer"
            );
        }
        Ok(())
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Qualification {
    builds: BTreeMap<String, BTreeMap<Role, Build>>,
    runs: [Journey; 2],
    pub(super) staged: bool,
}

fn case(value: &Value) -> AnyhowResult<Value> {
    ensure!(!value.is_null(), "Missing SDK case");
    let id = record::hash(value)?;
    Ok(json!({"exit_code":0,"result_sha256":id}))
}

impl Qualification {
    /// Keep original compiler rows for their canonical case digest. Eligibility,
    /// routing and all projected facts come from the checked role and journey.
    pub(super) fn project(
        &self,
        selection: &Selection,
        images: &BTreeMap<String, String>,
        originals: &Value,
    ) -> AnyhowResult<Value> {
        let mut rows = Vec::new();
        for run in &self.runs {
            let platform = run.platform.platform()?;
            let arch = run.platform.architecture()?;
            ensure!(
                images.get(platform) == Some(&run.image_config),
                "The exercised SDK host differs from the selected image"
            );
            for role in Role::ALL {
                let built = self.build(run.platform, role)?;
                let original = originals
                    .get(arch)
                    .and_then(|b| b.get(role.name()))
                    .context("Missing SDK compiler original")?;
                let mut row = json!({"platform":platform,"role":role,"anonymous":true,"empty_cache":built.empty_cache,
                    "outside_workspace":true,"index_digest":selection.index,"manifest_digest":selection.children[platform],
                    "consumer_inputs":built.inputs,"resolved_serde":built.serde,"consumer_lock_sha256":built.lock_sha256,
                    "module_sha256":built.module_sha256,"cases":{"build":case(original)?}});
                match role {
                    Role::Budget => {
                        let budget = built
                            .budget
                            .as_ref()
                            .context("Missing SDK budget observation")?;
                        row["budget_host_sha256"] = json!(budget.host_sha256);
                        row["cases"]["cross_image_storage"] = case(&json!(budget))?;
                    }
                    Role::Northward | Role::Southward => {
                        row["host_run_id"] = json!(run.host_run_id);
                        let cases = &mut row["cases"];
                        cases["install"] = case(
                            &json!({"module_sha256":run.installed.get(&role).context("Missing installed SDK role")?,
                            "host_sha256":run.host_sha256}),
                        )?;
                        cases["business"] = case(
                            &json!({"samples":run.samples,"deliveries":run.deliveries,"physical_writes":run.physical_writes,
                            "broker_acknowledged":run.broker_acknowledged,"broker_confirmations":run.broker_confirmations,
                            "peer_process":run.peer_process}),
                        )?;
                        cases["same_database_restart"] = case(
                            &json!({"installation_sha256":run.installation_sha256,
                            "same_sqlite":run.same_sqlite,"operation_id":run.operation_id,"same_operation_on_replay":run.same_operation_on_replay}),
                        )?;
                        cases["rollback"] = case(
                            &json!({"rollback_run_id":run.rollback_run_id,"installation_sha256":run.installation_sha256,
                            "prior_database_sha256":run.prior_database_sha256,"restore_matched_installation":run.restore_matched_installation}),
                        )?;
                    }
                }
                rows.push(row);
            }
        }
        Ok(Value::Array(rows))
    }

    pub(super) fn build(&self, target: Target, role: Role) -> AnyhowResult<&Build> {
        self.builds
            .get(target.architecture()?)
            .and_then(|b| b.get(&role))
            .with_context(|| format!("Missing {role:?} consumer on {target:?}"))
    }

    pub(super) fn verify(
        &self,
        header: &str,
        header_digest: &str,
        witness_digest: &str,
    ) -> AnyhowResult<()> {
        ensure!(
            self.builds.len() == Target::LINUX.len(),
            "Expected two Linux compiler environments"
        );
        let mut observed = BTreeSet::new();
        let mut modules = BTreeSet::new();
        let mut hosts = BTreeSet::new();
        let mut configurations = BTreeSet::new();
        let mut installations = BTreeSet::new();
        let mut operations = BTreeSet::new();
        let mut executables = BTreeSet::new();
        let mut budget_hosts = BTreeSet::new();
        for run in &self.runs {
            let arch = run.platform.architecture()?;
            ensure!(
                observed.insert(run.platform),
                "Repeated or unsupported platform {:?}",
                run.platform
            );
            ensure!(
                hosts.insert(&run.init_run_id)
                    && hosts.insert(&run.host_run_id)
                    && hosts.insert(&run.rollback_run_id)
                    && configurations.insert(&run.image_config)
                    && installations.insert(&run.installation_sha256)
                    && operations.insert(run.operation_id)
                    && executables.insert(&run.host_sha256),
                "Reused SDK execution or image across Linux platforms"
            );
            let owners = self
                .builds
                .get(arch)
                .context("Unmatched build and runtime")?;
            ensure!(
                owners.len() == Role::ALL.len(),
                "All three SDK consumers are required"
            );
            for (&role, build) in owners {
                build.verify_role(role)?;
                ensure!(
                    build.staged == self.staged
                        && is_sha256(&build.lock_sha256)
                        && is_sha256(&build.module_sha256)
                        && modules.insert(&build.module_sha256),
                    "Invalid compiler inputs or reused image on {arch}"
                );
            }
            let proof = owners
                .get(&Role::Budget)
                .and_then(|build| build.budget.as_ref())
                .context("Missing independent SDK budget host")?;
            ensure!(
                is_sha256(&proof.host_sha256)
                    && budget_hosts.insert(&proof.host_sha256)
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
            exact_limit: 2096,
            exact_observed: 2096,
            exact_charged: 2169,
            exact_released: 2169,
            short_limit: 2095,
            short_status: 3,
            short_charged: 64,
            short_released: 64,
            retained: 1,
            dropped: 1,
            limited: 3,
            retired: 4,
        };
        assert!(trace.verify(header).is_ok());
        trace.short_limit -= 1;
        assert!(trace.verify(header).is_err());
        trace.short_limit += 1;
        trace.exact_released -= 1;
        assert!(trace.verify(header).is_err());
        trace.exact_released += 1;
        trace.short_status = trace.retired;
        assert!(trace.verify(header).is_err());
        trace.short_status = trace.limited;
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

#[cfg(test)]
#[path = "../../../tests/unit/sdk_qualification.rs"]
mod qualification_cases;
