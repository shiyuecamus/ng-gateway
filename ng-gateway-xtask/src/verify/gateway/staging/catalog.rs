//! Validate historical approvals and input bytes before creating any baseline source directory.
use super::tree::{safe, Blob, Git};
use crate::verify::{
    abi::digest,
    evidence::{self, decode, decode_value, MAX_BYTES},
    gateway::reference::{
        COLLECTION_REPAIR_PATCH, COLLECTION_REPAIR_SHA, NATIVE_WAIT_PATCH, NATIVE_WAIT_SHA,
        REVISION,
    },
};
use anyhow::{ensure, Context, Result as AnyhowResult};
use serde::Deserialize;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    path::{Path, PathBuf},
};

pub(in crate::verify::gateway) const PRODUCT: &str = "f96e681e65d67238898affaa2caae858a83c048b";
pub(in crate::verify::gateway) const TOOLS: &str = "51944fdf1240f6549b9e3b91f0a505e138d261b4";
const TOOLS_POLICY: &str = "fe550b7ace506f1825a018be61c2282505b960d2";
const PRODUCT_POLICY: &str = "8c44c4fc5e5bf8e83fc0934b9b2d0c0db42a0497";
const APPROVAL: &str = "4f404a4b38db20b5efe4df5b2611c0d2f69ea726";
pub(in crate::verify::gateway) const APPROVAL_SHA: &str =
    "a01be93b8bc2a21c0b53674115f28c642d973e4ca2091afcd5739d469e302cc6";
const MANIFEST_SHA: &str = "3aff0c30bd3fea1ceeeaa26cdb1954399a79e766095d1c24c9bd4b907474614d";
const INGRESS_BEFORE: &str = "4da36763c20d13b1ff73fd6e266001b7080b1d32fbf53b4feb827ee486e64ffa";
const INGRESS_AFTER: &str = "a75a26a1408dedc74762942d65e2fc7b69bab455ede415d96c17116d59551036";
pub(in crate::verify::gateway) const OBSERVER: &str = "ng-gateway-core/src/performance_observer.rs";
const REGISTRY: &str = "ng-gateway-xtask/verification/performance/workloads.json";
const INGRESS: &[u8] = include_bytes!("../../../../verification/performance/archive/ingress.json");
const INGRESS_PATCH: &[u8] =
    include_bytes!("../../../../verification/performance/archive/ingress-observer.patch");

#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd)]
pub(super) enum Change {
    Ingress,
    Preparation,
    Dirty,
    Fanout,
    Mapping,
    Websocket,
    Snapshot,
    Native,
    CollectionRepair,
    NativeWait,
}

pub(in crate::verify::gateway) fn feature() -> AnyhowResult<String> {
    ensure!(
        hash(INGRESS) == MANIFEST_SHA,
        "Changed archive feature registration"
    );
    let Ingress {
        cargo_features: [feature],
        ..
    } = decode(INGRESS)?;
    Ok(feature)
}

pub(in crate::verify::gateway) fn hash(bytes: &[u8]) -> String {
    hex::encode(Sha256::digest(bytes))
}

pub(in crate::verify::gateway) fn identity(
    inputs: &BTreeMap<String, String>,
) -> AnyhowResult<String> {
    Ok(hash(&serde_json::to_vec(inputs)?))
}

pub(in crate::verify::gateway) fn check_manifest(
    expected: &str,
    observed: &str,
    inputs: &BTreeMap<String, String>,
) -> AnyhowResult<()> {
    ensure!(
        expected == observed && !inputs.is_empty() && identity(inputs)? == expected,
        "The retained sampling source identity changed"
    );
    Ok(())
}

#[derive(Deserialize)]
struct Ingress {
    schema_version: u32,
    verification_revision: String,
    original_tool_blob: String,
    original_tool_sha256: String,
    patch_sha256: String,
    cargo_features: [String; 1],
    before_sha256: BTreeMap<String, String>,
    after_sha256: BTreeMap<String, String>,
    #[serde(flatten)]
    origin: BTreeMap<String, String>,
}

fn historical(
    git: &Git<'_>,
    revision: &str,
    tree: &BTreeMap<String, Blob>,
    id: &str,
) -> AnyhowResult<Vec<u8>> {
    let mut files = tree.values().filter(|entry| entry.oid == id);
    let file = files
        .next()
        .context("The frozen source object is absent from its selected Git tree")?;
    ensure!(files.next().is_none(), "Ambiguous frozen path for {id}");
    git.blob(revision, &file.name)
}

fn patch_file(root: &Path, name: &str, expected: &str) -> AnyhowResult<Vec<u8>> {
    let path = root.join(name);
    ensure!(
        safe(name)
            && path.canonicalize()? == path
            && path.is_file()
            && path.metadata()?.len() < 1024 * 1024,
        "Invalid frozen patch path"
    );
    let contents = fs::read(path)?;
    ensure!(
        hash(&contents) == expected,
        "Different approved patch bytes"
    );
    Ok(contents)
}

