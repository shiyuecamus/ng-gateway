//! Portable SDK receipts. Validate original observations before projecting any successful case.
use super::{
    arguments::Verification,
    compilation::{checksum, Sources},
    consumers::{Role, EXTERNAL},
    contract::{Contract, SdkVersion, PACKAGES},
    oci::{
        descriptor::{Index, Manifest},
        Image, Layout, Release, MANIFEST,
    },
    qualification::Qualification,
    registry::Receipt,
};
use crate::{
    build_artifacts::is_sha256,
    package::native::Target,
    verify::{
        abi::digest,
        evidence::{read_json, Transcript},
        receipts,
    },
};
use anyhow::{ensure, Context, Result as AnyhowResult};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    path::Path,
};

pub(super) const REPOSITORY: &str = "shiyuecamus/ng-gateway";
pub(super) const STAGED: &str = "staged-consumption.json";
const PUBLIC: &str = "public-consumption.json";
const EVIDENCE: &str = "journey-results.json";

pub(super) fn hash(value: &Value) -> AnyhowResult<String> {
    let mut h = Transcript::default();
    serde_json::to_writer(&mut h, value)?;
    Ok(h.finish())
}

#[derive(Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Selection {
    pub(super) commit: String,
    pub(super) ui_commit: String,
    pub(super) index: String,
    pub(super) children: BTreeMap<String, String>,
    pub(super) crates: BTreeMap<String, String>,
}

impl Verification {
    pub(super) fn selection(&self) -> Selection {
        Selection {
            commit: self.commit.clone(),
            ui_commit: self.ui_commit.clone(),
            index: self.index.clone(),
            children: BTreeMap::from([
                ("linux/amd64".to_owned(), self.amd64.clone()),
                ("linux/arm64".to_owned(), self.arm64.clone()),
            ]),
            crates: self.checksums(),
        }
    }
}

impl Selection {
    pub(super) fn validate(&self) -> AnyhowResult<()> {
        let digests = self
            .children
            .values()
            .chain([&self.index])
            .collect::<BTreeSet<_>>();
        ensure!(
            self.children.len() == Target::LINUX.len()
                && digests.len() == 3
                && digests
                    .into_iter()
                    .all(|s| s.strip_prefix("sha256:").is_some_and(is_sha256))
                && self.crates.len() == PACKAGES.len()
                && PACKAGES
                    .iter()
                    .all(|&name| self.crates.get(name).is_some_and(|s| is_sha256(s)))
                && [&self.commit, &self.ui_commit].iter().all(|s| s.len() == 40
                    && s.bytes()
                        .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())),
            "Invalid SDK package or release selection"
        );
        for target in Target::LINUX {
            ensure!(
                self.children.contains_key(target.platform()?),
                "Missing OCI target"
            );
        }
        Ok(())
    }
    fn crate_rows(&self, version: &str) -> AnyhowResult<Vec<Value>> {
        self.validate()?;
        Ok(PACKAGES
            .iter()
            .map(|&name| json!({"name":name,"version":version,"sha256":self.crates[name]}))
            .collect())
    }
    pub(super) fn release<'a>(&'a self, version: &'a SdkVersion) -> Release<'a> {
        Release {
            version,
            commit: &self.commit,
            ui: &self.ui_commit,
        }
    }
    pub(super) fn open(
        &self,
        archive: &Path,
        version: &SdkVersion,
    ) -> AnyhowResult<(Layout, BTreeMap<Target, Image>, Documents)> {
        self.validate()?;
        let mut input = Layout::open(archive)?;
        let images = input.images(&self.index, &Target::LINUX)?;
        let mut documents = Documents {
            index: input.document(&self.index)?,
            manifests: BTreeMap::new(),
            configs: BTreeMap::new(),
        };
        for target in Target::LINUX {
            let arch = target.architecture()?;
            let image = images.get(&target).context("Missing SDK configuration")?;
            ensure!(
                image.manifest == self.children[target.platform()?],
                "Wrong platform manifest"
            );
            self.release(version).labels(target, &image.configuration)?;
            documents
                .manifests
                .insert(arch.to_owned(), input.document(&image.manifest)?);
            documents
                .configs
                .insert(arch.to_owned(), input.document(&image.config)?);
        }
        documents.review(self, version)?;
        Ok((input, images, documents))
    }
}

