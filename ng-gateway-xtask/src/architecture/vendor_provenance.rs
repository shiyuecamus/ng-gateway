//! Verify the vendored Rust inventory against its resolved Cargo packages.

use crate::verify::checkout;
use anyhow::{ensure, Context, Error as AnyhowError, Result as AnyhowResult};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    io::{Result as StdResult, Write},
    path::{Component, Path, PathBuf},
};

const REGISTRY: &str = "ng-gateway-xtask/verification/architecture/vendor-provenance.json";
const REFERENCE: &str = "4a60f5659dea89761e947d323e8a271a7924fef1";

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Registry {
    schema_version: u8,
    suite: String,
    baseline_commit: String,
    packages: Vec<Package>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Package {
    root: PathBuf,
    package: String,
    version: String,
    archive_sha256: String,
    source_sha256: String,
    manifest_sha256: String,
    upstream_rust: usize,
    modified: Vec<PathBuf>,
    added: Vec<PathBuf>,
    current_changes: Vec<Change>,
    reviewed_update: Option<ReviewedUpdate>,
}

/// Exact SHA-1 object name in the frozen Git tree, distinct from the
/// normalized SHA-256 source identity used by the vendor inventory.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(try_from = "String")]
struct BlobId(String);

impl TryFrom<String> for BlobId {
    type Error = AnyhowError;
    fn try_from(text: String) -> AnyhowResult<Self> {
        ensure!(
            hash_text(&text, 40),
            "Expected a complete Git blob object name"
        );
        Ok(Self(text))
    }
}

struct Originals<'a> {
    root: &'a Path,
    entries: BTreeMap<PathBuf, BlobId>,
}

impl<'a> Originals<'a> {
    fn load(root: &'a Path, package: &Path) -> AnyhowResult<Self> {
        let directory = Path::new("third-party").join(package);
        let name = directory.to_str().context("Non-UTF8 vendor root")?;
        let listing = checkout::git(
            root,
            &[
                "--literal-pathspecs",
                "ls-tree",
                "-rz",
                "--full-tree",
                REFERENCE,
                "--",
                name,
            ],
        )?;
        ensure!(
            listing.ends_with('\0'),
            "Missing Git tree {REFERENCE}:{name}"
        );
        let mut entries = BTreeMap::new();
        for line in listing.split_terminator('\0') {
            let (fields, full) = line.split_once('\t').context("Malformed Git tree record")?;
            let path = Path::new(full).strip_prefix(&directory)?;
            if path != Path::new("Cargo.toml") && !path.extension().is_some_and(|ext| ext == "rs") {
                continue;
            }
            let id = fields
                .strip_prefix("100644 blob ")
                .or_else(|| fields.strip_prefix("100755 blob "))
                .context("Frozen vendor input is not a regular blob")?;
            ensure!(
                entries
                    .insert(path.to_owned(), BlobId::try_from(id.to_owned())?)
                    .is_none(),
                "Ambiguous original vendor path"
            );
        }
        Ok(Self { root, entries })
    }

    fn verify(&self, path: &Path, id: &BlobId, normalized: Option<&str>) -> AnyhowResult<()> {
        ensure!(
            self.entries.get(path) == Some(id),
            "Frozen Git blob mismatch for {}",
            path.display()
        );
        if let Some(expected) = normalized {
            let contents = checkout::git(self.root, &["cat-file", "blob", &id.0])?;
            let bytes = contents.replace("\r\n", "\n");
            ensure!(
                hex::encode(Sha256::digest(bytes.as_bytes())) == expected,
                "Frozen content mismatch for {}",
                path.display()
            );
        }
        Ok(())
    }
}