/// Historical argv paths are identities only. They are never launched or copied to an executable.
pub(in crate::verify::gateway) struct Contract {
    pub(in crate::verify::gateway) registry: Value,
    pub(super) before: BTreeMap<String, String>,
    pub(super) after: BTreeMap<String, String>,
    pub(super) fragment: Vec<u8>,
    pub(super) feature: String,
    pub(in crate::verify::gateway) approval_sha256: String,
    folder: String,
    patches: BTreeMap<Change, Vec<u8>>,
}

impl Contract {
    pub(in crate::verify::gateway) fn read(git: &Git<'_>) -> AnyhowResult<Self> {
        let tools = git.inventory(TOOLS)?;
        let product = git.inventory(PRODUCT)?;
        let approval = historical(git, TOOLS, &tools, APPROVAL)?;
        let approval_sha256 = hash(&approval);
        ensure!(approval_sha256 == APPROVAL_SHA, "Different scope approval");
        let mut registry: Value = decode(historical(git, TOOLS, &tools, TOOLS_POLICY)?.as_slice())?;
        let prior: Value = decode(historical(git, PRODUCT, &product, PRODUCT_POLICY)?.as_slice())?;
        ensure!(
            [
                "host_profile",
                "comparison",
                "observation",
                "workloads",
                "baseline_reference"
            ]
            .iter()
            .all(|&key| registry[key] == prior[key])
                && registry["baseline_reference"]["gateway_commit"] == REVISION
                && registry["fixed_dirty_baseline_limits"]["original_baseline_commit"] == REVISION
                && registry["fixed_dirty_baseline_limits"]["frozen_candidate_commit"] == PRODUCT,
            "Wrong approved product or workload"
        );
        let settings = registry
            .as_object_mut()
            .context("Missing historical policy")?;
        settings.remove("phase");
        settings.remove("baseline_work");
        let repair = &mut registry["baseline_reference"]["zero_rules_cancellation_repair"];
        let original = repair["patch"]
            .as_str()
            .context("Missing frozen cancellation patch")?;
        let folder = original
            .rsplit_once('/')
            .context("No frozen tool directory")?
            .0
            .to_owned();
        let historical = git.blob(TOOLS, original)?;
        ensure!(
            repair["points"] == json!([100000])
                && repair["sha256"] == COLLECTION_REPAIR_SHA
                && hash(&historical) == COLLECTION_REPAIR_SHA,
            "Changed original 100k cancellation patch"
        );
        repair["patch"] = json!(COLLECTION_REPAIR_PATCH);
        let native = include_bytes!(
            "../../../../verification/performance/archive/fixed-dirty-10000-100-native-wait.patch"
        );
        ensure!(
            hash(native) == NATIVE_WAIT_SHA,
            "Wrong approved native wait patch"
        );
        let mut patches = BTreeMap::from([
            (Change::CollectionRepair, historical),
            (Change::NativeWait, native.to_vec()),
        ]);
        let sources = &mut registry["baseline_reference"]["observer_sources"];
        ensure!(
            sources["zero_rules"] == OBSERVER && sources.as_object().is_some_and(|s| s.len() == 9),
            "Unexpected observer roster"
        );
        for (name, which) in [
            ("mapped_json", Change::Mapping),
            ("snapshot", Change::Snapshot),
            ("collection_prepare", Change::Preparation),
            ("fixed_dirty", Change::Dirty),
            ("sparse_dirty", Change::Dirty),
            ("fan_out", Change::Fanout),
            ("websocket", Change::Websocket),
            ("native_abi", Change::Native),
        ] {
            let path = sources[name].as_str().context("Missing observer patch")?;
            let record = tools.get(path).context("Unregistered observer patch")?;
            ensure!(
                path.ends_with(".patch") && Path::new(path).parent() == Some(Path::new(&folder)),
                "Unapproved observer path"
            );
            let bytes = git.blob(TOOLS, path)?;
            ensure!(
                patches
                    .insert(which, bytes.clone())
                    .is_none_or(|previous| which == Change::Dirty && previous == bytes),
                "Conflicting historical observer patches"
            );
            sources[name] = json!(record.oid);
        }
        ensure!(
            hash(INGRESS) == MANIFEST_SHA,
            "Frozen ingress feature manifest changed"
        );
        let ingress: Ingress = decode(INGRESS)?;
        let expected = BTreeSet::from([
            "ng-gateway-core/src/lib.rs",
            "ng-gateway-core/Cargo.toml",
            "ng-gateway-core/src/southward/ingress/collection.rs",
            "ng-gateway-bin/src/main.rs",
            "ng-gateway-bin/Cargo.toml",
        ]);
        let before = ingress.before_sha256;
        let after = ingress.after_sha256;
        let [feature] = ingress.cargo_features;
        ensure!(
            ingress.schema_version == 1
                && ingress.verification_revision == TOOLS
                && [PRODUCT, REVISION]
                    .into_iter()
                    .all(|id| ingress.origin.values().any(|item| item == id))
                && feature
                    .strip_prefix("ng-gateway-bin/")
                    .is_some_and(|suffix| !suffix.is_empty())
                && before
                    .keys()
                    .map(String::as_str)
                    .eq(expected.iter().copied())
                && after.keys().map(String::as_str).collect::<BTreeSet<_>>()
                    == expected.into_iter().chain([OBSERVER]).collect()
                && identity(&before)? == INGRESS_BEFORE
                && identity(&after)? == INGRESS_AFTER
                && hash(INGRESS_PATCH) == ingress.patch_sha256,
            "The common ingress overlay differs from its measured preimage or postimage"
        );
        let tool = tools
            .values()
            .find(|file| file.oid == ingress.original_tool_blob)
            .context("Missing original observer identity")?;
        ensure!(
            Path::new(&tool.name).parent() == Some(Path::new(&folder))
                && hash(&git.blob(TOOLS, &tool.name)?) == ingress.original_tool_sha256,
            "The original ingress staging program changed"
        );
        patches.insert(Change::Ingress, INGRESS_PATCH.to_vec());
        let fragment = git.blob(PRODUCT, OBSERVER)?;
        let contract = Self {
            registry,
            before,
            after,
            feature,
            fragment,
            approval_sha256,
            folder,
            patches,
        };
        contract.check_fragment(&contract.fragment)?;
        Ok(contract)
    }

