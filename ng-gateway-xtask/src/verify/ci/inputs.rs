//! Join independent Git, file inventory and compiler observations before accepting any job.
use crate::{build_artifacts::is_git_commit, verify::evidence::Fingerprint};
use anyhow::{ensure, Context, Error as AnyhowError, Result as AnyhowResult};
use serde_json::Value;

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
