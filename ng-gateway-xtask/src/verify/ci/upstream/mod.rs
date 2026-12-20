//! Authenticate each original file from its producer's workflow output before reading it.
use super::{Job, RunIdentity};
use crate::{build_artifacts::is_sha256, package::native::Target, verify::evidence::Fingerprint};
use anyhow::{ensure, Context, Result as AnyhowResult};
use clap::ValueEnum;
use serde::Deserialize;
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};

const GROUPS: [&str; 11] = [
    "quick",
    "compiler-contexts",
    "wire-contract-fixture",
    "engineering",
    "system-qualification",
    "components",
    "gateway",
    "sdk-qualification",
    "package-matrix",
    "packaging-qualification",
    "isolation",
];

impl Job {
    fn producer(self) -> &'static str {
        match self {
            Self::Engineering => "engineering",
            Self::Browser
            | Self::SystemLifecycle
            | Self::SystemCollection
            | Self::SystemDelivery => "system-qualification",
            Self::Components => "components",
            Self::GatewayCollection
            | Self::GatewayFoundation
            | Self::GatewayLifecycle
            | Self::GatewayDelivery => "gateway",
            Self::Sdk => "sdk-qualification",
            Self::Packaging => "packaging-qualification",
        }
    }
}

type Exports<'a> = BTreeMap<&'a str, &'a str>;

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq)]
#[serde(variant_identifier, rename_all = "lowercase")]
enum Conclusion {
    Success,
    Cancelled,
    Skipped,
    Failure,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Group<'a> {
    result: Conclusion,
    #[serde(borrow)]
    outputs: Exports<'a>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum Producer {
    Job(Job),
    Package(Target),
    Isolation,
}

impl Producer {
    fn key(self) -> AnyhowResult<String> {
        match self {
            Self::Job(job) => Ok(job
                .to_possible_value()
                .context("Missing registered job")?
                .get_name()
                .to_owned()),
            Self::Package(target) => Ok(target.triple().to_owned()),
            Self::Isolation => Ok("isolation".into()),
        }
    }
}

/// A digest here has an identified producer, run and attempt. It cannot be
/// substituted with a report's own checksum.
#[derive(Debug)]
pub(super) struct Original {
    producer: Producer,
    run: RunIdentity,
    digest: String,
}

impl Original {
    pub(super) fn read(
        outputs: &Exports<'_>,
        run: RunIdentity,
        producer: Producer,
    ) -> AnyhowResult<Self> {
        let key = producer.key()?;
        let prefix = format!("{}/{}/{key}/", run.run, run.attempt);
        let digest = outputs
            .get(format!("{key}-terminal").as_str())
            .and_then(|value| value.strip_prefix(&prefix))
            .filter(|id| is_sha256(id))
            .with_context(|| format!("Missing or misbound independent {key} output"))?;
        Ok(Self {
            producer,
            run,
            digest: digest.to_owned(),
        })
    }

    pub(super) fn for_role(&self, run: RunIdentity, producer: Producer) -> AnyhowResult<&str> {
        ensure!(
            self.run == run && self.producer == producer,
            "Swapped upstream identity for {producer:?}"
        );
        Ok(&self.digest)
    }
}

pub(super) fn platforms(
    outputs: &Value,
    current: &Value,
) -> AnyhowResult<BTreeMap<Target, Original>> {
    let run = RunIdentity::hosted(current)?;
    let exported = Exports::deserialize(outputs)?;
    platform_inputs(&exported, run)
}

fn platform_inputs(
    outputs: &Exports<'_>,
    run: RunIdentity,
) -> AnyhowResult<BTreeMap<Target, Original>> {
    ensure!(
        outputs.len() == Target::ALL.len(),
        "Missing or repeated package output"
    );
    let mut products = BTreeMap::new();
    let mut seen = BTreeSet::new();
    for target in Target::ALL {
        let original = Original::read(outputs, run, Producer::Package(target))?;
        ensure!(seen.insert(original.digest.clone()), "Reused package seal");
        products.insert(target, original);
    }
    Ok(products)
}

