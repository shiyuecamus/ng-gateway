//! Join independent Git, file inventory and compiler observations before accepting any job.
use super::{Job, Workload};
use crate::{
    build_artifacts::is_git_commit,
    sdk::{arguments::Verification, record},
    verify::{
        evidence::{read_json, Fingerprint},
        system::live,
    },
};
use anyhow::{ensure, Context, Error as AnyhowError, Result as AnyhowResult};
use serde_json::{json, Value};
use std::{
    io::ErrorKind as StdErrorKind,
    num::NonZeroU64,
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
};

/// Rolling reports are atomically renamed by the producer, including on failure.
/// Two successful, byte-identical generations can therefore still be told apart.
pub(super) struct Publication {
    path: PathBuf,
    previous: Option<(u64, u64)>,
}

impl Publication {
    fn select(path: PathBuf) -> AnyhowResult<Self> {
        let previous = match path.symlink_metadata() {
            Ok(entry) => {
                ensure!(
                    entry.is_file() && path.canonicalize()? == path,
                    "Redirected previous result"
                );
                Some((entry.dev(), entry.ino()))
            }
            Err(error) if error.kind() == StdErrorKind::NotFound => None,
            Err(error) => return Err(error.into()),
        };
        Ok(Self { path, previous })
    }

    fn read(self) -> AnyhowResult<Value> {
        let current = self.path.symlink_metadata()?;
        ensure!(
            current.is_file()
                && self.path.canonicalize()? == self.path
                && self.previous != Some((current.dev(), current.ino())),
            "Worker did not publish a new result at {}",
            self.path.display()
        );
        read_json(&self.path)
    }
}

pub(super) enum Artifact<'a> {
    Single(Publication),
    Components {
        collection: Publication,
        delivery: Publication,
    },
    Sdk(&'a Verification),
}

impl<'a> Artifact<'a> {
    pub(super) fn select(
        root: &Path,
        job: Job,
        request: Option<&'a Verification>,
    ) -> AnyhowResult<Self> {
        let perf = |name: &str, mode: &str| {
            root.join(format!(
                "target/{name}-performance/{mode}/current-summary.json"
            ))
        };
        let path = match job {
            Job::Browser => {
                root.join("ng-gateway-xtask/verification/results/browser/current-results.json")
            }
            Job::Engineering => root.join("target/engineering/current-results.json"),
            Job::Components => {
                return Ok(Self::Components {
                    collection: Publication::select(perf("collection", "components"))?,
                    delivery: Publication::select(perf("delivery", "components"))?,
                })
            }
            Job::Sdk => {
                let request = request.context("Missing SDK input selection")?;
                let output = Path::new(&request.output);
                ensure!(
                    !output.try_exists()? && !output.is_symlink(),
                    "An SDK result already exists"
                );
                return Ok(Self::Sdk(request));
            }
            Job::Packaging => anyhow::bail!("Packaging has no child report"),
            Job::GatewayFoundation
            | Job::GatewayCollection
            | Job::GatewayLifecycle
            | Job::GatewayDelivery
            | Job::SystemLifecycle
            | Job::SystemCollection
            | Job::SystemDelivery => match job.workload()? {
                Workload::Gateway(suite) => perf(suite.name(), "gateway"),
                Workload::System(suite) => root.join(format!(
                    "ng-gateway-xtask/verification/results/{}-system/current-results.json",
                    live::owner(suite)?.0
                )),
            },
        };
        Ok(Self::Single(Publication::select(path)?))
    }

    pub(super) fn read(self) -> AnyhowResult<Value> {
        match self {
            Self::Single(report) => report.read(),
            Self::Components {
                collection,
                delivery,
            } => {
                let mut reports = json!({});
                reports["collection"] = collection.read()?;
                reports["delivery"] = delivery.read()?;
                Ok(reports)
            }
            Self::Sdk(request) => record::artifact(request),
        }
    }
}

/// Hosted artifact names and producer seals must refer to the very same attempt.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) struct RunIdentity {
    pub(super) run: NonZeroU64,
    pub(super) attempt: NonZeroU64,
}