/// Preserve the content-addressed originals, including their whitespace. No layer bytes enter a receipt.
#[derive(Serialize, Deserialize, Eq, PartialEq)]
#[serde(deny_unknown_fields)]
pub(super) struct Documents {
    pub(super) index: String,
    pub(super) manifests: BTreeMap<String, String>,
    pub(super) configs: BTreeMap<String, String>,
}

impl Documents {
    pub(super) fn review(
        &self,
        expected: &Selection,
        version: &SdkVersion,
    ) -> AnyhowResult<BTreeMap<String, String>> {
        expected.validate()?;
        let list = Index::read(&self.index, &expected.index)?;
        ensure!(
            self.manifests.len() == Target::LINUX.len()
                && self.configs.len() == Target::LINUX.len(),
            "No matching SDK dual image index"
        );
        let mut images = BTreeMap::new();
        for (target, row) in list.select(&Target::LINUX)? {
            let arch = target.architecture()?;
            let platform = target.platform()?;
            let raw = self
                .manifests
                .get(arch)
                .context("No SDK platform document")?;
            row.check(MANIFEST, raw.len() as u64)?;
            ensure!(
                expected.children.get(platform) == Some(&row.digest),
                "Different SDK manifest"
            );
            let manifest = Manifest::read(raw, &row.digest)?;
            let config = manifest.runtime(
                self.configs
                    .get(arch)
                    .context("Missing SDK configuration document")?,
                target,
            )?;
            expected.release(version).labels(target, &config)?;
            images.insert(platform.to_owned(), manifest.config.digest);
        }
        Ok(images)
    }
}
#[derive(Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
struct Tree {
    head: String,
    source_sha256: String,
}

#[derive(Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
struct Checkout {
    host: Tree,
    ui: Tree,
}

/// The portable evidence contains one observed build and one real runtime per selected role.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Capture {
    selection: Selection,
    version: SdkVersion,
    abi: u16,
    checkout: Checkout,
    modbus_peer_sha256: String,
    verification_peer_sha256: String,
    #[serde(deserialize_with = "Option::deserialize")]
    local_archive_sha256: Option<String>,
    documents: Documents,
    compiler_index: String,
    compiler_manifests: BTreeMap<String, String>,
    registries: BTreeMap<String, Receipt>,
    qualification: Qualification,
}

