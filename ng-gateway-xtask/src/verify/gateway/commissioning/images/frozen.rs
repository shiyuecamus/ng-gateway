//! Local measurement only. Cargo includes verification sources in the SDK
//! identity, so rebuilding after a harness correction would change the subject.
//! Accept an independently pinned, successful original assembly only when its
//! product sources and the fixed on-disk product paths still match in full.
use super::{super::PAIRS, Checkout, DriverInput, Images, Inputs, PollingStation};
use crate::{
    build_artifacts::is_sha256,
    package::native::Target,
    verify::{
        checkout,
        evidence::{bounded_bytes, decode, regular_digest, valid_hash, Transcript},
        gateway::staging::mms::Observation,
        schema_probe::SchemaProbe,
        terminal::{ExitPolicy, ProcessFacts, TerminalState},
    },
};
use anyhow::{ensure, Context, Error as AnyhowError, Result as AnyhowResult};
use ng_gateway_ui_manifest::UiTreeId;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
    str::FromStr,
};

#[derive(Clone, Debug)]
pub(in crate::verify::gateway::commissioning) struct Assembly(String);

impl FromStr for Assembly {
    type Err = AnyhowError;
    fn from_str(s: &str) -> AnyhowResult<Self> {
        ensure!(
            is_sha256(s),
            "An independently pinned assembly receipt SHA-256 is required"
        );
        Ok(Self(s.to_owned()))
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Original {
    executable: bool,
    sha256: String,
}

type VerifierFiles = BTreeMap<String, Option<Original>>;

fn witness(name: &str) -> bool {
    // External-origin conformance tests are not linked into the product.
    // Their fixture profiles never authorize a protocol or SDK source delta.
    if let Some(test) = name.strip_prefix("ng-gateway-protocols/iec61850/tests/") {
        return matches!(
            test,
            "nsd_components.rs"
                | "nsd_documents.rs"
                | "nsd_inheritance.rs"
                | "nsd_logical_node.rs"
                | "nsd_service_binding.rs"
                | "unit/nsd_original.rs"
        );
    }
    let Some(path) = name.strip_prefix("ng-gateway-xtask/") else {
        return false;
    };
    let safe = path
        .split('/')
        .all(|part| !matches!(part, "" | "." | "..") && !part.contains('\\'));
    safe && (path == "verification/README.md"
        || path == "verification/performance/commissioning-events/report-dispatch.patch"
        || path == "verification/performance/commissioning-events/report-wake.patch"
        || path.ends_with(".rs")
            && (path.starts_with("src/verify/gateway/commissioning/")
                || path.starts_with("peers/src/service/commissioning/events/")
                || matches!(
                    path,
                    "peers/src/service/commissioning/stability.rs"
                        | "src/verify/execution/streams.rs"
                        | "src/verify/gateway/queues/commissioning.rs"
                )))
}

// The complete earlier tree digest, anchored outside the witness, authenticates
// each prior entry. Neither a deleted product file nor an unlisted change can
// be hidden by changing the sidecar or by rehashing its envelope.
fn compare(
    mut files: BTreeMap<String, Value>,
    prior: VerifierFiles,
    expected: &str,
) -> AnyhowResult<Vec<String>> {
    let mut changed = Vec::new();
    for (name, file) in &prior {
        ensure!(witness(name), "Unexpected changed input {name}");
        let current = files.remove(name);
        if let Some(row) = &current {
            ensure!(
                row["executable"] == false && valid_hash(&row["sha256"]),
                "Invalid verifier file {name}"
            );
        } else {
            // A new, untracked file has no Git tombstone when it becomes a
            // parent module. Require both names in the original declaration.
            let module = name.strip_suffix(".rs").context("Missing verifier input")?;
            let moved = format!("{module}/mod.rs");
            ensure!(
                file.is_some()
                    && witness(&moved)
                    && prior.get(&moved).is_some_and(Option::is_none)
                    && files.contains_key(&moved),
                "Missing verifier file {name}"
            );
        }
        let original = if let Some(item) = file {
            ensure!(
                is_sha256(&item.sha256) && !item.executable,
                "Invalid original verifier source"
            );
            let row = json!({"executable":item.executable,"sha256":item.sha256});
            files.insert(name.clone(), row.clone());
            Some(row)
        } else {
            None
        };
        if original != current {
            changed.push(name.to_owned());
        }
    }
    ensure!(
        Transcript::compact(&files)? == expected,
        "Unrelated change to frozen measurement inputs"
    );
    Ok(changed)
}

#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
enum Measurement {
    RegisteredStimuli,
}

#[derive(Deserialize)]
struct SourceReceipt {
    measurement: Measurement,
    qualification: bool,
    diagnostic: bool,
    paired_passed: bool,
    all_trials_valid: bool,
    inputs_after_peer: bool,
    inputs_after_assembly: bool,
    inputs_after_measurement: bool,
    expected_trials: usize,
    valid_trials: usize,
    below_threshold: usize,
    inputs_before_build: Inputs,
    images: Built,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Built {
    host: String,
    driver: String,
    native: BTreeMap<String, (PathBuf, String)>,
    sdk_build: String,
    ui: UiTreeId,
    iec_schema_probe: SchemaProbe,
    driver_input: DriverInput,
    mms_receipts: Option<Observation>,
    station: String,
    station_index: String,
    polling_station: Option<PollingStation>,
    cargo_lock: String,
    ui_lock: String,
    compiler: String,
    host_checkout: Checkout,
    ui_checkout: Checkout,
    command: Vec<String>,
    build_process: ProcessFacts,
    target: String,
}

impl Built {
    fn verify(&self, prior: &Inputs, required: DriverInput) -> AnyhowResult<()> {
        self.iec_schema_probe.verify(&self.host, Target::host()?)?;
        ensure!(
            self.build_process.verdict(ExitPolicy::Command)? == TerminalState::Passed
                && self.driver_input == required,
            "Wrong frozen measurement or driver source"
        );
        required.verify_command(&self.command, self.mms_receipts.is_some())?;
        if let Some(receipts) = &self.mms_receipts {
            receipts.verify(&prior.root, &prior.verifier_sha256)?;
        }
        ensure!(
            self.target == Target::host()?.triple()
                && self.host_checkout == prior.host_checkout
                && self.ui_checkout == prior.ui_checkout
                && self.ui == prior.ui
                && self.ui_lock == prior.ui_lock
                && self.cargo_lock == prior.cargo_lock
                && self.compiler == prior.compiler
                && is_sha256(&self.sdk_build),
            "Unbound original toolchain or product"
        );
        ensure!(
            self.station == prior.station_sha256
                && self.station_index == prior.station_index
                && self.polling_station == prior.polling,
            "Unbound original reference"
        );
        Ok(())
    }
}

impl Inputs {
    fn same_product(&self, other: &Self) -> AnyhowResult<()> {
        ensure!(
            self.root == other.root
                && self.host_checkout.head == other.host_checkout.head
                && self.host_checkout.index == other.host_checkout.index,
            "Different Git origin"
        );
        ensure!(
            self.compiler == other.compiler
                && self.cargo == other.cargo
                && self.cargo_lock == other.cargo_lock
                && self.registry == other.registry,
            "Product compiler, Cargo lock or original policy changed"
        );
        ensure!(
            self.store == other.store
                && self.ui == other.ui
                && self.ui_lock == other.ui_lock
                && self.ui_checkout == other.ui_checkout
                && self.ui_manifest == other.ui_manifest,
            "Changed UI"
        );
        Ok(())
    }
}

impl Assembly {
    fn folder(&self, root: &Path) -> AnyhowResult<PathBuf> {
        let folder = root.join("target/measurement/receipts").join(&self.0);
        ensure!(
            folder.canonicalize()? == folder,
            "Redirected measurement archive"
        );
        Ok(folder)
    }

    pub(in crate::verify::gateway::commissioning) fn recheck(
        &self,
        inputs: &Inputs,
        original: &Value,
    ) -> AnyhowResult<()> {
        let folder = self.folder(&inputs.root)?;
        ensure!(
            regular_digest(&folder.join("assembly.json"), 8 * 1024 * 1024)? == self.0
                && original["verifier_map_sha256"]
                    == regular_digest(&folder.join("verifier.json"), 128 * 1024)?,
            "Frozen assembly evidence changed during measurement"
        );
        Ok(())
    }

    fn receipt(&self, path: &Path, required: DriverInput) -> AnyhowResult<SourceReceipt> {
        let raw = bounded_bytes(path, 8 * 1024 * 1024)?;
        ensure!(
            hex::encode(Sha256::digest(&raw)) == self.0,
            "Changed original assembly receipt"
        );
        let value: Value = decode(raw.as_slice())?;
        ensure!(
            ["error", "retirement_error", "assembly_origin"]
                .iter()
                .all(|key| value.get(key).is_none()),
            "Failed or indirect assembly origin"
        );
        let prior: SourceReceipt = serde_json::from_value(value)?;
        ensure!(
            matches!(prior.measurement, Measurement::RegisteredStimuli)
                && !prior.qualification
                && !prior.diagnostic
                && prior.all_trials_valid
                && prior.paired_passed
                && prior.valid_trials == PAIRS * 2
                && prior.expected_trials == prior.valid_trials
                && prior.below_threshold == 0
                && prior.inputs_after_peer
                && prior.inputs_after_assembly
                && prior.inputs_after_measurement,
            "Original assembly was not independently completed"
        );
        prior.images.verify(&prior.inputs_before_build, required)?;
        Ok(prior)
    }
    pub(in crate::verify::gateway::commissioning) fn open<'a>(
        &self,
        inputs: &'a Inputs,
        report: &mut Value,
        required: DriverInput,
    ) -> AnyhowResult<Images<'a>> {
        let root = &inputs.root;
        let folder = self.folder(root)?;
        let prior = self.receipt(&folder.join("assembly.json"), required)?;
        let original = &prior.inputs_before_build;
        inputs.same_product(original)?;
        let material = &original.host_checkout.materialized;
        let witness = bounded_bytes(&folder.join("verifier.json"), 128 * 1024)?;
        let changed = compare(
            checkout::working_files(root, false)?,
            decode(witness.as_slice())?,
            material,
        )?;
        let identity = prior.images;
        let mut products = BTreeMap::new();
        let paths = Images::paths(root);
        ensure!(
            identity.native.len() == paths.len(),
            "Invalid assembly membership"
        );
        for (name, path) in paths {
            let (file, sha) = identity
                .native
                .get(name)
                .context("Missing measured component")?;
            ensure!(
                file == &path
                    && path.canonicalize()? == path
                    && regular_digest(&path, u64::MAX)? == *sha,
                "Changed frozen image: {name}"
            );
            products.insert(name, (path, sha.to_owned()));
        }
        let (host, hash) = &products["ng-gateway-bin"];
        let (driver, iec) = &products["ng_driver_iec104"];
        ensure!(
            identity.host == *hash && identity.driver == *iec,
            "Wrong assembly subjects"
        );
        report["assembly_origin"] = json!({"receipt_sha256":self.0,"verifier_changes":changed,
            "prior_inputs":original,"verifier_map_sha256":hex::encode(Sha256::digest(&witness))});
        Ok(Images {
            host: host.clone(),
            driver: driver.clone(),
            inputs,
            products,
            identity: serde_json::to_value(identity)?,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn module_relocation_requires_two_reviewed_names_and_a_live_replacement() -> AnyhowResult<()> {
        let old = "ng-gateway-xtask/src/verify/gateway/commissioning/images.rs";
        let new = "ng-gateway-xtask/src/verify/gateway/commissioning/images/mod.rs";
        let sha = "3".repeat(64);
        let origin = json!({"executable":false,"sha256":sha});
        let digest = Transcript::compact(&BTreeMap::from([(old.to_owned(), origin.clone())]))?;
        let files = BTreeMap::from([(new.to_owned(), origin)]);
        let declared = || {
            BTreeMap::from([
                (
                    old.to_owned(),
                    Some(Original {
                        executable: false,
                        sha256: sha.clone(),
                    }),
                ),
                (new.to_owned(), None),
            ])
        };
        assert_eq!(compare(files.clone(), declared(), &digest)?, [old, new]);
        let mut only_old = declared();
        only_old.remove(new);
        assert!(compare(files, only_old, &digest).is_err());
        assert!(compare(BTreeMap::new(), declared(), &digest).is_err());
        assert!(!witness("ng-gateway-protocols/iec61850/src/nsd/mod.rs"));
        assert!(!witness(
            "ng-gateway-protocols/iec61850/tests/../src/nsd/mod.rs"
        ));
        Ok(())
    }

    #[test]
    fn changed_verifier_is_distinct_from_substitution_of_product_or_origin() -> AnyhowResult<()> {
        let product = "ng-gateway-core/src/lib.rs";
        let peer = "ng-gateway-xtask/peers/src/service/commissioning/events/mod.rs";
        let old = "1".repeat(64);
        let original = BTreeMap::from(
            [product, peer].map(|k| (k.to_owned(), json!({"executable":false,"sha256":old}))),
        );
        let approval = Transcript::compact(&original)?;
        let mut reviewed = original.clone();
        reviewed.insert(
            peer.to_owned(),
            json!({"executable":false,"sha256":"2".repeat(64)}),
        );
        let source = |k: &str, v: &str| {
            BTreeMap::from([(
                k.to_owned(),
                Some(Original {
                    executable: false,
                    sha256: v.to_owned(),
                }),
            )])
        };
        assert_eq!(
            compare(reviewed.clone(), source(peer, &old), &approval)?,
            [peer]
        );
        assert!(compare(reviewed.clone(), source(peer, &"2".repeat(64)), &approval).is_err());
        assert!(compare(original.clone(), source(product, &old), &approval).is_err());
        assert!(!witness(
            "ng-gateway-xtask/src/verify/gateway/commissioning/../lib.rs"
        ));
        reviewed.remove(product);
        assert!(compare(reviewed, source(peer, &old), &approval).is_err());
        Ok(())
    }
}