impl RunIdentity {
    pub(super) fn hosted(current: &Value) -> AnyhowResult<Self> {
        let number = |field: &str| -> AnyhowResult<NonZeroU64> {
            let part = current[field]
                .as_str()
                .filter(|s| !s.starts_with('0') && s.bytes().all(|b| b.is_ascii_digit()))
                .with_context(|| format!("Invalid workflow {field}"))?;
            part.parse()
                .with_context(|| format!("Invalid workflow {field}"))
        };
        Ok(Self {
            run: number("run")?,
            attempt: number("attempt")?,
        })
    }

    pub(super) fn artifact_prefix(self) -> String {
        format!("qualification-{}-{}", self.run, self.attempt)
    }
}

pub(super) const FILES: [(&str, &str); 5] = [
    ("cargo_lock", "Cargo.lock"),
    ("semantic_lock", "ng-gateway-xtask/semantic/Cargo.lock"),
    ("ui_lock", "ng-gateway-ui/pnpm-lock.yaml"),
    ("workflow", ".github/workflows/check-build.yml"),
    ("release_workflow", ".github/workflows/release-publish.yml"),
];

/// The authority is the verifier's own selection, never a field of the job being reviewed.
pub(super) struct Selected<'a> {
    pub(super) head: &'a str,
    pub(super) gitlink: &'a str,
    pub(super) checkout: &'a Value,
    pub(super) engineering: &'a Value,
    compiler: &'a str,
    verifier: Fingerprint<'a>,
    lock: Fingerprint<'a>,
    source: Fingerprint<'a>,
    methods: Fingerprint<'a>,
}

impl<'a> TryFrom<&'a Value> for Selected<'a> {
    type Error = AnyhowError;

    fn try_from(current: &'a Value) -> AnyhowResult<Self> {
        let head = current["head"]
            .as_str()
            .filter(|s| is_git_commit(s))
            .context("No selected host commit")?;
        let gitlink = current["gitlink"]
            .as_str()
            .filter(|s| is_git_commit(s))
            .context("No selected UI gitlink")?;
        let checkout = &current["checkout"];
        let engineering = &current["engineering"];
        let ui = &engineering["ui_checkout"];
        let compiler = current["rustc"]
            .as_str()
            .filter(|s| !s.trim().is_empty())
            .context("Missing selected compiler")?;
        let verifier = Fingerprint::try_from(&current["verifier_sha256"])?;
        ensure!(
            checkout["host"]["head"] == head
                && engineering["workspace_head"] == head
                && checkout["ui"]["head"] == gitlink
                && ui["head"] == gitlink
                && ui["gitlink"] == gitlink
                && ui["clean"] == true
                && Fingerprint::try_from(&checkout["host"]["source_sha256"])?
                    == Fingerprint::try_from(&engineering["materialized_sha256"])?
                && Fingerprint::try_from(&checkout["ui"]["source_sha256"])?
                    == Fingerprint::try_from(&ui["source_sha256"])?
                && engineering["toolchain"] == compiler
                && Fingerprint::try_from(&engineering["verifier_sha256"])? == verifier,
            "Engineering checkout or verifier mismatch"
        );
        Fingerprint::try_from(&engineering["source_bindings_sha256"])?;
        Ok(Self {
            head,
            gitlink,
            checkout,
            engineering,
            compiler,
            verifier,
            lock: Fingerprint::try_from(&current["cargo_lock"])?,
            source: Fingerprint::try_from(&engineering["source_sha256"])?,
            methods: Fingerprint::try_from(&engineering["verification_inputs_sha256"])?,
        })
    }
}

impl Selected<'_> {
    /// Browser, system and performance reports share the same checkout evidence.
    pub(super) fn product(&self, record: &Value) -> AnyhowResult<()> {
        ensure!(
            record["checkout"] == *self.checkout
                && record["toolchain"] == self.compiler
                && Fingerprint::try_from(&record["verifier_sha256"])? == self.verifier
                && Fingerprint::try_from(&record["cargo_lock_sha256"])? == self.lock,
            "Different checkout, compiler, verifier or Cargo lock"
        );
        Ok(())
    }

    pub(super) fn measurement(&self, record: &Value) -> AnyhowResult<()> {
        self.product(record)?;
        ensure!(
            Fingerprint::try_from(&record["source_sha256"])? == self.source
                && Fingerprint::try_from(&record["verification_inputs_sha256"])? == self.methods,
            "Different measurement sources or methods"
        );
        Ok(())
    }
}