impl Capture {
    fn summary(
        &self,
        root: &Path,
        expected: &Selection,
        checkout: &Value,
        staged: bool,
        original: &Value,
    ) -> AnyhowResult<Value> {
        let contract = Contract::read(root)?;
        ensure!(
            self.selection == *expected
                && self.checkout == Checkout::deserialize(checkout)?
                && self.version == contract.version
                && self.abi == contract.major
                && self.checkout.host.head == expected.commit
                && self.checkout.ui.head == expected.ui_commit
                && is_sha256(&self.checkout.host.source_sha256)
                && is_sha256(&self.checkout.ui.source_sha256)
                && is_sha256(&self.modbus_peer_sha256)
                && is_sha256(&self.verification_peer_sha256)
                && self.local_archive_sha256.is_some() == staged
                && self.local_archive_sha256.as_deref().is_none_or(is_sha256)
                && self.qualification.staged == staged,
            "Unmatched SDK qualification source, scope, archive or executable"
        );
        let images = self.documents.review(expected, &contract.version)?;
        ensure!(
            self.registries.len() == if staged { 2 } else { 0 },
            "Missing or unexpected local SDK registry"
        );
        let mut indexes = BTreeMap::new();
        for target in Target::LINUX {
            let arch = target.architecture()?;
            let index = if staged {
                self.registries
                    .get(arch)
                    .context("Missing SDK registry receipt")?
                    .verify(
                        contract.version.as_str(),
                        &expected.crates,
                        &self.verification_peer_sha256,
                        &Role::ALL,
                    )?
            } else {
                EXTERNAL.to_owned()
            };
            indexes.insert(arch.to_owned(), index);
        }
        Sources {
            root,
            version: self.version.as_str(),
            checksums: &expected.crates,
            compiler_index: &self.compiler_index,
            compiler_manifests: &self.compiler_manifests,
        }
        .verify(&self.qualification, &indexes)?;
        let header = fs::read_to_string(root.join("ng-gateway-sdk").join(&contract.header))?;
        let witness = digest(&root.join("ng-gateway-xtask/tests/fixtures/peers/budget_host.c"))?;
        self.qualification
            .verify(&header, &checksum(&header), &witness)?;
        // The full Cargo event is an extensible external object. Hash the original
        // record only after all six typed executions and journeys are valid.
        let consumers =
            self.qualification
                .project(expected, &images, &original["qualification"]["builds"])?;
        Ok(
            json!({"sdk":contract.version,"abi":contract.major,"commit":expected.commit,"ui_commit":expected.ui_commit,
            "scope":if staged{Scope::LocalStaging}else{Scope::PublicConsumption},"source_sha256":hash(checkout)?,
            "local_archive_sha256":self.local_archive_sha256,"modbus_peer_sha256":self.modbus_peer_sha256,
            "crates":expected.crate_rows(contract.version.as_str())?,
            "image":{"repository":REPOSITORY,"index_digest":expected.index,"manifests":expected.children,"configs":images},
            "consumers":consumers,"journey_evidence":{"file":EVIDENCE,"sha256":hash(original)?}}),
        )
    }
}

fn read(directory: &Path) -> AnyhowResult<Value> {
    let file = directory.join(EVIDENCE);
    ensure!(
        file.canonicalize()? == file && file.metadata()?.len() <= receipts::SUMMARY_LIMIT,
        "Redirected SDK proof"
    );
    let data = read_json(&file)?;
    ensure!(hash(&data)? == digest(&file)?, "Changed SDK evidence bytes");
    Ok(data)
}

pub(super) fn finish(
    root: &Path,
    output: &Path,
    selection: &Selection,
    checkout: &Value,
    staged: bool,
    raw: &Value,
) -> AnyhowResult<()> {
    let expected = Capture::deserialize(raw)?.summary(root, selection, checkout, staged, raw)?;
    receipts::terminal(&output.join(EVIDENCE), raw)?;
    let recorded = read(output)?;
    let after =
        Capture::deserialize(&recorded)?.summary(root, selection, checkout, staged, &recorded)?;
    ensure!(after == expected, "SDK record changed during capture");
    let file = output.join(if staged { STAGED } else { PUBLIC });
    receipts::terminal(&file, &expected)?;
    ensure!(
        read_json::<Value>(&file)? == expected,
        "Changed SDK terminal"
    );
    Ok(())
}

/// Portable signoff checks the original evidence, with expected inputs supplied outside the report.
pub(crate) fn review(
    root: &Path,
    checkout: &Value,
    arguments: &Verification,
    row: &Value,
) -> AnyhowResult<()> {
    let raw = &row["evidence"];
    let expected =
        Capture::deserialize(raw)?.summary(root, &arguments.selection(), checkout, true, raw)?;
    ensure!(
        row.as_object()
            .is_some_and(|selection| selection.len() == 2)
            && row["receipt"] == expected,
        "SDK outcome differs from the six observed consumers"
    );
    Ok(())
}