/// Current work is checked both against its reviewed leaves and the immutable pre-change tree.
#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct ReviewedUpdate {
    manifest_blob: BlobId,
    manifest_sha256: String,
    source_sha256: String,
    replacements: BTreeMap<PathBuf, Replacement>,
    additions: BTreeMap<PathBuf, String>,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Replacement {
    baseline_blob: BlobId,
    previous_sha256: String,
    sha256: String,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Change {
    path: PathBuf,
    baseline_blob: BlobId,
    sha256: String,
    kind: ChangeKind,
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
enum ChangeKind {
    LineEndings,
    LocalDelta,
}

#[derive(Serialize)]
pub(super) struct Report {
    baseline_commit: String,
    packages: Vec<VerifiedPackage>,
    pending: BTreeMap<PathBuf, String>,
    pub(super) unverified_sources: usize,
}

#[derive(Serialize)]
struct VerifiedPackage {
    root: PathBuf,
    package: String,
    version: String,
    archive_sha256: String,
    rust_source_sha256: String,
    upstream_rust_files: usize,
    modified_rust_files: usize,
    added_rust_files: usize,
    current_changes: Vec<Change>,
    #[serde(skip_serializing_if = "Option::is_none")]
    reviewed_update: Option<ReviewedUpdate>,
}

/// Reconcile all vendored Rust paths with the exact archives and Git baseline in the registry.
pub(super) fn inspect(
    root: &Path,
    paths: &BTreeSet<PathBuf>,
    resolved: &BTreeMap<PathBuf, (String, String)>,
) -> AnyhowResult<Report> {
    let raw = fs::read(root.join(REGISTRY)).context("Read the foundation vendor provenance")?;
    let Registry {
        schema_version,
        suite,
        baseline_commit,
        packages,
    } = serde_json::from_slice(&raw)?;
    ensure!(
        schema_version == 1
            && suite == "foundation"
            && baseline_commit == REFERENCE
            && hash_text(&baseline_commit, 40)
            && !packages.is_empty(),
        "Vendor provenance differs from the foundation Git baseline"
    );
    let mut authored = BTreeMap::<PathBuf, BTreeSet<PathBuf>>::new();
    for original in paths {
        let Ok(relative) = original.strip_prefix("third-party") else {
            continue;
        };
        let Some(Component::Normal(package)) = relative.components().next() else {
            anyhow::bail!("Invalid vendor Rust path: {}", original.display());
        };
        let package = Path::new(package);
        let member = relative.strip_prefix(package)?;
        ensure!(
            !member.as_os_str().is_empty(),
            "Vendor Rust file has no Cargo package"
        );
        authored
            .entry(package.into())
            .or_default()
            .insert(member.into());
    }
    let mut report = Report {
        baseline_commit,
        packages: Vec::new(),
        pending: BTreeMap::new(),
        unverified_sources: 0,
    };
    let mut described = BTreeSet::new();
    for package in packages {
        ensure!(
            package.root.components().count() == 1
                && matches!(package.root.components().next(), Some(Component::Normal(_)))
                && described.insert(package.root.clone()),
            "Invalid or repeated vendor package root: {}",
            package.root.display()
        );
        let files = authored.remove(&package.root).unwrap_or_default();
        let verification = package.verify(root, &files, resolved.get(&package.root));
        if let Err(error) = verification {
            report.unverified_sources += files.len().max(1);
            report.pending.insert(package.root, format!("{error:#}"));
        } else {
            report.packages.push(VerifiedPackage {
                root: package.root,
                package: package.package,
                version: package.version,
                archive_sha256: package.archive_sha256,
                rust_source_sha256: package
                    .reviewed_update
                    .as_ref()
                    .map(|u| u.source_sha256.clone())
                    .unwrap_or(package.source_sha256),
                upstream_rust_files: package.upstream_rust,
                modified_rust_files: package.modified.len(),
                added_rust_files: package.added.len()
                    + package
                        .reviewed_update
                        .as_ref()
                        .map_or(0, |u| u.additions.len()),
                current_changes: package.current_changes,
                reviewed_update: package.reviewed_update,
            });
        }
    }
    for (package, files) in authored {
        report.unverified_sources += files.len();
        report.pending.insert(
            package,
            "Vendored Rust paths have no archive provenance".into(),
        );
    }
    for package in resolved
        .keys()
        .filter(|package| !described.contains(*package))
    {
        if !report.pending.contains_key(package) {
            report.unverified_sources += 1;
            report.pending.insert(
                package.clone(),
                "A resolved vendor package has no archive provenance".into(),
            );
        }
    }
    Ok(report)
}

impl Report {
    pub(super) fn write_text(&self, mut output: impl Write) -> StdResult<()> {
        writeln!(
            output,
            "Vendor provenance {}: {} packages verified, {} Rust sources pending",
            self.baseline_commit,
            self.packages.len(),
            self.unverified_sources
        )?;
        for (path, reason) in &self.pending {
            writeln!(output, "third-party/{}: {reason}", path.display())?;
        }
        Ok(())
    }
}

impl Package {
    fn verify(
        &self,
        root: &Path,
        files: &BTreeSet<PathBuf>,
        resolved: Option<&(String, String)>,
    ) -> AnyhowResult<()> {
        ensure!(
            resolved
                .is_some_and(|(name, version)| name == &self.package && version == &self.version),
            "Archive coordinate {} {} differs from the resolved Cargo package",
            self.package,
            self.version,
        );
        ensure!(
            hash_text(&self.archive_sha256, 64),
            "Missing official archive checksum"
        );
        let directory = root.join("third-party").join(&self.root);
        let mut patches: BTreeSet<_> = self.modified.iter().chain(&self.added).collect();
        ensure!(
            patches.len() == self.modified.len() + self.added.len(),
            "Repeated original vendor file"
        );
        let originals = (self.reviewed_update.is_some() || !self.current_changes.is_empty())
            .then(|| Originals::load(root, &self.root))
            .transpose()?;
        let (source, manifest) = match &self.reviewed_update {
            Some(update) => {
                update.check(
                    &directory,
                    files,
                    originals.as_ref().context("Missing vendor tree")?,
                    &self.source_sha256,
                    &self.manifest_sha256,
                )?;
                for name in update.additions.keys() {
                    ensure!(
                        patches.insert(name),
                        "A new vendor source is already in the baseline"
                    );
                }
                (&update.source_sha256, &update.manifest_sha256)
            }
            None => (&self.source_sha256, &self.manifest_sha256),
        };
        ensure!(
            patches.iter().all(|path| files.contains(*path))
                && self.upstream_rust + patches.len() == files.len()
                && !files.is_empty(),
            "Upstream, modified and added Rust paths do not reconcile"
        );
        ensure!(
            hex::encode(digest(&directory.join("Cargo.toml"))?) == *manifest,
            "Vendor Cargo.toml changed"
        );
        let actual = tree_identity(&directory, files)?;
        ensure!(actual == *source, "Vendor Rust source changed: {actual}");
        let mut changes = BTreeSet::new();
        for change in &self.current_changes {
            ensure!(
                files.contains(&change.path)
                    && changes.insert(&change.path)
                    && hash_text(&change.sha256, 64),
                "Invalid baseline delta for {}",
                change.path.display()
            );
            originals.as_ref().context("Missing frozen delta")?.verify(
                &change.path,
                &change.baseline_blob,
                None,
            )?;
            if matches!(change.kind, ChangeKind::LocalDelta) {
                ensure!(
                    hex::encode(digest(&directory.join(&change.path))?) == change.sha256,
                    "The reviewed delta changed: {}",
                    change.path.display()
                );
            }
        }
        Ok(())
    }
}

impl ReviewedUpdate {
    fn check(
        &self,
        directory: &Path,
        files: &BTreeSet<PathBuf>,
        originals: &Originals<'_>,
        baseline: &str,
        manifest: &str,
    ) -> AnyhowResult<()> {
        ensure!(
            !self.replacements.is_empty(),
            "Missing reviewed replacements"
        );
        originals.verify(Path::new("Cargo.toml"), &self.manifest_blob, Some(manifest))?;
        ensure!(
            originals
                .entries
                .keys()
                .filter(|p| p.extension().is_some_and(|ext| ext == "rs"))
                .eq(files.iter().filter(|p| !self.additions.contains_key(*p))),
            "Reviewed paths differ from the complete frozen Rust tree"
        );
        for (path, expected) in &self.additions {
            ensure!(
                files.contains(path)
                    && !self.replacements.contains_key(path)
                    && hex::encode(digest(&directory.join(path))?) == *expected,
                "Invalid new vendor source {}",
                path.display()
            );
        }
        for (path, patch) in &self.replacements {
            originals.verify(path, &patch.baseline_blob, Some(&patch.previous_sha256))?;
            ensure!(
                files.contains(path)
                    && hash_text(&patch.previous_sha256, 64)
                    && patch.previous_sha256 != patch.sha256
                    && hex::encode(digest(&directory.join(path))?) == patch.sha256,
                "Invalid vendor replacement {}",
                path.display()
            );
        }
        let mut previous = Sha256::new();
        for path in files {
            if self.additions.contains_key(path) {
                continue;
            }
            previous.update(path.to_str().context("Non UTF-8 vendor source")?.as_bytes());
            previous.update([0]);
            if let Some(change) = self.replacements.get(path) {
                previous.update(hex::decode(&change.previous_sha256)?);
            } else {
                previous.update(digest(&directory.join(path))?);
            }
        }
        ensure!(
            hex::encode(previous.finalize()) == baseline,
            "Reviewed changes do not reconstruct the original vendor tree"
        );
        Ok(())
    }
}

fn tree_identity(directory: &Path, files: &BTreeSet<PathBuf>) -> AnyhowResult<String> {
    let mut hash = Sha256::new();
    for relative in files {
        hash.update(
            relative
                .to_str()
                .context("Vendor source path must be UTF-8")?,
        );
        hash.update([0]);
        hash.update(digest(&directory.join(relative))?);
    }
    Ok(hex::encode(hash.finalize()))
}

fn digest(path: &Path) -> AnyhowResult<[u8; 32]> {
    ensure!(
        path.canonicalize()? == path,
        "Aliased vendor source: {}",
        path.display()
    );
    let contents = fs::read_to_string(path).with_context(|| format!("Read {}", path.display()))?;
    Ok(Sha256::digest(contents.replace("\r\n", "\n")).into())
}

fn hash_text(value: &str, length: usize) -> bool {
    value.len() == length
        && value
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

#[cfg(test)]
mod tests {
    use super::{tree_identity, Originals, Registry, ReviewedUpdate, REGISTRY};
    use crate::workspace_root;
    use anyhow::Result as AnyhowResult;
    use std::{collections::BTreeSet, fs, mem, path::PathBuf};

    #[test]
    fn pulsar_settlement_review_requires_the_original_owner_and_each_replacement(
    ) -> AnyhowResult<()> {
        let root = workspace_root()?.canonicalize()?;
        let registry: Registry = serde_json::from_slice(&fs::read(root.join(REGISTRY))?)?;
        let mut package = registry
            .packages
            .into_iter()
            .find(|p| p.package == "pulsar")
            .ok_or_else(|| anyhow::anyhow!("Missing Pulsar inventory"))?;
        let originals = Originals::load(&root, &package.root)?;
        let files = originals
            .entries
            .keys()
            .filter(|p| p.extension().is_some_and(|e| e == "rs"))
            .cloned()
            .collect::<BTreeSet<_>>();
        let resolved = (package.package.clone(), package.version.clone());
        package.verify(&root, &files, Some(&resolved))?;
        let directory = root.join("third-party").join(&package.root);
        let update = package
            .reviewed_update
            .as_mut()
            .ok_or_else(|| anyhow::anyhow!("No Pulsar review"))?;
        let owner = PathBuf::from("src/consumer/mod.rs");
        let original = update
            .replacements
            .remove(&owner)
            .ok_or_else(|| anyhow::anyhow!("Missing consumer owner"))?;
        let check = |input: &ReviewedUpdate| {
            input.check(
                &directory,
                &files,
                &originals,
                &package.source_sha256,
                &package.manifest_sha256,
            )
        };
        update.source_sha256 = tree_identity(&directory, &files)?;
        assert!(check(update).is_err_and(|e| e
            .to_string()
            .contains("reconstruct the original vendor tree")));
        update.replacements.insert(owner.clone(), original);
        let wrong = update.replacements[&PathBuf::from("src/producer.rs")]
            .baseline_blob
            .clone();
        let replaced = update
            .replacements
            .get_mut(&owner)
            .ok_or_else(|| anyhow::anyhow!("Missing test owner"))?;
        let actual = mem::replace(&mut replaced.baseline_blob, wrong);
        assert!(check(update).is_err_and(|e| e
            .to_string()
            .contains("Git blob mismatch for src/consumer/mod.rs")));
        let changed = update
            .replacements
            .get_mut(&owner)
            .ok_or_else(|| anyhow::anyhow!("Missing test owner"))?;
        changed.baseline_blob = actual;
        changed.sha256 = "0".repeat(64);
        assert!(check(update).is_err_and(|e| e
            .to_string()
            .contains("Invalid vendor replacement src/consumer/mod.rs")));
        Ok(())
    }

    #[test]
    fn approved_client_update_rejects_changed_leaf_and_baseline_after_resealing() -> AnyhowResult<()>
    {
        let root = workspace_root()?.canonicalize()?;
        let registry: Registry = serde_json::from_slice(&fs::read(root.join(REGISTRY))?)?;
        let mut package = registry
            .packages
            .into_iter()
            .find(|v| v.package == "async-opcua-client")
            .ok_or_else(|| anyhow::anyhow!("Missing client inventory"))?;
        let client = root.join("third-party").join(&package.root);
        let mut files = BTreeSet::new();
        let mut pending = vec![client.join("src")];
        while let Some(next) = pending.pop() {
            for entry in fs::read_dir(next)? {
                let path = entry?.path();
                if path.is_dir() {
                    pending.push(path);
                } else if path.extension().is_some_and(|s| s == "rs") {
                    files.insert(path.strip_prefix(&client)?.to_path_buf());
                }
            }
        }
        let resolved = (package.package.clone(), package.version.clone());
        package.verify(&root, &files, Some(&resolved))?;
        let originals = Originals::load(&root, &package.root)?;
        let update = package
            .reviewed_update
            .as_mut()
            .ok_or_else(|| anyhow::anyhow!("No reviewed update"))?;
        // Substitute another valid Git object in the same frozen tree. Both
        // current leaf hashes and a freshly sealed update still match the checkout.
        let replacement = PathBuf::from("src/lib.rs");
        let old = update.replacements[&replacement].baseline_blob.clone();
        let manifest = update.manifest_blob.clone();
        update.manifest_blob = old.clone();
        update.source_sha256 = tree_identity(&client, &files)?;
        update.manifest_sha256 = hex::encode(super::digest(&client.join("Cargo.toml"))?);
        let check = |edited: &ReviewedUpdate| {
            edited.check(
                &client,
                &files,
                &originals,
                &package.source_sha256,
                &package.manifest_sha256,
            )
        };
        assert!(check(update)
            .is_err_and(|err| err.to_string().contains("Git blob mismatch for Cargo.toml")));
        update.manifest_blob = manifest;
        let swapped = update.replacements[&PathBuf::from("src/browser/mod.rs")]
            .baseline_blob
            .clone();
        update
            .replacements
            .get_mut(&replacement)
            .ok_or_else(|| anyhow::anyhow!("Missing original lib"))?
            .baseline_blob = swapped;
        let reserialized = serde_json::to_vec(update)?;
        let replay = serde_json::from_slice(&reserialized)?;
        assert!(check(&replay)
            .is_err_and(|err| err.to_string().contains("Git blob mismatch for src/lib.rs")));
        update
            .replacements
            .get_mut(&replacement)
            .ok_or_else(|| anyhow::anyhow!("Missing original lib"))?
            .baseline_blob = old;
        check(update)?;
        let added = PathBuf::from("src/services/method.rs");
        let original = update
            .additions
            .insert(added.clone(), "0".repeat(64))
            .ok_or_else(|| anyhow::anyhow!("Missing new Call owner"))?;
        update.source_sha256 = tree_identity(&client, &files)?;
        assert!(update
            .check(
                &client,
                &files,
                &originals,
                &package.source_sha256,
                &package.manifest_sha256
            )
            .is_err());
        update.additions.insert(added, original);
        let first = update
            .replacements
            .values_mut()
            .next()
            .ok_or_else(|| anyhow::anyhow!("Missing approved replacements"))?;
        first.previous_sha256 = "0".repeat(64);
        assert!(update
            .check(
                &client,
                &files,
                &originals,
                &package.source_sha256,
                &package.manifest_sha256
            )
            .is_err());
        Ok(())
    }

    #[test]
    fn tracks_vendor_edits() -> AnyhowResult<()> {
        let directory = tempfile::tempdir()?;
        let root = directory.path().canonicalize()?;
        let path = root.join("input.rs");
        let files = BTreeSet::from([PathBuf::from("input.rs")]);
        fs::write(&path, "const EXPECTED: u8 = 1;\n")?;
        let original = tree_identity(&root, &files)?;
        fs::write(&path, "const EXPECTED: u8 = 1;\r\n")?;
        assert_eq!(tree_identity(&root, &files)?, original);
        fs::write(&path, "const EXPECTED: u8 = 2;\r\n")?;
        assert_ne!(tree_identity(&root, &files)?, original);
        Ok(())
    }
}