pub(super) fn check_platforms(
    seals: &BTreeMap<Target, Original>,
    report: &Value,
) -> AnyhowResult<()> {
    let targets = report["targets"]
        .as_object()
        .context("Missing packaging matrix")?;
    ensure!(
        targets.len() == Target::ALL.len(),
        "Wrong package receipt set"
    );
    for target in Target::ALL {
        let key = target.triple();
        let original = seals.get(&target).context("No target output")?;
        let raw = targets.get(key).context("Missing platform receipt")?;
        ensure!(
            original.producer == Producer::Package(target)
                && <&str>::from(Fingerprint::try_from(&raw["input_sha256"])?) == original.digest,
            "Downloaded {key} result differs from its own matrix output"
        );
    }
    Ok(())
}

pub(super) struct Outputs {
    pub(super) jobs: BTreeMap<Job, Original>,
    pub(super) packages: BTreeMap<Target, Original>,
    pub(super) isolation: Original,
    pub(super) ui: String,
}

impl Outputs {
    pub(super) fn review(needs: &Value, current: &Value) -> AnyhowResult<Self> {
        let run = RunIdentity::hosted(current)?;
        let groups = BTreeMap::<&str, Group<'_>>::deserialize(needs)
            .context("Missing or malformed qualification prerequisites")?;
        ensure!(
            groups.len() == GROUPS.len()
                && GROUPS.iter().all(|&key| groups
                    .get(key)
                    .is_some_and(|group| group.result == Conclusion::Success)),
            "A required upstream group is missing, renamed, unsuccessful or skipped"
        );
        let exports = |owner: &str| {
            groups
                .get(owner)
                .map(|g| &g.outputs)
                .with_context(|| format!("No registered upstream {owner}"))
        };
        let engineering = exports("engineering")?;
        let digest = |name: &str| {
            engineering
                .get(name)
                .copied()
                .filter(|s| is_sha256(s))
                .with_context(|| format!("Missing engineering {name} digest"))
        };
        ensure!(
            digest("verifier")?
                == <&str>::from(Fingerprint::try_from(&current["verifier_sha256"])?)
                && digest("verifier-manifest")?
                    == <&str>::from(Fingerprint::try_from(&current["verifier_manifest_sha256"])?),
            "Changed qualification verifier or origin"
        );
        digest("ui-archive")?;
        let ui = digest("ui-tree")?.to_owned();
        let packages = platform_inputs(exports("package-matrix")?, run)?;
        let isolation = Original::read(exports("isolation")?, run, Producer::Isolation)?;
        let mut seen = packages
            .values()
            .map(|s| s.digest.clone())
            .collect::<BTreeSet<_>>();
        ensure!(
            seen.insert(isolation.digest.clone()),
            "Reused isolation output"
        );
        let mut jobs = BTreeMap::new();
        let mut expected = BTreeMap::<&str, BTreeSet<String>>::new();
        for group in GROUPS {
            expected.insert(group, BTreeSet::new());
        }
        let mut expect = |owner: &str, key: String| -> AnyhowResult<()> {
            ensure!(
                expected
                    .get_mut(owner)
                    .context("Unregistered producer")?
                    .insert(key),
                "Repeated output in {owner}"
            );
            Ok(())
        };
        for target in Target::ALL {
            expect("package-matrix", format!("{}-terminal", target.triple()))?;
        }
        expect("isolation", "isolation-terminal".into())?;
        for key in ["verifier", "verifier-manifest", "ui-archive", "ui-tree"] {
            expect("engineering", key.to_owned())?;
        }
        for &job in Job::value_variants() {
            let name = job.to_possible_value().context("Missing registered job")?;
            let key = name.get_name();
            let original = Original::read(exports(job.producer())?, run, Producer::Job(job))?;
            ensure!(
                seen.insert(original.digest.clone()) && jobs.insert(job, original).is_none(),
                "Repeated producer terminal"
            );
            expect(job.producer(), format!("{key}-terminal"))?;
        }
        for (producer, keys) in expected {
            ensure!(
                exports(producer)?
                    .keys()
                    .copied()
                    .eq(keys.iter().map(String::as_str)),
                "Foreign or missing outputs in {producer}"
            );
        }
        Ok(Self {
            jobs,
            packages,
            isolation,
            ui,
        })
    }
}

#[cfg(test)]
#[path = "../../../../tests/unit/workflow_sources.rs"]
mod tests;