/// The producer must also compare the raw local files before their temporary checkout retires.
pub(crate) fn artifact(request: &Verification) -> AnyhowResult<Value> {
    let output = Path::new(&request.output).canonicalize()?;
    let receipt: Value = read_json(&output.join(STAGED))?;
    let evidence = read(&output)?;
    let sealed = Capture::deserialize(&evidence)?;
    let archive = Path::new(
        request
            .local_archive
            .as_ref()
            .context("Local SDK archive required")?,
    )
    .canonicalize()?;
    let packages = Path::new(&request.packages).canonicalize()?;
    let selected = request.selection();
    let (_, _, documents) = selected.open(&archive, &sealed.version)?;
    ensure!(
        documents == sealed.documents
            && sealed.local_archive_sha256.as_ref() == Some(&digest(&archive)?)
            && sealed.modbus_peer_sha256
                == digest(&Path::new(&request.modbus_peer).canonicalize()?)?,
        "Replaced SDK host, archive or reference peer"
    );
    for (name, sha) in &selected.crates {
        let crate_file = packages.join(format!("{name}-{}.crate", sealed.version));
        ensure!(
            crate_file.canonicalize()? == crate_file && digest(&crate_file)? == *sha,
            "Replaced SDK archive"
        );
    }
    Ok(json!({"receipt":receipt,"evidence":evidence}))
}

#[derive(Clone, Copy, Eq, PartialEq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum Scope {
    LocalStaging,
    PublicConsumption,
}

/// These fields are required before Cargo or the publisher acquires network capabilities.
/// Reinspection after packaging compares the complete receipt, including every consumer.
#[derive(Deserialize, Eq, PartialEq)]
pub(super) struct Staging {
    pub(super) scope: Scope,
    pub(super) sdk: SdkVersion,
    pub(super) abi: u16,
    pub(super) commit: String,
    pub(super) ui_commit: String,
}

#[derive(Deserialize)]
struct ImageClaim {
    index_digest: String,
    manifests: BTreeMap<String, String>,
}

/// Originals held by the publisher. A view-only command uses exactly the same input checks.
pub(super) struct Reviewed {
    pub(super) selected: Selection,
    pub(super) staged_sha256: String,
    pub(super) archive_sha256: String,
    pub(super) evidence_sha256: String,
}

impl Reviewed {
    pub(super) fn open(
        root: &Path,
        path: &Path,
        staging: &Staging,
        receipt: &Value,
        packages: &BTreeMap<String, String>,
        archive: &Path,
    ) -> AnyhowResult<Self> {
        let directory = path.parent().context("Missing SDK receipt directory")?;
        let raw = read(directory)?;
        let claimed = Capture::deserialize(&raw)?;
        let contract = Contract::read(root)?;
        let image = ImageClaim::deserialize(&receipt["image"])?;
        let selected = Selection {
            commit: staging.commit.clone(),
            ui_commit: staging.ui_commit.clone(),
            index: image.index_digest,
            children: image.manifests,
            crates: packages.clone(),
        };
        let evidence_sha256 = hash(&raw)?;
        let staged_sha256 = hash(receipt)?;
        let archive_sha256 = digest(archive)?;
        let (_, _, documents) = selected.open(archive, &contract.version)?;
        ensure!(
            documents == claimed.documents
                && claimed.local_archive_sha256.as_ref() == Some(&archive_sha256),
            "The OCI archive differs from staging"
        );
        let expected = claimed.summary(
            root,
            &selected,
            &crate::verify::checkout::current(root)?,
            true,
            &raw,
        )?;
        ensure!(
            expected == *receipt
                && digest(path)? == staged_sha256
                && digest(&directory.join(EVIDENCE))? == evidence_sha256,
            "The six original consumer results or package inputs differ from staging"
        );
        Ok(Self {
            selected,
            staged_sha256,
            archive_sha256,
            evidence_sha256,
        })
    }

    pub(super) fn unchanged(&self, path: &Path, archive: &Path) -> AnyhowResult<()> {
        let directory = path.parent().context("No SDK receipt directory")?;
        ensure!(
            digest(path)? == self.staged_sha256
                && digest(&directory.join(EVIDENCE))? == self.evidence_sha256
                && digest(archive)? == self.archive_sha256,
            "Changed qualification data during SDK publication"
        );
        Ok(())
    }
}