    pub(super) fn verify_inputs(&self, root: &Path) -> AnyhowResult<()> {
        self.check_recipe(&policy(root)?)?;
        for (name, expected) in [
            ("ingress.json", MANIFEST_SHA.to_owned()),
            ("ingress-observer.patch", hash(INGRESS_PATCH)),
        ] {
            let file = root.join(REGISTRY).with_file_name("archive").join(name);
            ensure!(
                file.canonicalize()? == file && digest(&file)? == expected,
                "Changed local ingress input"
            );
        }
        ensure!(
            patch_file(root, COLLECTION_REPAIR_PATCH, COLLECTION_REPAIR_SHA)?
                == self.patch(Change::CollectionRepair)?
                && patch_file(root, NATIVE_WAIT_PATCH, NATIVE_WAIT_SHA)?
                    == self.patch(Change::NativeWait)?,
            "Unapproved cancellation patch"
        );
        Ok(())
    }

    pub(in crate::verify::gateway) fn check_recipe(&self, current: &Value) -> AnyhowResult<()> {
        ensure!(
            self.registry["baseline_reference"] == current["baseline_reference"],
            "The historical baseline observer selection changed"
        );
        ensure!(
            self.registry == *current,
            "The frozen performance decision changed"
        );
        Ok(())
    }

    pub(super) fn check_fragment(&self, fragment: &[u8]) -> AnyhowResult<()> {
        ensure!(
            self.after.get(OBSERVER) == Some(&hash(fragment)),
            "The common ingress overlay differs from its measured preimage or postimage"
        );
        Ok(())
    }

    pub(super) fn patch(&self, change: Change) -> AnyhowResult<&[u8]> {
        self.patches
            .get(&change)
            .map(Vec::as_slice)
            .with_context(|| format!("Missing approved {change:?} observation"))
    }

    pub(super) fn tool_path(&self, name: &str) -> AnyhowResult<String> {
        ensure!(
            safe(name) && !name.contains('/'),
            "Invalid historical runner name"
        );
        Ok(format!("{}/{name}", self.folder))
    }

    pub(in crate::verify::gateway) fn recorded_runner(
        &self,
        git: &Git<'_>,
        name: &str,
        inputs: &BTreeMap<String, String>,
    ) -> AnyhowResult<PathBuf> {
        let relative = self.tool_path(name)?;
        let blob = git.blob(TOOLS, &relative)?;
        ensure!(
            inputs.get(&relative) == Some(&hash(&blob)),
            "The original {name} input changed"
        );
        Ok(git.root.join(relative))
    }
}

pub(in crate::verify::gateway) fn policy(root: &Path) -> AnyhowResult<Value> {
    let file = root.join(REGISTRY);
    ensure!(
        file.canonicalize()? == file,
        "Redirected registered workload policy"
    );
    let bytes = evidence::bounded_bytes(&file, MAX_BYTES)?;
    ensure!(
        hash(&bytes) == "e291012cd84ec3d3f56ad80d6440344023ebc74a047fb86ad418c12f10986f0f",
        "Changed registered workload policy"
    );
    decode_value(bytes.as_slice())
}
